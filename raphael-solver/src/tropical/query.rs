use std::{
    cell::{Cell, OnceCell},
    ops::Deref,
};

use raphael_sim::{Action, SimulationState, StellarSteadyHand};

use super::{
    MEMORY, Statistics, TableCost,
    contour::{ColumnWidth, PlannedBound, PooledQualityBound},
    horizon::RewardRule,
    view::QualityRule,
};
use crate::{AtomicFlag, SolverException, SolverSettings};
use dp_tables::memory::SearchMemory;

/// Settings that `check_supported` accepted. The bounds rely on these limits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CheckedSettings(SolverSettings);

impl CheckedSettings {
    pub(super) fn new(mut settings: SolverSettings) -> Result<Self, SolverException> {
        check_supported(settings)?;
        let sim = &mut settings.simulator_settings;
        if !sim.is_action_allowed::<StellarSteadyHand>() {
            sim.stellar_steady_hand_charges = 0;
        }
        Ok(Self(settings))
    }

    /// The least quality that a solution must have.
    pub(super) fn required_quality(&self) -> u16 {
        if self.allow_non_max_quality_solutions {
            0
        } else {
            self.max_quality()
        }
    }
}

/// The settings of the craft, with all of its CP and durability. `for_steps` can lower both, and
/// then a proof about macros of any length may not hold for the craft. Outside tests, only
/// `Query::with_bounds` creates this type.
#[derive(Clone, Copy)]
pub(super) struct CraftSettings(CheckedSettings);

impl CraftSettings {
    #[cfg(test)]
    pub(super) fn new(settings: SolverSettings) -> Result<Self, SolverException> {
        CheckedSettings::new(settings).map(Self)
    }

    /// Lower the CP and the durability to what `steps` steps cannot use up. Every macro of at
    /// most `steps` steps has the same result as before.
    pub(super) fn for_steps(self, steps: u8) -> CheckedSettings {
        let Self(mut settings) = self;
        let sim = &mut settings.0.simulator_settings;
        sim.max_cp = sim.max_cp.min(u16::from(steps) * MAX_STEP_CP);
        sim.max_durability = (sim.max_durability).min((u16::from(steps) + 1) * MAX_STEP_DURABILITY);
        settings
    }
}

/// `quality_increase` multiplies the base quality by up to 300 * 500 * 2 in a `u32`. The result
/// is wrong above this.
const MAX_BASE_QUALITY: u16 = (u32::MAX / (300 * 500 * 2)) as u16;
// The error message and the documentation give this number.
const _: () = assert!(MAX_BASE_QUALITY == 14_316);
/// The most CP and durability that one step can use.
const MAX_STEP_CP: u16 = 250;
const MAX_STEP_DURABILITY: u16 = 20;

impl Deref for CheckedSettings {
    type Target = SolverSettings;

    fn deref(&self) -> &SolverSettings {
        &self.0
    }
}

impl Deref for CraftSettings {
    type Target = CheckedSettings;

    fn deref(&self) -> &CheckedSettings {
        &self.0
    }
}

/// The caller's progress callback. It can set the stop flag, but it cannot change the search in any
/// other way.
///
/// Aeneas cannot translate `dyn Fn`. Formal verification treats this type and its methods as
/// opaque, so that it can translate `Query`.
pub(super) struct ProgressReporter<'a>(&'a dyn Fn(usize));

impl<'a> ProgressReporter<'a> {
    pub(super) fn new(callback: &'a dyn Fn(usize)) -> Self {
        Self(callback)
    }

    fn report(&self, processed: usize) {
        (self.0)(processed);
    }
}

/// The settings of one solve and the quality bound that Horizon and Contour share. The bound is
/// built at most once, or twice if the first build ran out of memory. The fields are private, so
/// other modules cannot combine the bound with other settings.
pub(super) struct Query<'a> {
    settings: CraftSettings,
    stop: &'a AtomicFlag,
    progress: ProgressReporter<'a>,
    reward: RewardRule,
    quality: QualityRule,
    /// The plan of the bound, from `quality_bound_cost` or `quality_bound_column_width` until the
    /// bound is built.
    planned: Cell<Option<PlannedBound>>,
    quality_bound: OnceCell<PooledQualityBound>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Score {
    pub quality: u16,
    pub steps: u16,
    pub duration: u16,
}

pub(super) struct Candidate {
    pub score: Score,
    pub actions: Vec<Action>,
}

