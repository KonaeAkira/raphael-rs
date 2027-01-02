//! At one fixed length, every finish reaches max quality. Minimize its duration.
use super::{
    AtLength, BoundTiming, HorizonSolver, LabelCounts,
    expand::{CHUNK, Expansion, PART, into_parts},
    pareto_front::Label,
    progress_bound::{ProgressGraph, ProgressInSteps},
    quality_bound_is_due, search_work,
    settings::HorizonSettings,
    step_bound::{self, RemainingLayers, Verdict},
};
use crate::{
    SolverException,
    tropical::{
        Score, Solution, SolveContext, Statistics,
        bound_table::most_child_bytes,
        layer::{Pending, PrunedLayer, copy_bytes},
        polyfill,
        trace::Trace,
    },
};
use dp_tables::memory::{MemoryBudget, OutOfMemory, Reservation};
use raphael_sim::SimulationState;
use rayon::prelude::*;
use std::{cell::OnceCell, num::NonZeroU8};

pub(super) struct FixedLength<'a> {
    steps: NonZeroU8,
    context: &'a SolveContext<'a>,
    settings: HorizonSettings,
    timing: BoundTiming,
    layers: RemainingLayers<'a>,
    progress_graph: &'a mut Option<ProgressGraph>,
    progress_bound: &'a OnceCell<Option<ProgressInSteps>>,
    frontier: Frontier,
}

struct Frontier {
    pending: Pending<Label>,
    trace: Trace,
    /// For the children of a part.
    _children: Reservation,
    fastest: Option<Label>,
    counts: LabelCounts,
    written_bytes: usize,
}

impl<'a> FixedLength<'a> {
    pub(super) fn from_root(
        solver: &'a mut HorizonSolver<'_>,
        steps: NonZeroU8,
        stats: &mut Statistics,
    ) -> Result<Option<Self>, SolverException> {
        let prepared = solver.bound.prepare(steps, solver.context.stop(), stats);
        let Some(layers) = step_bound::optional(prepared)? else {
            return Ok(None);
        };
        let frontier = Frontier::from_root(solver.settings, solver.context.memory())?;
        stats.generated_labels += 1;
        Ok(Some(Self {
            steps,
            context: solver.context,
            settings: solver.settings,
            timing: solver.timing,
            layers,
            progress_graph: &mut solver.progress_graph,
            progress_bound: &solver.progress_bound,
            frontier,
        }))
    }

    pub(super) fn next_labels(&mut self) -> Result<Option<PrunedLayer<Label>>, SolverException> {
        if self
            .layers
            .next_layer(self.frontier.written_bytes)
            .is_none()
        {
            return Ok(None);
        }
        if self.context.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        while self.context.memory().left() + self.frontier.pending.advance_bytes()
            < self.frontier.next_bytes()
        {
            // `Layer::prune` can need less, because it copies only the labels that are left.
            if self.free_memory().is_err() {
                break;
            }
        }
        let (_, layer) = self.frontier.pending.advance().into_depth_and_layer();
        Ok(Some(layer.prune(self.settings.waste_not_rule(), PART)?))
    }

    pub(super) fn expand(
        &mut self,
        labels: PrunedLayer<Label>,
        stats: &mut Statistics,
    ) -> Result<Verdict, SolverException> {
        let parts = into_parts(labels, self.context.memory())?;
        let count = parts.iter().map(|part| part.len()).sum();
        self.frontier.record_size(count);
        let progress_bound = HorizonSolver::progress_bound(
            self.context,
            self.layers.current(),
            self.progress_graph,
            self.progress_bound,
            count,
            stats,
        )?;
        for part in parts {
            if self.context.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            let memory = self.context.memory();
            memory.make_room(Trace::record_bytes(part.len()), || self.free_memory())?;
            let expansion = Expansion {
                settings: self.settings,
                bound: self.layers.current(),
                quality_bound: self.context.cached_quality_bound(),
                progress_bound,
            };
            let children = self.frontier.children(&part, &expansion)?;
            self.accept(children, stats)?;
            if self.needs_contour(stats)? {
                let bytes = self.context.quality_bound_bytes()?;
                memory.make_room(bytes, || self.free_memory())?;
                let quality = self.context.quality_with_cp_and_durability(stats)?;
                if !quality.root_may_reach_max_quality() {
                    return Ok(Verdict::Excluded);
                }
                self.frontier
                    .pending
                    .retain(|v, _| quality.may_reach_max_quality(v.state));
            }
            if self.frontier.pending.exceeds_limit() {
                self.frontier.remove_slower();
                (self.frontier.pending).prune(self.settings.waste_not_rule())?;
            }
        }
        self.context.report(stats.expanded_labels);
        Ok(Verdict::Unknown)
    }

