use std::{cell::OnceCell, ops::Deref};

use raphael_sim::{Action, SimulationState, StellarSteadyHand};

use super::{
    MEMORY, Statistics,
    contour::{PlannedBound, PooledQualityBound},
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

/// The settings of the craft, with all of its CP and durability. A proof about macros of any length
/// holds for the craft only with these. Outside tests, only `Query::with_bounds` creates this type.
#[derive(Clone, Copy)]
pub(super) struct CraftSettings(CheckedSettings);

impl CraftSettings {
    #[cfg(test)]
    pub(super) fn new(settings: SolverSettings) -> Result<Self, SolverException> {
        CheckedSettings::new(settings).map(Self)
    }
}

/// `quality_increase` multiplies the base quality by up to 300 * 500 * 2 in a `u32`. The result
/// is wrong above this.
const MAX_BASE_QUALITY: u16 = (u32::MAX / (300 * 500 * 2)) as u16;
// The error message and the documentation give this number.
const _: () = assert!(MAX_BASE_QUALITY == 14_316);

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

/// The settings of one solve and its quality bound, which is built at most once. The fields are
/// private, so other modules cannot combine the bound with other settings.
pub(super) struct Query<'a> {
    settings: CraftSettings,
    stop: &'a AtomicFlag,
    progress: ProgressReporter<'a>,
    quality: QualityRule,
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
        quality: QualityRule,
    ) -> Result<Self, SolverException> {
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(Self {
            settings: CraftSettings(CheckedSettings::new(settings)?),
            stop,
            progress,
            quality,
            quality_bound: OnceCell::new(),
        })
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

    /// See `MemoryBudget::make_room`. The quality bound counts too.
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

    pub(super) fn cached_quality_bound(&self) -> Option<&PooledQualityBound> {
        self.quality_bound.get()
    }

    pub(super) fn quality_with_cp_and_durability(
        &self,
        stats: &mut Statistics,
    ) -> Result<&PooledQualityBound, SolverException> {
        let quality_bound = match self.quality_bound.get() {
            Some(quality_bound) => quality_bound,
            None => {
                let planned = PlannedBound::new(self.settings, self.quality, self.stop)?;
                let built = PooledQualityBound::build(planned, self.stop, stats)?;
                self.quality_bound.get_or_init(|| built)
            }
        };
        if self.stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(quality_bound)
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
            super::contour::quality_with_cp_and_durability,
        )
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
