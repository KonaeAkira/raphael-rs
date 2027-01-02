//! A pass visits the macro lengths in increasing order and expands at most `width` labels of
//! each length. The other labels wait for the next pass, which has a larger width. The best
//! macro is optimal when no label waits.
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

/// The duration of a macro with more steps might not fit in a `u16`. No action takes more
/// than 3 seconds.
const MAX_STEPS: u16 = u16::MAX / 3;

/// The labels that are expanded before their children are collected. The search checks
/// between two blocks whether it was cancelled or `pending` exceeds its limit.
const BLOCK: usize = 32_768;

pub(super) struct Beam<'a> {
    context: &'a SolveContext<'a>,
    breakpoints: Breakpoints,
    quality_bound: &'a QualityBound,
    search_queue: SearchQueue,
    pending: Pending<Label>,
    pub best_finish: Option<Solution>,
    trace: Trace,
    /// For the children of a block.
    _children: Reservation,
}

impl<'a> Beam<'a> {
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
            best_finish: None,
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

    pub fn search_pass(
        &mut self,
        width: NonZeroUsize,
        stats: &mut Statistics,
    ) -> Result<(), SolverException> {
        self.pending = Pending::new(self.context.memory());
        let root_bound = self.quality_bound.root_bound();
        while let Some(layer) = self.next_length(width)? {
            let depth = layer.depth();
            let score_to_beat = self.score_to_beat();
            let best = self
                .search_queue
                .take_best(layer, width, score_to_beat, root_bound)?;
            self.expand(&best, depth, score_to_beat, stats)?;
        }
        Ok(())
    }

    fn score_to_beat(&self) -> ScoreToBeat {
        let settings = self.context.settings();
        ScoreToBeat::new(
            self.best_finish.as_ref(),
            settings.required_quality(),
            settings.max_quality(),
        )
    }