    fn accept(
        &mut self,
        children: Vec<(Vec<Label>, LabelCounts)>,
        stats: &mut Statistics,
    ) -> Result<(), OutOfMemory> {
        for (children, counts) in children {
            self.frontier.counts += counts;
            stats.expanded_labels += counts.expanded;
            stats.generated_labels += children.len();
            for mut child in children {
                let fastest = &mut self.frontier.fastest;
                if child.state.progress >= self.settings.max_progress() {
                    if fastest.is_none_or(|best| child.faster_than(&best)) {
                        *fastest = Some(child);
                    }
                } else if fastest.is_none_or(|best| child.may_improve(&best)) {
                    while let Err(refused) = self.frontier.pending.push(child) {
                        self.free_memory()?;
                        child = refused;
                    }
                }
            }
        }
        Ok(())
    }

    /// Free the part of the memory that the search needs the least.
    fn free_memory(&mut self) -> Result<(), OutOfMemory> {
        if self.layers.free_least_useful().is_some() {
            return Ok(());
        }
        if self.frontier.remove_slower() > 0 {
            return Ok(());
        }
        (self.frontier.pending).prune_once(self.settings.waste_not_rule())
    }

    fn needs_contour(&self, stats: &Statistics) -> Result<bool, SolverException> {
        let bound = self.layers.current();
        // The tables that `StepBound::choose_prices` added are part of the cost of the search.
        let work = search_work(stats).saturating_add(bound.chosen_work());
        // Any finish already proves max quality is reachable.
        Ok(self.frontier.fastest.is_none()
            && self.context.cached_quality_bound().is_none()
            && (self.frontier.pending.exceeds_limit()
                || self.timing == BoundTiming::AfterEqualWork
                    && quality_bound_is_due(self.context, bound.layer_size(), work)?))
    }

    pub(super) fn finish(self) -> Result<AtLength, SolverException> {
        if self.context.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        let Some(last) = self.frontier.fastest else {
            return Ok(AtLength::Exhausted(self.frontier.counts));
        };
        Ok(AtLength::Fastest(Solution {
            actions: self.frontier.trace.actions(last.entry()),
            score: Score {
                quality: last.state.quality,
                steps: u16::from(self.steps.get()),
                duration: polyfill::duration(self.steps.get(), last.slow_steps),
            },
        }))
    }
}

impl Frontier {
    fn from_root(settings: HorizonSettings, memory: &MemoryBudget) -> Result<Self, OutOfMemory> {
        let mut pending = Pending::new(memory);
        let root = Label {
            state: SimulationState::new(&settings.simulator_settings),
            slow_steps: 0,
            parent: 0,
            action: None,
        };
        pending.push(root).map_err(|_| OutOfMemory)?;
        Ok(Self {
            pending,
            trace: Trace::new(memory),
            _children: memory.reserve(most_child_bytes::<Label>(PART))?,
            fastest: None,
            counts: LabelCounts::default(),
            written_bytes: 0,
        })
    }

    /// The most bytes that pruning the next layer and `into_parts` allocate, in addition to the labels
    /// that they free.
    fn next_bytes(&self) -> usize {
        let counts = self.pending.next_counts();
        let part = counts.iter().sum::<usize>().min(PART) * size_of::<Label>();
        copy_bytes::<Label>(counts).max(part)
    }

    fn record_size(&mut self, count: usize) {
        // The sum over all layers can exceed `usize` on the web.
        self.written_bytes = self
            .written_bytes
            .saturating_add(count.saturating_mul(size_of::<Label>()));
    }

    /// Remove the labels that cannot be better than the fastest finish. Return their number.
    fn remove_slower(&mut self) -> usize {
        self.fastest
            .map_or(0, |best| self.pending.retain(|v, _| v.may_improve(&best)))
    }

    fn children(
        &mut self,
        labels: &[Label],
        expansion: &Expansion<'_>,
    ) -> Result<Vec<(Vec<Label>, LabelCounts)>, SolverException> {
        // The closure simplifies formal verification of the trace.
        #[expect(clippy::redundant_closure_for_method_calls)]
        let input = self.trace.record(labels, |label| label.entry())?;
        let batches = input
            .par_chunks(CHUNK)
            .map(|chunk| Ok((expansion.expand(&chunk)?, expansion.count(chunk.labels()))));
        Ok(batches.collect::<Result<_, OutOfMemory>>()?)
    }
}