impl<'a> Query<'a> {
    pub(super) fn with_bounds(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: ProgressReporter<'a>,
        reward: RewardRule,
        quality: QualityRule,
    ) -> Result<Self, SolverException> {
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(Self {
            settings: CraftSettings(CheckedSettings::new(settings)?),
            stop,
            progress,
            reward,
            quality,
            planned: Cell::new(None),
            quality_bound: OnceCell::new(),
        })
    }

    pub(super) fn reward_rule(&self) -> RewardRule {
        self.reward
    }

    pub(super) fn settings(&self) -> CraftSettings {
        self.settings
    }

    pub(super) fn stop(&self) -> &AtomicFlag {
        self.stop
    }

    pub(super) fn report(&self, processed: usize) {
        self.progress.report(processed);
    }

    /// See `MemoryBudget::make_room`. The shared bound counts too.
    pub(super) fn make_room(
        &self,
        other: usize,
        memory: &mut impl SearchMemory,
    ) -> Result<(), SolverException> {
        let bound = self
            .cached_quality_bound()
            .map_or(0, PooledQualityBound::bytes);
        Ok(MEMORY.make_room(other.saturating_add(bound), memory)?)
    }

    /// Make room for the shared bound, which is not built yet, and build it.
    pub(super) fn build_quality_bound(
        &self,
        other: usize,
        memory: &mut impl SearchMemory,
        stats: &mut Statistics,
    ) -> Result<&PooledQualityBound, SolverException> {
        debug_assert!(self.cached_quality_bound().is_none());
        // The closure makes formal verification easier than a method path does.
        #[expect(clippy::redundant_closure_for_method_calls)]
        let needed = self.read_plan(|planned| planned.bytes())?;
        self.make_room(other.saturating_add(needed), memory)?;
        self.quality_with_cp_and_durability(stats)
    }

    pub(super) fn cached_quality_bound(&self) -> Option<&PooledQualityBound> {
        self.quality_bound.get()
    }

    fn take_plan(&self) -> Result<PlannedBound, SolverException> {
        match self.planned.take() {
            Some(planned) => Ok(planned),
            None => PlannedBound::new(self.settings, self.quality, self.stop),
        }
    }

    /// Estimating the fill must leave the plan available to either search.
    fn read_plan<T>(&self, read: impl FnOnce(&PlannedBound) -> T) -> Result<T, SolverException> {
        let planned = self.take_plan()?;
        let value = read(&planned);
        self.planned.set(Some(planned));
        Ok(value)
    }

    /// See `PlannedBound::cost`.
    pub(super) fn quality_bound_cost(&self) -> Result<TableCost, SolverException> {
        // The closure makes formal verification easier than a method path does.
        #[expect(clippy::redundant_closure_for_method_calls)]
        self.read_plan(|planned| planned.cost())
    }

    /// See `PlannedBound::column_width`.
    pub(super) fn quality_bound_column_width(
        &self,
    ) -> Result<Option<ColumnWidth>, SolverException> {
        // The closure makes formal verification easier than a method path does.
        #[expect(clippy::redundant_closure_for_method_calls)]
        self.read_plan(|planned| planned.column_width())
    }

    // A cache hit must not charge construction work to the second search.
    pub(super) fn quality_with_cp_and_durability(
        &self,
        stats: &mut Statistics,
    ) -> Result<&PooledQualityBound, SolverException> {
        let quality_bound = match self.quality_bound.get() {
            Some(quality_bound) => quality_bound,
            None => {
                let planned = self.take_plan()?;
                let built = PooledQualityBound::build(planned, self.stop, stats)?;
                self.quality_bound.get_or_init(|| built)
            }
        };
        if self.stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(quality_bound)
    }

    /// Let Contour retry a failed allocation once Horizon has released its tables.
    pub(super) fn drop_bound_if_out_of_memory(&mut self) {
        let planned = self.planned.get_mut();
        if planned
            .as_ref()
            .is_some_and(PlannedBound::ran_out_of_memory)
        {
            *planned = None;
        }
        let bound = self.quality_bound.get();
        if bound.is_some_and(PooledQualityBound::ran_out_of_memory) {
            self.quality_bound.take();
        }
    }

    #[cfg(test)]
    pub(super) fn new(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: ProgressReporter<'a>,
    ) -> Result<Self, SolverException> {
        Self::with_bounds(
            settings,
            stop,
            progress,
            super::horizon::reward_in_exact_steps,
            super::contour::quality_with_cp_and_durability,
        )
    }

    /// A query whose plan ran out of memory.
    #[cfg(test)]
    pub(super) fn without_memory(self) -> Self {
        let planned = self.take_plan().unwrap().without_memory();
        self.planned.set(Some(planned));
        self
    }

