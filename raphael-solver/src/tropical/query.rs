use std::cell::OnceCell;

use raphael_sim::{Action, SimulationState, StellarSteadyHand};

use super::{Statistics, contour::PooledQualityBound};
use crate::{AtomicFlag, SolverException, SolverSettings};

struct Progress<'a>(&'a dyn Fn(usize));

fn notify(progress: &Progress<'_>, processed: usize) {
    (progress.0)(processed);
}

/// One admission and one optional pooled build per solve. Rayon tasks borrow
/// the finished table, never the cell or the caller's progress callback.
/// Assigning settings or installing a different bound outside this module
/// must fail to compile, even when both calls happen to use the same cap.
pub(crate) struct Query<'a> {
    settings: SolverSettings,
    stop: &'a AtomicFlag,
    progress: Progress<'a>,
    quality_bound: OnceCell<PooledQualityBound>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Score {
    pub quality: u16,
    pub steps: u16,
    pub duration: u16,
}

pub(crate) struct Candidate {
    pub score: Score,
    pub actions: Vec<Action>,
}

impl<'a> Query<'a> {
    pub(crate) fn new(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: &'a dyn Fn(usize),
    ) -> Result<Self, SolverException> {
        Self::prepare(settings, stop, Progress(progress))
    }

    fn prepare(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: Progress<'a>,
    ) -> Result<Self, SolverException> {
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        if !admitted(settings) {
            return Err(SolverException::InternalError(
                "Settings outside the supported domain of the two searches".into(),
            ));
        }
        Ok(Self {
            settings,
            stop,
            progress,
            quality_bound: OnceCell::new(),
        })
    }

    pub(crate) fn settings(&self) -> SolverSettings {
        self.settings
    }

    pub(crate) fn stop(&self) -> &AtomicFlag {
        self.stop
    }

    pub(crate) fn report(&self, processed: usize) {
        notify(&self.progress, processed);
    }

    pub(super) fn cached_quality_bound(&self) -> Option<&PooledQualityBound> {
        self.quality_bound.get()
    }

    // Keep the mutable counters outside the cell initializer. A cache
    // hit must not charge construction work to the second search.
    fn load_quality_bound(&self, stats: &mut Statistics) -> &PooledQualityBound {
        if let Some(quality_bound) = self.cached_quality_bound() {
            return quality_bound;
        }
        let quality_bound = PooledQualityBound::build(self, stats);
        self.quality_bound.get_or_init(|| quality_bound)
    }

    pub(crate) fn quality_bound(
        &self,
        stats: &mut Statistics,
    ) -> Result<&PooledQualityBound, SolverException> {
        let quality_bound = self.load_quality_bound(stats);
        if self.stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        Ok(quality_bound)
    }

    #[cfg(test)]
    pub(crate) fn without_table(self) -> Self {
        assert!(
            self.quality_bound
                .set(PooledQualityBound::unavailable(self.settings.max_quality()))
                .is_ok()
        );
        self
    }

    pub(crate) fn replay(&self, candidate: Candidate) -> Result<Vec<Action>, SolverException> {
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
            Err(SolverException::InternalError(_))
        ));
        let query = Query {
            settings,
            stop: &stop,
            progress: Progress(&|_| {}),
            quality_bound: OnceCell::new(),
        };
        check_enumeration(&query);
    }
}

pub(crate) fn replay_valid(settings: SolverSettings, candidate: &Candidate) -> bool {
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

pub(crate) fn admitted(settings: SolverSettings) -> bool {
    let sim = &settings.simulator_settings;
    (1..=100).contains(&sim.job_level)
        && (1..=2000).contains(&sim.base_progress)
        && (1..=2000).contains(&sim.base_quality)
        && sim.max_progress != 0
        && (1..u16::MAX).contains(&sim.max_quality)
        && sim.max_cp <= 2000
        && (5..=100).contains(&sim.max_durability)
        && sim.max_durability.is_multiple_of(5)
        && !sim.adversarial
        && (sim.stellar_steady_hand_charges == 0 || sim.is_action_allowed::<StellarSteadyHand>())
}
