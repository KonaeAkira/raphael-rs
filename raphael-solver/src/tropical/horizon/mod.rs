//! Exact fixed-length search for macros that reach max quality. The simulator decides which
//! actions are legal, and the bounds can only rule out macros. If Horizon gives up at a length,
//! Contour solves the whole craft from the start.
mod expand;
mod length;
mod pareto_front;
mod progress_bound;
mod quality_limit;
mod settings;
pub(super) mod step_bound;

use super::{
    CellUpdates, CheckedSettings, CraftSettings, Solution, SolveContext, Statistics, TableCost,
    contour::quality_bound::ColumnWidth, template_graph::Template,
};
use crate::{SolverException, actions::FULL_SEARCH_ACTIONS, utils::ScopedTimer};

use dp_tables::{
    BuildError, Graph, Recurrence, Transition, memory::OutOfMemory, one_if as done_if,
};
use length::FixedLength;
use progress_bound::{ProgressGraph, ProgressInSteps};
use settings::{HorizonSettings, MaxQualityExcluded};
use std::cell::OnceCell;
use std::num::NonZeroU8;
use std::ops::AddAssign;
use step_bound::{BoundError, Edge, LayerBound, Requirement, StepBound, Verdict};

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
/// A bound with more nodes is not built.
const NODE_LIMIT: usize = 24_000;
/// The number of cell updates (see `Estimate::updates`) that filling Contour's table does in the
/// time in which Horizon expands one label. This is the median of 476 crafts in a native build on
/// a GitHub runner. `StepBound::choose_prices` assumes that updates of Horizon's tables take as long.
const UPDATES_PER_LABEL: u64 = 3_900;

pub(super) enum HorizonResult {
    Solved(Solution),
    /// Only the solve context's plan or bound and the counters survive a handoff.
    Handoff,
}

enum AtLength {
    Fastest(Solution),
    Exhausted(LabelCounts),
    Handoff,
}

pub(super) type RewardRule =
    fn(&Graph<Template, Edge>, u16) -> Result<Recurrence<Template, Edge>, BuildError>;

struct HorizonSolver<'a> {
    context: &'a SolveContext<'a>,
    settings: HorizonSettings,
    bound: StepBound,
    timing: BoundTiming,
    /// The graph for `progress_bound`, if it was explored before the table is needed.
    progress_graph: Option<ProgressGraph>,
    progress_bound: OnceCell<Option<ProgressInSteps>>,
}

/// Bound quality for the remaining progress, or progress for the remaining quality.
/// Charge each action for the CP and durability it spends.
pub(super) fn reward_in_exact_steps(
    graph: &Graph<Template, Edge>,
    demand: u16,
) -> Result<Recurrence<Template, Edge>, BuildError> {
    dp_tables::all(graph)
        .budget(MAX_HORIZON.into())
        .demand(demand)
        .max_plus(|actions, steps, demand_left, reward| {
            actions.best(|Transition { to, edge, gain }| {
                let steps = steps - edge.steps;
                let demand_left = demand_left.saturating_sub(edge.toward_demand);
                let can_stop = steps.is_zero() & demand_left.is_zero() & edge.can_end;
                gain * (reward(to, steps, demand_left) + done_if(can_stop))
            })
        })
}

impl<'a> HorizonSolver<'a> {
    fn solve(&mut self, stats: &mut Statistics) -> Result<HorizonResult, SolverException> {
        let mut previous = None;
        for steps in self.bound.candidate_lengths() {
            if self.should_switch_to_contour(steps, previous.take(), stats)? {
                break;
            }
            if self.prices_rule_out(steps, stats)? {
                continue;
            }
            match self.fastest_finish(steps, stats)? {
                AtLength::Fastest(winner) => return Ok(HorizonResult::Solved(winner)),
                AtLength::Exhausted(counts) => previous = Some(counts),
                AtLength::Handoff => break,
            }
        }
        Ok(HorizonResult::Handoff)
    }

    fn fastest_finish(
        &mut self,
        steps: NonZeroU8,
        stats: &mut Statistics,
    ) -> Result<AtLength, SolverException> {
        let Some(mut search) = FixedLength::from_root(self, steps, stats)? else {
            return Ok(AtLength::Handoff);
        };
        while let Some(labels) = search.next_labels()? {
            if search.expand(labels, stats)? == Verdict::Excluded {
                return Ok(AtLength::Handoff);
            }
        }
        search.finish()
    }
}

pub(super) fn shortest_at_max_quality(
    context: &SolveContext<'_>,
    stats: &mut Statistics,
) -> Result<HorizonResult, SolverException> {
    let _timer = ScopedTimer::new("Tropical / Horizon");
    // If the craft must reach max quality, Horizon still runs, because it can prove that there is no
    // solution.
    let settings = context.settings();
    if settings.allow_non_max_quality_solutions
        && quality_limit::max_quality_verdict(&settings) == Verdict::Excluded
    {
        return Ok(HorizonResult::Handoff);
    }
    let Some(mut solver) = HorizonSolver::with_exact_step_bounds(context, stats)? else {
        return Ok(HorizonResult::Handoff);
    };
    match solver.solve(stats) {
        // Contour can use the memory released by this search.
        Err(SolverException::OutOfMemory | SolverException::SearchQueueCapacityExceeded) => {
            Ok(HorizonResult::Handoff)
        }
        result => result,
    }
}

