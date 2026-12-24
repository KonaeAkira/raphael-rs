use std::{cell::OnceCell, ops::Deref};

use raphael_sim::{Action, SimulationState, StellarSteadyHand};

use super::{Statistics, contour::PooledQualityBound};
use crate::{AtomicFlag, SolverException, SolverSettings};

/// Settings that `check_supported` accepted. The bounds rely on these limits.
#[derive(Clone, Copy)]
pub(super) struct CheckedSettings(SolverSettings);

impl CheckedSettings {
    pub(super) fn new(settings: SolverSettings) -> Result<Self, SolverException> {
        check_supported(settings)?;
        Ok(Self(settings))
    }
}

impl Deref for CheckedSettings {
    type Target = SolverSettings;

    fn deref(&self) -> &SolverSettings {
        &self.0
    }
}

/// One admission and one optional pooled build per solve. Rayon tasks borrow
/// the finished table, never the cell or the caller's progress callback.
/// Assigning settings or installing a different screen outside this module
/// must fail to compile, even when both calls happen to use the same cap.
pub(super) struct Query<'a> {
    settings: CheckedSettings,
    stop: &'a AtomicFlag,
    progress: &'a dyn Fn(usize),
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
    pub(super) fn new(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: &'a dyn Fn(usize),
    ) -> Result<Self, SolverException> {
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(Self {
            settings: CheckedSettings::new(settings)?,
            stop,
            progress,
            quality_bound: OnceCell::new(),
        })
    }

    pub(super) fn settings(&self) -> CheckedSettings {
        self.settings
    }

    pub(super) fn stop(&self) -> &AtomicFlag {
        self.stop
    }

    pub(super) fn report(&self, processed: usize) {
        (self.progress)(processed);
    }

    pub(super) fn cached_quality_bound(&self) -> Option<&PooledQualityBound> {
        self.quality_bound.get()
    }

    // A cache hit must not charge construction work to the second search.
    pub(super) fn quality_bound(
        &self,
        stats: &mut Statistics,
    ) -> Result<&PooledQualityBound, SolverException> {
        let quality_bound = match self.quality_bound.get() {
            Some(quality_bound) => quality_bound,
            None => {
                let built = PooledQualityBound::build(self, stats)?;
                self.quality_bound.get_or_init(|| built)
            }
        };
        if self.stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(quality_bound)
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

// Exercise the fixed-length kernel beyond the public solver's input contract.
// Restrict construction of this out-of-domain query to the test itself.
#[test]
fn zero_target_matches_enumeration_but_is_outside_public_admission() {
    use super::horizon::tests::{check_enumeration, enumeration_settings};
    let stop = AtomicFlag::new();
    for backload in [false, true] {
        let mut settings = enumeration_settings();
        settings.simulator_settings.max_quality = 0;
        settings.simulator_settings.backload_progress = backload;
        assert!(matches!(
            Query::new(settings, &stop, &|_| {}),
            Err(SolverException::UnsupportedSettings(_))
        ));
        let query = Query {
            settings: CheckedSettings(settings),
            stop: &stop,
            progress: &|_| {},
            quality_bound: OnceCell::new(),
        };
        check_enumeration(&query);
    }
}

pub(super) fn replay_valid(settings: CheckedSettings, candidate: &Candidate) -> bool {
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
        && (settings.allow_non_max_quality_solutions || score.quality >= sim.max_quality)
}

fn check_supported(settings: SolverSettings) -> Result<(), SolverException> {
    let sim = &settings.simulator_settings;
    let requirement = if sim.adversarial {
        "adversarial mode (\"Ensure 100% reliability\") to be off"
    } else if sim.max_quality == 0 {
        "a target quality above the initial quality"
    } else if sim.max_quality == u16::MAX {
        "a target quality of at most 65534 above the initial quality"
    } else if sim.max_progress == 0 {
        "a recipe that needs progress"
    } else if !(1..=100).contains(&sim.job_level) {
        "a job level from 1 to 100"
    } else if !(1..=2000).contains(&sim.base_progress) {
        "a base progress from 1 to 2000"
    } else if !(1..=2000).contains(&sim.base_quality) {
        "a base quality from 1 to 2000"
    } else if sim.max_cp > 2000 {
        "at most 2000 CP"
    } else if !(5..=100).contains(&sim.max_durability) || !sim.max_durability.is_multiple_of(5) {
        "a durability from 5 to 100 in multiples of 5"
    } else if sim.stellar_steady_hand_charges != 0 && !sim.is_action_allowed::<StellarSteadyHand>()
    {
        "Stellar Steady Hand to be allowed when it has charges"
    } else {
        return Ok(());
    };
    Err(SolverException::UnsupportedSettings(format!(
        "The Tropical solver requires {requirement}."
    )))
}
