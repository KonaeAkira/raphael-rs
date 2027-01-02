//! A beam search over the macro lengths. Labels outside the beam wait for the next run, which has
//! a wider beam. The best macro is optimal when no label waits.
use std::num::NonZeroUsize;

use crate::{SolverException, actions::ActionCombo};

use super::{
    Breakpoints, Label, Pending, QualityBound, QueuedLayer, Score, Solution, SolveContext,
    Statistics, Trace,
    expand::{BATCH, Expansion, ScoreToBeat},
    search_queue::{SearchQueue, SortedLabels},
};
use crate::tropical::bound_table::most_child_bytes;
use dp_tables::memory::{OutOfMemory, Reservation};

/// No action takes more than 3 seconds, and a duration has to fit in a `u16`.
const MAX_STEPS: u16 = u16::MAX / 3;

/// The search checks between two blocks whether it was cancelled.
const BLOCK: usize = 32_768;

pub(super) struct BeamSearch<'a> {
    context: &'a SolveContext<'a>,
    breakpoints: Breakpoints,
    quality_bound: &'a QualityBound,
    search_queue: SearchQueue,
    pending: Pending<Label>,
    trace: Trace,
    _children: Reservation,
}

impl<'a> BeamSearch<'a> {
    pub fn from_root(
        context: &'a SolveContext<'a>,
        quality_bound: &'a QualityBound,
    ) -> Result<Self, OutOfMemory> {
        let memory = context.memory();
        Ok(Self {
            context,
            quality_bound,
            breakpoints: Breakpoints::new(*context.settings()),
            search_queue: SearchQueue::new(
                Label::root(context, quality_bound.root_bound()),
                memory,
            )?,
            pending: Pending::new(memory),
            trace: Trace::new(memory),
            _children: memory.reserve(most_child_bytes::<Label>(BLOCK))?,
        })
    }

    pub fn initial_width(&self) -> NonZeroUsize {
        // An early finish below max quality only prunes other labels if a table can bound them.
        if self.context.settings().allow_non_max_quality_solutions && self.quality_bound.has_table()
        {
            NonZeroUsize::MIN
        } else {
            NonZeroUsize::MAX
        }
    }

    pub fn has_waiting_labels(&self) -> bool {
        self.search_queue.has_waiting_labels()
    }

    pub fn run(
        &mut self,
        beam_width: NonZeroUsize,
        mut best: Option<Solution>,
        stats: &mut Statistics,
    ) -> Result<Option<Solution>, SolverException> {
        self.pending = Pending::new(self.context.memory());
        let root_bound = self.quality_bound.root_bound();
        while let Some(layer) = self.next_length(beam_width, best.as_ref())? {
            let depth = layer.depth();
            let score_to_beat = self.score_to_beat(best.as_ref());
            let beam = self
                .search_queue
                .take_best(layer, beam_width, score_to_beat, root_bound)?;
            best = self.expand(&beam, depth, best, stats)?;
        }
        Ok(best)
    }

    fn score_to_beat(&self, best: Option<&Solution>) -> ScoreToBeat {
        let settings = self.context.settings();
        ScoreToBeat::new(best, settings.required_quality(), settings.max_quality())
    }

    fn accept(
        &mut self,
        depth: u16,
        children: Vec<Label>,
        mut best: Option<Solution>,
    ) -> Result<Option<Solution>, OutOfMemory> {
        let sim = &self.context.settings().simulator_settings;
        for mut child in children {
            if child.progress >= sim.max_progress {
                let steps = child.action.map_or(0, ActionCombo::steps);
                let score = Score {
                    quality: child.quality,
                    steps: depth + u16::from(steps),
                    duration: child.duration,
                };
                if best
                    .as_ref()
                    .is_none_or(|best| score.improves(best.score, sim.max_quality))
                {
                    best = Some(Solution {
                        score,
                        actions: self.trace.actions(child.entry()),
                    });
                }
            } else {
                while let Err(refused) = self.pending.push(child) {
                    self.free_memory(best.as_ref())?;
                    child = refused;
                }
            }
        }
        Ok(best)
    }

    /// Aeneas cannot translate a loop with `?` inside another loop, so this is separate from
    /// `expand`.
    fn accept_all(
        &mut self,
        depth: u16,
        batches: Vec<Vec<Label>>,
        mut best: Option<Solution>,
        stats: &mut Statistics,
    ) -> Result<Option<Solution>, OutOfMemory> {
        for batch in batches {
            stats.generated_labels = stats.generated_labels.saturating_add(batch.len());
            best = self.accept(depth, batch, best)?;
        }
        Ok(best)
    }