    /// A query whose table has wide columns.
    #[cfg(test)]
    pub(super) fn with_wide_columns(self) -> Self {
        let planned = self.take_plan().unwrap().with_wide_columns(self.stop);
        self.planned.set(Some(planned));
        self
    }

    #[cfg(test)]
    pub(super) fn without_table(self) -> Self {
        assert!(
            self.quality_bound
                .set(PooledQualityBound::unavailable(self.settings.max_quality()))
                .is_ok()
        );
        self
    }

    pub(super) fn replay(&self, candidate: Candidate) -> Result<Vec<Action>, SolverException> {
        if !replay_valid(self.settings, &candidate) {
            return Err(SolverException::InternalError(
                "Winning trace failed replay".into(),
            ));
        }
        Ok(candidate.actions)
    }
}

#[test]
fn no_action_uses_more_than_the_most_of_each_step() {
    use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
    let mut settings = crate::tropical::tests::settings(&[]);
    let sim = &mut settings.simulator_settings;
    sim.allowed_actions = raphael_sim::ActionMask::all();
    sim.max_cp = 1000;
    sim.max_durability = 1000;
    let start = SimulationState::new(sim);
    let mut later = start;
    later.effects = later
        .effects
        .with_combo(raphael_sim::Combo::None)
        .with_inner_quiet(10)
        .with_heart_and_soul_active(true);
    let mut used = 0;
    for action in FULL_SEARCH_ACTIONS {
        for before in [start, later] {
            if let Ok(after) = use_action_combo(&settings, before, action) {
                let steps = u16::from(action.steps());
                assert!(before.cp - after.cp <= steps * MAX_STEP_CP, "{action:?}");
                let durability = before.durability - after.durability;
                assert!(durability <= steps * MAX_STEP_DURABILITY, "{action:?}");
                used += 1;
            }
        }
    }
    assert!(used > FULL_SEARCH_ACTIONS.len());
}

#[test]
fn lowered_settings_give_the_same_macro_results() {
    let mut settings = crate::tropical::tests::settings(&[]);
    let sim = &mut settings.simulator_settings;
    sim.allowed_actions = raphael_sim::ActionMask::all();
    (sim.max_cp, sim.max_durability, sim.max_quality) = (u16::MAX, u16::MAX, u16::MAX);
    let settings = CraftSettings::new(settings).unwrap();
    for action in [Action::PreparatoryTouch, Action::ImmaculateMend] {
        for steps in [1, 7, 60] {
            let actions = vec![action; steps.into()];
            let [before, after] = [*settings, settings.for_steps(steps)].map(|settings| {
                let sim = &settings.simulator_settings;
                let state = SimulationState::from_macro(sim, &actions).unwrap();
                assert!(!state.is_final(sim));
                (state.progress, state.quality, state.effects)
            });
            assert_eq!(before, after);
        }
    }
}

#[test]
fn zero_target_matches_enumeration() {
    use super::horizon::tests::{check_enumeration, enumeration_settings};
    let stop = AtomicFlag::new();
    for backload in [false, true] {
        let mut settings = enumeration_settings();
        settings.simulator_settings.max_quality = 0;
        settings.simulator_settings.backload_progress = backload;
        check_enumeration(&Query::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap());
    }
}

pub(super) fn replay_valid(settings: CraftSettings, candidate: &Candidate) -> bool {
    let actions: &[Action] = &candidate.actions;
    let score = candidate.score;
    if actions.len() != usize::from(score.steps) {
        return false;
    }
    let mut duration = 0;
    for action in actions {
        duration += usize::from(action.time_cost());
    }
    if duration != usize::from(score.duration) {
        return false;
    }
    let sim = &settings.simulator_settings;
    let Ok(state) = SimulationState::from_macro(sim, actions) else {
        return false;
    };
    state.progress >= sim.max_progress
        && state.quality == score.quality
        && score.quality >= settings.required_quality()
}

fn check_supported(settings: SolverSettings) -> Result<(), SolverException> {
    let sim = &settings.simulator_settings;
    let requirement = if sim.max_progress == 0 {
        "a recipe that needs progress"
    } else if !(1..=100).contains(&sim.job_level) {
        "a job level from 1 to 100"
    } else if sim.base_progress == 0 {
        "a base progress of at least 1"
    } else if !(1..=MAX_BASE_QUALITY).contains(&sim.base_quality) {
        "a base quality from 1 to 14316"
    } else if sim.max_durability == 0 {
        "a durability of at least 1"
    } else {
        return Ok(());
    };
    Err(SolverException::UnsupportedSettings(format!(
        "The Tropical solver requires {requirement}."
    )))
}
