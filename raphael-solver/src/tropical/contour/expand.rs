//! Expand one live label. The upper bound is queried before progress
//! normalization. Every retained child carries the tighter of its
//! parent's bound and its own, except that a finish has an exact score.
use super::{
    CheckedSettings, Label, LabelFields, PooledQualityBound, Recorded, Solution,
    progress::Breakpoints,
};
use crate::tropical::{
    bound_table,
    layer::PendingLabel,
    shared_action::SharedAction,
    template_graph::{BoxedView, Frozen},
};

use dp_tables::memory::OutOfMemory;

/// Labels that one task expands.
pub(super) const BATCH: usize = 128;

/// Which labels can still improve the best macro so far.
#[derive(Clone, Copy)]
pub(super) struct ScoreToBeat {
    threshold: u16,
    best_steps: u16,
}

impl ScoreToBeat {
    pub fn new(incumbent: Option<&Solution>, required_quality: u16, cap: u16) -> Self {
        // A finish below the required quality is not kept, so it is never the incumbent.
        incumbent.map_or(
            Self {
                threshold: required_quality,
                best_steps: u16::MAX,
            },
            |best| Self {
                threshold: best.score.quality.min(cap),
                best_steps: best.score.steps,
            },
        )
    }

    pub fn eligible(self, upper: u16, depth: u16) -> bool {
        upper >= self.threshold && (upper > self.threshold || depth < self.best_steps)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Expansion<'a> {
    settings: CheckedSettings,
    breakpoints: &'a Breakpoints,
    quality_bound: &'a PooledQualityBound,
    depth: u16,
    score_to_beat: ScoreToBeat,
}

impl<'a> Expansion<'a> {
    pub fn new(
        settings: CheckedSettings,
        breakpoints: &'a Breakpoints,
        quality_bound: &'a PooledQualityBound,
        depth: u16,
        score_to_beat: ScoreToBeat,
    ) -> Self {
        Self {
            settings,
            breakpoints,
            quality_bound,
            depth,
            score_to_beat,
        }
    }

    #[inline]
    fn child(
        self,
        source: &Label,
        parent: u32,
        shared: &SharedAction<Frozen<'_, BoxedView>>,
        upper: Option<i32>,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let mut state = shared.apply(&self.settings, source.state())?;
        let upper = if state.is_final(sim) {
            if state.progress < sim.max_progress {
                return None;
            }
            let upper = sim.max_quality.min(state.quality);
            if upper < self.score_to_beat.threshold {
                return None;
            }
            upper
        } else {
            let bound = upper.map_or_else(
                || self.quality_bound.upper(state),
                |upper| u32::try_from(upper).ok(),
            );
            // Two bounds above the target can differ, because only `state` saturates.
            debug_assert_eq!(
                bound.map(|bound| bound.min(source.upper.into())),
                self.quality_bound
                    .upper(state)
                    .map(|bound| bound.min(source.upper.into()))
            );
            let upper = bound?.min(source.upper.into()) as u16;
            let depth = self.depth + u16::from(shared.steps().get());
            if !self.score_to_beat.eligible(upper, depth) {
                return None;
            }
            state.progress = self.breakpoints.round_down(state);
            upper
        };
        Some(Label::from(LabelFields {
            state,
            duration: source.duration + shared.duration(),
            upper,
            parent,
            action: Some(shared.action()),
        }))
    }

    // Position in the trace is determined by the source, independently
    // of Rayon scheduling and of how many children preceding labels emit.
    fn batch(self, sources: &Recorded<'_, Label>) -> Result<Vec<Label>, OutOfMemory> {
        bound_table::expand(
            &self.settings,
            sources,
            self.quality_bound,
            self.score_to_beat.threshold.into(),
            |source, parent, shared, upper| self.child(source, parent, shared, upper),
        )
    }

    pub fn block(self, batches: &[Recorded<'_, Label>]) -> Result<Vec<Vec<Label>>, OutOfMemory> {
        use rayon::prelude::*;

        batches.par_iter().map(|batch| self.batch(batch)).collect()
    }
}