    fn accept(&mut self, depth: u16, children: Vec<Label>) -> Result<(), OutOfMemory> {
        let sim = &self.context.settings().simulator_settings;
        for mut child in children {
            if child.progress >= sim.max_progress {
                let steps = child.action.map_or(0, ActionCombo::steps);
                let score = Score {
                    quality: child.quality,
                    steps: depth + u16::from(steps),
                    duration: child.duration,
                };
                (self.trace).consider(&mut self.best_finish, sim.max_quality, score, child.entry());
            } else {
                while let Err(refused) = self.pending.push(child) {
                    self.free_memory()?;
                    child = refused;
                }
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
    ) -> Result<(), OutOfMemory> {
        for batch in batches {
            stats.generated_labels = stats.generated_labels.saturating_add(batch.len());
            self.accept(depth, batch)?;
        }
        Ok(())
    }

    fn expand(
        &mut self,
        labels: &SortedLabels,
        depth: u16,
        score_to_beat: ScoreToBeat,
        stats: &mut Statistics,
    ) -> Result<(), SolverException> {
        let record_bytes = Trace::record_bytes(labels.len());
        let copy_bytes = labels.len() * size_of::<Label>();
        let filled = labels.groups().iter().filter(|group| !group.is_empty());
        // Each batch prepares its actions again, so the groups of a small layer share batches if
        // there is memory for a copy.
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
        memory.make_room(record_bytes, || self.free_memory())?;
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
            self.accept_all(depth, children, stats)?;
            if self.pending.exceeds_limit() {
                // A label that is dominated now cannot lead to a better result than the label
                // that dominates it, so it does not have to wait until its layer is taken.
                self.pending.prune(self.quality_bound.root_bound())?;
            }
        }
        self.context.report(stats.expanded_labels);
        Ok(())
    }

    /// See `SearchQueue::forget_expanded`.
    pub fn forget_expanded(&mut self) -> Option<()> {
        self.search_queue.forget_expanded()
    }

    /// Free the part of the memory that the search needs the least.
    fn free_memory(&mut self) -> Result<(), OutOfMemory> {
        if self.forget_expanded().is_some() {
            return Ok(());
        }
        // `best_finish` can be better than when these labels were added.
        let score_to_beat = self.score_to_beat();
        if (self.pending).retain(|label, depth| score_to_beat.eligible(label.upper, depth)) > 0 {
            return Ok(());
        }
        self.pending.prune_once(self.quality_bound.root_bound())
    }

    fn next_length(
        &mut self,
        width: NonZeroUsize,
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
            < self.search_queue.take_best_bytes(&self.pending, width)
        {
            // `take_best` can need less, because it first removes the labels that cannot improve
            // `best_finish`.
            if self.free_memory().is_err() {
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
    fn labels_beyond_the_width_wait_for_the_next_pass() {
        let mut settings = synthesis_only();
        settings.simulator_settings.max_progress = 3000;
        settings.simulator_settings.max_durability = 5;
        let stop = AtomicFlag::new();
        let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {}))
            .unwrap()
            .without_table();
        let quality = context
            .quality_with_cp_and_durability(&mut Statistics::default())
            .unwrap();
        // Distinct progress prevents dominance. Every action exhausts durability, so only this layer
        // is expanded.
        let labels: Vec<_> = (0..10)
            .map(|progress| Label {
                progress,
                ..Label::root(&context, quality.root_bound())
            })
            .collect();
        let mut beam = Beam {
            search_queue: SearchQueue::with_waiting(labels, quality.root_bound()),
            ..Beam::from_root(&context, quality).unwrap()
        };
        let mut stats = Statistics::default();
        for (width, expanded, finished) in [(4, 4, false), (5, 9, false), (6, 10, true)] {
            let width = NonZeroUsize::new(width).unwrap();
            beam.search_pass(width, &mut stats).unwrap();
            assert_eq!(
                (stats.expanded_labels, !beam.has_waiting_labels()),
                (expanded, finished)
            );
        }
    }

    /// Call `test` with a search that has not started, and with 1000 labels that do not dominate each
    /// other.
    fn with_labels(test: impl FnOnce(Beam<'_>, Vec<Label>)) {
        let stop = AtomicFlag::new();
        let context = SolveContext::new(synthesis_only(), &stop, ProgressReporter::new(&|_| {}))
            .unwrap()
            .without_table();
        let quality = context
            .quality_with_cp_and_durability(&mut Statistics::default())
            .unwrap();
        let labels = (0..1000)
            .map(|progress| Label {
                progress,
                ..Label::root(&context, quality.root_bound())
            })
            .collect();
        test(Beam::from_root(&context, quality).unwrap(), labels);
    }

    /// Give `beam` a finish that no label can improve.
    fn finish(beam: &mut Beam<'_>) {
        let max_quality = beam.context.settings().max_quality();
        let score = Score {
            quality: max_quality,
            steps: 0,
            duration: 0,
        };
        (beam.trace).consider(&mut beam.best_finish, max_quality, score, None);
        assert!(beam.best_finish.is_some());
    }

    #[test]
    fn a_layer_that_cannot_improve_the_finish_needs_no_memory() {
        with_labels(|mut beam, labels| {
            beam.search_queue = SearchQueue::with_waiting(labels, beam.quality_bound.root_bound());
            finish(&mut beam);
            let memory = beam.context.memory();
            let _held = memory.reserve(memory.left() - (16 << 10)).unwrap();
            let result = beam.search_pass(NonZeroUsize::MAX, &mut Statistics::default());
            assert!(result.is_ok(), "{result:?}");
        });
    }

    #[test]
    fn a_small_layer_is_expanded_without_memory_for_a_copy() {
        with_labels(|mut beam, labels| {
            let labels = SortedLabels::new(labels, beam.quality_bound.root_bound());
            let bytes = Trace::record_bytes(labels.len());
            assert!(bytes < labels.len() * size_of::<Label>());
            finish(&mut beam);
            let score_to_beat = beam.score_to_beat();
            let memory = beam.context.memory();
            let _held = memory.reserve(memory.left() - 2 * bytes).unwrap();
            let result = beam.expand(&labels, 0, score_to_beat, &mut Statistics::default());
            assert!(result.is_ok(), "{result:?}");
        });
    }

    #[test]
    fn labels_that_cannot_improve_the_finish_are_freed_first() {
        with_labels(|mut beam, labels| {
            for label in labels {
                assert!(beam.pending.push(label).is_ok());
            }
            beam.free_memory().unwrap();
            assert!(beam.pending.waiting(), "no label dominates another one");
            assert!(beam.free_memory().is_err());
            finish(&mut beam);
            beam.free_memory().unwrap();
            assert!(!beam.pending.waiting());
        });
    }

    #[test]
    fn a_refused_label_fits_after_a_prune() {
        with_labels(|beam, labels| {
            let root_bound = beam.quality_bound.root_bound();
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
