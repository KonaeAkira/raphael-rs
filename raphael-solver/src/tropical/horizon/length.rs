//! At one fixed length, every finish reaches the cap. Minimize its duration.
use super::{
    AtLength, BoundTiming, CHUNK, Candidate, Checks, DurabilityGraph, HorizonSettings,
    HorizonSolver, Label, LabelCounts, OnceCell, Pending, ProgressInSteps, PrunedLayer, Query,
    Score, SimulationState, SolverException, Statistics, Trace, TryReserveError, Verdict,
    WasteNotRule,
    bound::{self, RemainingLayers},
    duration, into_parts, quality_bound_is_due, search_work,
};
use rayon::prelude::*;
use std::num::NonZeroU8;

pub(super) struct FixedLength<'a> {
    steps: NonZeroU8,
    query: &'a Query<'a>,
    settings: HorizonSettings,
    timing: BoundTiming,
    layers: RemainingLayers<'a>,
    durability_graph: &'a mut Option<DurabilityGraph>,
    durability: &'a OnceCell<Option<ProgressInSteps>>,
    frontier: Frontier,
}

struct Frontier {
    pending: Pending<Label>,
    trace: Trace,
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
        let prepared = solver.bound.prepare(steps, solver.query.stop(), stats);
        let Some(layers) = bound::optional(prepared)? else {
            return Ok(None);
        };
        let frontier = Frontier::from_root(solver.settings)?;
        stats.generated_labels += 1;
        Ok(Some(Self {
            steps,
            query: solver.query,
            settings: solver.settings,
            timing: solver.timing,
            layers,
            durability_graph: &mut solver.durability_graph,
            durability: &solver.durability,
            frontier,
        }))
    }

    pub(super) fn next_prefixes(&mut self) -> Result<Option<PrunedLayer<Label>>, SolverException> {
        if self
            .layers
            .next_layer(self.frontier.written_bytes)
            .is_none()
        {
            return Ok(None);
        }
        if self.query.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        let (_, layer) = self.frontier.pending.advance().into_depth_and_layer();
        Ok(Some(layer.prune(self.settings.waste_not_rule())?))
    }

    pub(super) fn expand(
        &mut self,
        prefixes: PrunedLayer<Label>,
        stats: &mut Statistics,
    ) -> Result<Verdict, SolverException> {
        let parts = into_parts(prefixes)?;
        let mut left = parts.iter().map(Vec::len).sum::<usize>();
        self.frontier.record_size(left);
        let progress = HorizonSolver::durability_bound(
            self.query.settings(),
            self.query.stop(),
            self.layers.current(),
            self.durability_graph,
            self.durability,
            left,
            stats,
        )?;
        let progress_bytes = progress.map_or(0, ProgressInSteps::bytes)
            + self
                .durability_graph
                .as_ref()
                .map_or(0, DurabilityGraph::bytes);
        for part in parts {
            if self.query.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            let other = progress_bytes + left * size_of::<Label>();
            self.query
                .make_room(other + self.frontier.bytes(), &mut self.layers)?;
            let checks = Checks {
                settings: self.settings,
                bound: self.layers.current(),
                quality_bound: self.query.cached_quality_bound(),
                durability: progress,
            };
            self.frontier.expand_part(&part, &checks, stats)?;
            if self.needs_contour(&checks, stats)? {
                let quality = self.query.build_quality_bound(
                    other + self.frontier.bytes(),
                    &mut self.layers,
                    stats,
                )?;
                if !quality.root_may_reach_cap() {
                    return Ok(Verdict::Excluded);
                }
                self.frontier
                    .pending
                    .retain(|v| quality.may_reach_cap(v.state));
            }
            self.frontier
                .prune_if_full(self.settings.waste_not_rule())?;
            left -= part.len();
        }
        self.query.report(stats.expanded_labels);
        Ok(Verdict::Unknown)
    }

    fn needs_contour(
        &self,
        checks: &Checks<'_>,
        stats: &Statistics,
    ) -> Result<bool, SolverException> {
        // The tables that `Bound::choose_prices` added are part of the cost of the search.
        let work = search_work(stats).saturating_add(checks.bound.chosen_work());
        // Any finish already proves the cap is reachable.
        Ok(self.frontier.fastest.is_none()
            && checks.quality_bound.is_none()
            && (self.frontier.pending.exceeds_limit()
                || self.timing == BoundTiming::AfterEqualWork
                    && quality_bound_is_due(self.query, checks.bound.layer_size(), work)?))
    }

    pub(super) fn finish(self) -> Result<AtLength, SolverException> {
        if self.query.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        let Some(last) = self.frontier.fastest else {
            return Ok(AtLength::Exhausted(self.frontier.counts));
        };
        Ok(AtLength::Fastest(Candidate {
            actions: self.frontier.trace.actions(last.entry()),
            score: Score {
                quality: last.state.quality,
                steps: u16::from(self.steps.get()),
                duration: duration(self.steps.get(), last.slow_steps),
            },
        }))
    }
}

impl Frontier {
    fn from_root(settings: HorizonSettings) -> Result<Self, TryReserveError> {
        let mut pending = Pending::new();
        pending.push(Label {
            state: SimulationState::new(&settings.simulator_settings),
            slow_steps: 0,
            parent: 0,
            action: None,
        })?;
        Ok(Self {
            pending,
            trace: Trace::new(),
            fastest: None,
            counts: LabelCounts::default(),
            written_bytes: 0,
        })
    }

    fn bytes(&self) -> usize {
        self.pending.bytes() + self.trace.bytes()
    }

    fn record_size(&mut self, count: usize) {
        // The sum over all layers can exceed `usize` on the web.
        self.written_bytes = self
            .written_bytes
            .saturating_add(count.saturating_mul(size_of::<Label>()));
    }

    fn prune_if_full(&mut self, rule: WasteNotRule) -> Result<(), TryReserveError> {
        if self.pending.exceeds_limit() {
            if let Some(best) = self.fastest {
                self.pending.retain(|v| v.may_improve(&best));
            }
            self.pending.prune(rule)?;
        }
        Ok(())
    }

    fn expand_part(
        &mut self,
        prefixes: &[Label],
        checks: &Checks<'_>,
        stats: &mut Statistics,
    ) -> Result<(), SolverException> {
        // The closure simplifies formal verification of the trace.
        #[expect(clippy::redundant_closure_for_method_calls)]
        let input = self.trace.record(prefixes, |label| label.entry())?;
        let batches = input
            .par_chunks(CHUNK)
            .map(|chunk| Ok((checks.expand(&chunk)?, checks.count(chunk.labels()))))
            .collect::<Result<Vec<_>, TryReserveError>>()?;
        for (children, counts) in batches {
            self.counts += counts;
            stats.expanded_labels += counts.expanded;
            stats.generated_labels += children.len();
            for child in children {
                if child.state.progress >= checks.settings.max_progress() {
                    if self.fastest.is_none_or(|best| child.faster_than(&best)) {
                        self.fastest = Some(child);
                    }
                } else if self.fastest.is_none_or(|best| child.may_improve(&best)) {
                    self.pending.push(child)?;
                }
            }
        }
        Ok(())
    }
}