    fn expand(
        &mut self,
        labels: &SortedLabels,
        depth: u16,
        mut best: Option<Solution>,
        stats: &mut Statistics,
    ) -> Result<Option<Solution>, SolverException> {
        let score_to_beat = self.score_to_beat(best.as_ref());
        let record_bytes = Trace::record_bytes(labels.len());
        let copy_bytes = labels.len() * size_of::<Label>();
        let filled = labels.groups().iter().filter(|group| !group.is_empty());
        // Each batch prepares its actions again, so the groups of a small layer share batches.
        let shares_batches = filled.count() > 1
            && labels.len() <= BLOCK
            && self.context.memory().left() >= record_bytes + copy_bytes;
        let joined = if shares_batches {
            labels.concat(self.context.memory()).ok()
        } else {
            None
        };
        let groups = match &joined {
            Some(labels) => std::slice::from_ref(labels),
            None => labels.groups(),
        };
        let memory = self.context.memory();
        memory.make_room(record_bytes, || self.free_memory(best.as_ref()))?;
        let mut batches = Vec::new();
        for group in groups.iter().filter(|group| !group.is_empty()) {
            // The closure makes formal verification easier than a method path does.
            #[expect(clippy::redundant_closure_for_method_calls)]
            let recorded = self.trace.record(group, |label| label.entry())?;
            batches.extend(recorded.chunks(BATCH));
        }
        for block in batches.chunks(BLOCK / BATCH) {
            if self.context.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            let expansion = Expansion::new(
                *self.context.settings(),
                &self.breakpoints,
                self.quality_bound,
                depth,
                score_to_beat,
            );
            let children = expansion.block(block)?;
            let count = block.iter().map(|batch| batch.labels().len()).sum();
            stats.expanded_labels = stats.expanded_labels.saturating_add(count);
            best = self.accept_all(depth, children, best, stats)?;
            if self.pending.exceeds_limit() {
                // A dominated label cannot lead to a better result, so it does not have to wait.
                self.pending.prune(self.quality_bound.root_bound())?;
            }
        }
        self.context.report(stats.expanded_labels);
        Ok(best)
    }

    pub fn forget_expanded(&mut self) -> Option<()> {
        self.search_queue.forget_expanded()
    }

    fn free_memory(&mut self, best: Option<&Solution>) -> Result<(), OutOfMemory> {
        if self.forget_expanded().is_some() {
            return Ok(());
        }
        // `best` can be better than when these labels were added.
        let score_to_beat = self.score_to_beat(best);
        if (self.pending).retain(|label, depth| score_to_beat.eligible(label.upper, depth)) > 0 {
            return Ok(());
        }
        self.pending.prune_once(self.quality_bound.root_bound())
    }

    fn next_length(
        &mut self,
        beam_width: NonZeroUsize,
        best: Option<&Solution>,
    ) -> Result<Option<QueuedLayer<Label>>, SolverException> {
        let depth = self.pending.next_depth();
        if !self.pending.waiting() && usize::from(depth) >= self.search_queue.depths() {
            return Ok(None);
        }
        if self.context.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        // The longest action combo has 3 steps. Keep this check before `advance`. It makes formal
        // verification easier, because the depth then cannot overflow in `advance`.
        if depth > MAX_STEPS - 3 {
            return Err(SolverException::SearchQueueCapacityExceeded);
        }
        while self.context.memory().left() + self.pending.advance_bytes()
            < self.search_queue.take_best_bytes(&self.pending, beam_width)
        {
            if self.free_memory(best).is_err() {
                break;
            }
        }
        Ok(Some(self.pending.advance()))
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::synthesis_only, *};
    use crate::{AtomicFlag, tropical::ProgressReporter};
    use dp_tables::memory::MemoryBudget;