/// When to build Contour's bound if the search has not stalled and memory does not run short.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundTiming {
    /// Before a length that is expected to be large, or after `MISSES` lengths without a solution.
    BeforeLength,
    /// Once the search has cost as much as filling the table of the bound. A craft that Horizon
    /// solves sooner pays at most for the plan.
    AfterEqualWork,
}

impl CellUpdates {
    /// The work that takes as long as expanding `labels` labels.
    fn for_labels(labels: u64) -> Self {
        Self(labels.saturating_mul(UPDATES_PER_LABEL))
    }
}

fn search_work(stats: &Statistics) -> CellUpdates {
    CellUpdates::for_labels(stats.expanded_labels as u64)
}

/// Whether `work` costs as much as filling the table of Contour's bound. `layer_size` is the one of
/// Horizon's bound.
fn quality_bound_is_due(
    context: &SolveContext<'_>,
    layer_size: usize,
    work: CellUpdates,
) -> Result<bool, SolverException> {
    // Planning takes time too, so do not plan the bound for a small search. Tests always plan it.
    let small = if cfg!(test) { 0 } else { layer_size };
    if work <= CellUpdates::for_labels(small as u64) {
        return Ok(false);
    }
    // If no table fits then the bound costs nothing, and `should_switch_to_contour` returns true
    // once the search stalls.
    Ok(match context.quality_bound_cost()? {
        TableCost::NoTable => true,
        TableCost::Fill(table_work) => work >= table_work,
    })
}

/// The labels of a length that has no solution. The table of `ProgressInSteps` can be built in
/// the middle of a length. The labels expanded before that count, even if this table excludes them.
#[derive(Clone, Copy, Default)]
struct LabelCounts {
    expanded: usize,
    /// How many of them the bounds of this length allow with one step fewer. The search of the
    /// shorter length can have expanded another number, because the bounds have changed since.
    one_fewer: usize,
    /// The same with two steps fewer.
    two_fewer: usize,
}

impl AddAssign for LabelCounts {
    fn add_assign(&mut self, other: Self) {
        self.expanded += other.expanded;
        self.one_fewer += other.one_fewer;
        self.two_fewer += other.two_fewer;
    }
}

impl LabelCounts {
    /// The work grows faster with each length until one succeeds. If the growth slows, full
    /// quality is probably out of reach. A length that the tables exclude counts as zero labels.
    fn stalled(self) -> bool {
        self.expanded + self.two_fewer <= 2 * self.one_fewer
    }

    // This estimates the labels of the next length, and it is not a bound. It continues the growth
    // from `one_fewer` to `expanded`. The number of actions limits it if `one_fewer` is tiny.
    fn forecast(self) -> u64 {
        let n = self.expanded as u64;
        (n * n / self.one_fewer.max(1) as u64).min(n * FULL_SEARCH_ACTIONS.len() as u64)
    }
}

impl<'a> HorizonSolver<'a> {
    fn prices_rule_out(
        &mut self,
        steps: NonZeroU8,
        stats: &mut Statistics,
    ) -> Result<bool, SolverException> {
        let verdict =
            self.bound
                .choose_prices(steps, search_work(stats), self.context.stop(), stats)?;
        Ok(verdict == Verdict::Excluded)
    }

    fn should_switch_to_contour(
        &mut self,
        steps: NonZeroU8,
        previous: Option<LabelCounts>,
        stats: &mut Statistics,
    ) -> Result<bool, SolverException> {
        let stalled = previous.is_some_and(LabelCounts::stalled);
        if self.context.cached_quality_bound().is_some() {
            return Ok(stalled);
        }
        if !self.settings.allow_non_max_quality_solutions {
            return Ok(false);
        }
        let too_expensive = self.length_is_too_expensive(steps, previous, stats)?;
        if !stalled && !self.bound.stopped_early && !too_expensive {
            return Ok(false);
        }
        let bytes = self.context.quality_bound_bytes()?;
        let bound = &mut self.bound;
        let free = || bound.free_least_useful().ok_or(OutOfMemory);
        self.context.memory().make_room(bytes, free)?;
        let quality = self.context.quality_bound(stats)?;
        Ok(!quality.root_may_reach_max_quality() || stalled && !quality.has_table())
    }

