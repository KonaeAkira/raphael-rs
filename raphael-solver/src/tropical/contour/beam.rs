//! A pass visits the macro lengths in increasing order and expands at most `width` labels of
//! each length. The other labels wait for the next pass, which has a larger width. The best
//! macro is optimal when no label waits.
use std::{collections::TryReserveError, num::NonZeroUsize};

use crate::{SolverException, actions::ActionCombo};

use super::{
    Breakpoints, Candidate, Label, Pending, PooledQualityBound, Query, QueuedLayer, Score,
    Statistics, Trace,
    expand::{Cut, Expansion},
    layers::Layers,
};
use dp_tables::memory::SearchMemory;

/// The duration of a macro with more steps might not fit in a `u16`. No action takes more
/// than 3 seconds.
const MAX_STEPS: u16 = u16::MAX / 3;

/// The labels that are expanded before their children are collected. The search checks
/// between two blocks whether it was cancelled or `pending` exceeds its limit.
const BLOCK: usize = 32_768;

pub(super) struct Beam<'a> {
    query: &'a Query<'a>,
    breakpoints: Breakpoints,
    quality_bound: &'a PooledQualityBound,
    layers: Layers,
    pending: Pending<Label>,
    pub best_finish: Option<Candidate>,
    trace: Trace,
}

impl SearchMemory for Beam<'_> {
    fn bytes(&self) -> usize {
        self.layers.bytes() + self.pending.bytes() + self.trace.bytes()
    }

    fn free_least_useful(&mut self) -> Option<()> {
        self.layers.forget_expanded()
    }
}

impl<'a> Beam<'a> {
    pub fn from_root(query: &'a Query<'a>, quality_bound: &'a PooledQualityBound) -> Self {
        Self {
            query,
            quality_bound,
            breakpoints: Breakpoints::new(*query.settings()),
            layers: Layers::new(Label::root(query, quality_bound.ceiling())),
            pending: Pending::new(),
            best_finish: None,
            trace: Trace::new(),
        }
    }

    pub fn initial_width(&self) -> NonZeroUsize {
        // An early finish below the cap only prunes other prefixes if a table can bound them.
        if self.query.settings().allow_non_max_quality_solutions && self.quality_bound.has_table() {
            NonZeroUsize::MIN
        } else {
            NonZeroUsize::MAX
        }
    }

    pub fn has_waiting_prefixes(&self) -> bool {
        self.layers.has_waiting_prefixes()
    }

    pub fn search_pass(
        &mut self,
        width: NonZeroUsize,
        stats: &mut Statistics,
    ) -> Result<(), SolverException> {
        self.pending = Pending::new();
        let ceiling = self.quality_bound.ceiling();
        while let Some(layer) = self.next_length()? {
            let depth = layer.depth();
            let cut = self.score_to_beat();
            let best = self.layers.take_best(layer, width, cut, ceiling)?;
            self.expand(best.as_slice(), depth, cut, stats)?;
        }
        Ok(())
    }

    fn score_to_beat(&self) -> Cut {
        let settings = self.query.settings();
        Cut::new(
            self.best_finish.as_ref(),
            settings.required_quality(),
            settings.max_quality(),
        )
    }

    fn accept(&mut self, depth: u16, children: Vec<Label>) -> Result<(), TryReserveError> {
        let sim = &self.query.settings().simulator_settings;
        for child in children {
            if child.progress >= sim.max_progress {
                let steps = child.action.map_or(0, ActionCombo::steps);
                let score = Score {
                    quality: child.quality,
                    steps: depth + u16::from(steps),
                    duration: child.duration,
                };
                (self.trace).consider(&mut self.best_finish, sim.max_quality, score, child.entry());
            } else {
                self.pending.push(child)?;
            }
        }
        Ok(())
    }

    /// Aeneas cannot translate a loop with `?` inside another loop, so this is separate from
    /// `expand`.
    fn accept_all(
        &mut self,
        depth: u16,
        batches: Vec<Vec<Label>>,
        stats: &mut Statistics,
    ) -> Result<(), TryReserveError> {
        for batch in batches {
            stats.generated_labels = stats.generated_labels.saturating_add(batch.len());
            self.accept(depth, batch)?;
        }
        Ok(())
    }

    fn expand(
        &mut self,
        prefixes: &[Label],
        depth: u16,
        cut: Cut,
        stats: &mut Statistics,
    ) -> Result<(), SolverException> {
        // The closure makes formal verification easier than a method path does.
        #[expect(clippy::redundant_closure_for_method_calls)]
        let recorded = self.trace.record(prefixes, |label| label.entry())?;
        for block in recorded.chunks(BLOCK) {
            if self.query.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            self.query.make_room(0, self)?;
            let expansion = Expansion::new(
                *self.query.settings(),
                &self.breakpoints,
                self.quality_bound,
                depth,
                cut,
            );
            let batches = expansion.block(&block)?;
            stats.expanded_labels = stats.expanded_labels.saturating_add(block.labels().len());
            self.accept_all(depth, batches, stats)?;
            if self.pending.exceeds_limit() {
                // A label that is dominated now cannot lead to a better result than the label
                // that dominates it, so it does not have to wait until its layer is taken.
                self.pending.prune(self.quality_bound.ceiling())?;
            }
        }
        self.query.report(stats.expanded_labels);
        Ok(())
    }

    fn next_length(&mut self) -> Result<Option<QueuedLayer<Label>>, SolverException> {
        let depth = self.pending.next_depth();
        if !self.pending.waiting() && usize::from(depth) >= self.layers.depths() {
            return Ok(None);
        }
        if self.query.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        // The longest action combo has 3 steps. Keep this check before `advance`. It makes formal
        // verification easier, because the depth then cannot overflow in `advance`.
        if depth > MAX_STEPS - 3 {
            return Err(SolverException::SearchQueueCapacityExceeded);
        }
        // This is an estimate. The selected labels can still fit if the estimate is too high.
        let copies = self.pending.next_bytes() + self.layers.waiting_bytes(depth);
        let _ = self.query.make_room(copies, self);
        Ok(Some(self.pending.advance()))
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::synthesis_only, *};
    use crate::{AtomicFlag, tropical::ProgressReporter};

    #[test]
    fn labels_beyond_the_width_wait_for_the_next_pass() {
        let mut settings = synthesis_only();
        settings.simulator_settings.max_progress = 3000;
        settings.simulator_settings.max_durability = 5;
        let stop = AtomicFlag::new();
        let query = Query::new(settings, &stop, ProgressReporter::new(&|_| {}))
            .unwrap()
            .without_table();
        let quality = query
            .quality_with_cp_and_durability(&mut Statistics::default())
            .unwrap();
        // Distinct progress prevents dominance. Every action exhausts durability, so only this layer
        // is expanded.
        let labels: Vec<_> = (0..10)
            .map(|progress| Label {
                progress,
                ..Label::root(&query, quality.ceiling())
            })
            .collect();
        let mut beam = Beam {
            layers: Layers::with_waiting(labels, quality.ceiling()),
            ..Beam::from_root(&query, quality)
        };
        let mut stats = Statistics::default();
        for (width, expanded, finished) in [(4, 4, false), (5, 9, false), (6, 10, true)] {
            let width = NonZeroUsize::new(width).unwrap();
            beam.search_pass(width, &mut stats).unwrap();
            assert_eq!(
                (stats.expanded_labels, !beam.has_waiting_prefixes()),
                (expanded, finished)
            );
        }
    }
}