    #[test]
    fn labels_outside_the_beam_wait_for_the_next_run() {
        let mut settings = synthesis_only();
        settings.simulator_settings.max_progress = 3000;
        settings.simulator_settings.max_durability = 5;
        let stop = AtomicFlag::new();
        let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {}))
            .unwrap()
            .without_table();
        let quality = context
            .get_or_build_quality_bound(&mut Statistics::default())
            .unwrap();
        // Distinct progress prevents dominance. Every action exhausts durability, so only this layer
        // is expanded.
        let labels: Vec<_> = (0..10)
            .map(|progress| Label {
                progress,
                ..Label::root(&context, quality.root_bound())
            })
            .collect();
        let mut search = BeamSearch {
            search_queue: SearchQueue::with_waiting(labels, quality.root_bound()),
            ..BeamSearch::from_root(&context, quality).unwrap()
        };
        let mut stats = Statistics::default();
        for (width, expanded, finished) in [(4, 4, false), (5, 9, false), (6, 10, true)] {
            let width = NonZeroUsize::new(width).unwrap();
            search.run(width, None, &mut stats).unwrap();
            assert_eq!(
                (stats.expanded_labels, !search.has_waiting_labels()),
                (expanded, finished)
            );
        }
    }

    /// Call `test` with a search that has not started, and with 1000 labels that do not dominate each
    /// other.
    fn with_labels(test: impl FnOnce(BeamSearch<'_>, Vec<Label>)) {
        let stop = AtomicFlag::new();
        let context = SolveContext::new(synthesis_only(), &stop, ProgressReporter::new(&|_| {}))
            .unwrap()
            .without_table();
        let quality = context
            .get_or_build_quality_bound(&mut Statistics::default())
            .unwrap();
        let labels = (0..1000)
            .map(|progress| Label {
                progress,
                ..Label::root(&context, quality.root_bound())
            })
            .collect();
        test(BeamSearch::from_root(&context, quality).unwrap(), labels);
    }

    fn unbeatable(search: &BeamSearch<'_>) -> Solution {
        Solution {
            score: Score {
                quality: search.context.settings().max_quality(),
                steps: 0,
                duration: 0,
            },
            actions: Vec::new(),
        }
    }

    #[test]
    fn a_layer_that_cannot_improve_the_finish_needs_no_memory() {
        with_labels(|mut search, labels| {
            search.search_queue =
                SearchQueue::with_waiting(labels, search.quality_bound.root_bound());
            let best = Some(unbeatable(&search));
            let memory = search.context.memory();
            let _held = memory.reserve(memory.left() - (16 << 10)).unwrap();
            let result = search.run(NonZeroUsize::MAX, best, &mut Statistics::default());
            assert_eq!(result.err(), None);
        });
    }

    #[test]
    fn a_small_layer_is_expanded_without_memory_for_a_copy() {
        with_labels(|mut search, labels| {
            let labels = SortedLabels::new(labels, search.quality_bound.root_bound());
            let bytes = Trace::record_bytes(labels.len());
            assert!(bytes < labels.len() * size_of::<Label>());
            let best = Some(unbeatable(&search));
            let memory = search.context.memory();
            let _held = memory.reserve(memory.left() - 2 * bytes).unwrap();
            let result = search.expand(&labels, 0, best, &mut Statistics::default());
            assert_eq!(result.err(), None);
        });
    }

    #[test]
    fn labels_that_cannot_improve_the_finish_are_freed_first() {
        with_labels(|mut search, labels| {
            for label in labels {
                assert!(search.pending.push(label).is_ok());
            }
            search.free_memory(None).unwrap();
            assert!(search.pending.waiting(), "no label dominates another one");
            assert!(search.free_memory(None).is_err());
            search.free_memory(Some(&unbeatable(&search))).unwrap();
            assert!(!search.pending.waiting());
        });
    }

    #[test]
    fn a_refused_label_fits_after_a_prune() {
        with_labels(|search, labels| {
            let root_bound = search.quality_bound.root_bound();
            let memory = MemoryBudget::new(64 << 10);
            let mut pending = Pending::new(&memory);
            let label = labels[7];
            for _ in 0..2 {
                // The same label again and again, so a prune leaves one.
                let mut pushed = 0;
                let refused = loop {
                    let left = memory.left();
                    if let Err(refused) = pending.push(label) {
                        assert_eq!(memory.left(), left);
                        break refused;
                    }
                    pushed += 1;
                };
                assert!(pushed > 100);
                assert_eq!(refused.progress, label.progress);
                pending.prune_once(root_bound).unwrap();
                assert!(pending.push(refused).is_ok());
                assert_eq!(pending.prune_once(root_bound), Err(OutOfMemory));
                pending.advance();
            }
        });
    }
}