    /// Whether to build Contour's bound before the search of this length, because the search is
    /// expected to be large. If the bound has wide columns, this postpones it through `timing`.
    fn length_is_too_expensive(
        &mut self,
        steps: NonZeroU8,
        previous: Option<LabelCounts>,
        stats: &Statistics,
    ) -> Result<bool, SolverException> {
        const MISSES: u8 = 4;
        let first = *self.bound.candidate_lengths.start();
        let expensive = self.timing == BoundTiming::BeforeLength
            && (steps.get() - first >= MISSES
                || stats.expanded_labels > self.bound.layer_size()
                || match previous {
                    Some(previous) => {
                        let work = CellUpdates::for_labels(previous.forecast());
                        quality_bound_is_due(self.context, self.bound.layer_size(), work)?
                    }
                    None => false,
                });
        // Wide columns seldom rule out max quality. Wait until the search justifies the cost.
        if expensive && self.context.quality_bound_column_width()? == Some(ColumnWidth::Wide) {
            self.timing = BoundTiming::AfterEqualWork;
        }
        Ok(expensive && self.timing == BoundTiming::BeforeLength)
    }

    fn with_exact_step_bounds(
        context: &'a SolveContext<'a>,
        stats: &mut Statistics,
    ) -> Result<Option<Self>, SolverException> {
        let craft = context.settings();
        let settings = HorizonSettings::new(craft);
        let requirement = Requirement::select(&craft.simulator_settings);
        let bound = Self::price_bound(context, settings, requirement, stats)?;
        let first = bound.as_ref().map(|b| *b.candidate_lengths.start());
        let mut progress_graph = None;
        if requirement == Requirement::Quality && first.is_none_or(|steps| steps > DEFAULT_HORIZON)
        {
            // Even when Horizon has no candidate length, a progress proof can settle the craft.
            progress_graph = Self::check_progress(context, stats)?;
        }
        Ok(bound.map(|bound| Self {
            context,
            settings,
            bound,
            timing: if settings.allow_non_max_quality_solutions {
                BoundTiming::BeforeLength
            } else {
                BoundTiming::AfterEqualWork
            },
            progress_graph,
            progress_bound: OnceCell::new(),
        }))
    }

    fn price_bound(
        context: &SolveContext<'_>,
        settings: HorizonSettings,
        requirement: Requirement,
        stats: &mut Statistics,
    ) -> Result<Option<StepBound>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon / Bound");
        let craft = context.settings();
        // The search retries a failed estimate when it needs Contour's bound.
        let contour_is_cheaper = |work| {
            craft.allow_non_max_quality_solutions
                && match context.quality_bound_cost() {
                    Ok(TableCost::Fill(cost)) => cost <= work,
                    Ok(TableCost::NoTable) => false,
                    Err(_) => true,
                }
        };
        match StepBound::build(
            settings,
            requirement,
            context.reward_rule(),
            contour_is_cheaper,
            context.memory(),
            context.stop(),
            stats,
        ) {
            Ok(bound) => Ok(Some(bound)),
            Err(BoundError::Interrupted) => Err(SolverException::Interrupted),
            Err(BoundError::MaxQualityExcluded(_))
                if craft.required_quality() == craft.max_quality() =>
            {
                Err(SolverException::NoSolution)
            }
            Err(BoundError::MaxQualityExcluded(_) | BoundError::Unavailable) => Ok(None),
        }
    }

    fn check_progress(
        context: &SolveContext<'_>,
        stats: &mut Statistics,
    ) -> Result<Option<ProgressGraph>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon / Progress Certificate");
        let stop = context.stop();
        let graph = step_bound::optional(ProgressGraph::explore(
            context.settings(),
            context.memory(),
            stop,
        ))?;
        if let Some(graph) = &graph
            && step_bound::optional(graph.check_progress(stop, stats))? == Some(Verdict::Excluded)
        {
            return Err(SolverException::NoSolution);
        }
        Ok(graph)
    }

    // Build the table only if the expanded labels and the `incoming` ones are more than four times
    // `layer_size`, which is one layer for each CP price of the table. This limit affects only the
    // speed.
    fn progress_bound<'b>(
        context: &SolveContext<'_>,
        bound: LayerBound<'_>,
        graph: &mut Option<ProgressGraph>,
        progress_bound: &'b OnceCell<Option<ProgressInSteps>>,
        incoming: usize,
        stats: &mut Statistics,
    ) -> Result<Option<&'b ProgressInSteps>, SolverException> {
        if bound.requirement() != Requirement::Quality
            || stats.expanded_labels + incoming <= 4 * bound.layer_size()
        {
            return Ok(None);
        }
        let table = match progress_bound.get() {
            Some(table) => table,
            None => {
                let _timer = ScopedTimer::new("Tropical / Horizon / Durability Projection");
                let stop = context.stop();
                let graph = match graph.take() {
                    Some(graph) => Ok(graph),
                    None => ProgressGraph::explore(context.settings(), context.memory(), stop),
                };
                let built = graph.and_then(|graph| ProgressInSteps::build(&graph, stop, stats));
                let built = step_bound::optional(built)?;
                progress_bound.get_or_init(|| built)
            }
        };
        Ok(table.as_ref())
    }
}

#[cfg(test)]
pub(super) mod tests;
