//! Exact fixed-length search for macros that reach max quality. The simulator decides which
//! actions are legal, and the bounds can only rule out macros. If Horizon gives up at a length,
//! Contour solves the whole craft from the start.
mod expand;
mod length;
mod no_answer;
mod pareto_front;
mod progress_bound;
mod quality_limit;
pub(super) mod reward_in_steps;
mod settings;

use super::{
    CellUpdates, CheckedSettings, CraftSettings, Solution, SolveContext, Statistics, TableCost,
    contour::quality_bound::{ColumnWidth, QualityBound},
    template_graph::Template,
};
use crate::{SolverException, actions::FULL_SEARCH_ACTIONS, utils::ScopedTimer};

use dp_tables::{BuildError, Graph, Recurrence, Transition, done_if, memory::OutOfMemory};
use length::FixedLength;
pub(super) use no_answer::{NoAnswer, Reason};
use progress_bound::{ProgressGraph, ProgressInSteps};
use reward_in_steps::{Edge, LayerBound, Requirement, RewardInSteps, Verdict};
use settings::HorizonSettings;
use std::cell::OnceCell;
use std::num::NonZeroU8;
use std::ops::AddAssign;

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
const NODE_LIMIT: usize = 24_000;
/// The median of 476 crafts in a native build on a GitHub runner.
const UPDATES_PER_LABEL: u64 = 3_900;

enum AtLength {
    Fastest(Solution),
    Exhausted(LabelCounts),
    Stalled,
}

pub(super) type RewardRule =
    fn(&Graph<Template, Edge>, u16) -> Result<Recurrence<Template, Edge>, BuildError>;

struct HorizonSolver<'a> {
    context: &'a SolveContext<'a>,
    settings: HorizonSettings,
    bound: RewardInSteps,
    timing: BoundTiming,
    progress_graph: Option<ProgressGraph>,
    progress_bound: OnceCell<Option<ProgressInSteps>>,
}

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
    fn solve(&mut self, stats: &mut Statistics) -> Result<Solution, NoAnswer> {
        let mut previous = None;
        for steps in self.bound.candidate_lengths() {
            let quality_bound = self.prepare_quality_bound(steps, previous, stats)?;
            if quality_bound.is_some_and(|bound| !bound.root_may_reach_max_quality()) {
                return Err(Reason::MaxQualityOutOfReach.into());
            }
            if self.check_length(steps, stats)? == Verdict::Impossible {
                previous = None;
                continue;
            }
            match self.fastest_finish(steps, quality_bound, stats)? {
                AtLength::Fastest(winner) => return Ok(winner),
                AtLength::Stalled => return Err(Reason::SearchStalled.into()),
                AtLength::Exhausted(counts) => previous = Some(counts),
            }
        }
        Err(Reason::NoLengthLeft.into())
    }

    fn fastest_finish(
        &mut self,
        steps: NonZeroU8,
        quality_bound: Option<&QualityBound>,
        stats: &mut Statistics,
    ) -> Result<AtLength, NoAnswer> {
        let context = self.context;
        let mut search = FixedLength::from_root(self, steps, stats)?;
        let mut quality_bound = quality_bound;
        let mut fastest = None;
        while let Some(parts) = search.next_layer(fastest)? {
            let progress_bound = search.progress_bound(&parts, stats)?;
            for labels in parts {
                fastest = search.expand(&labels, progress_bound, quality_bound, fastest, stats)?;
                if fastest.is_none() && quality_bound.is_none() && search.is_expensive(stats)? {
                    let bound = search.build_quality_bound(stats)?;
                    if !bound.root_may_reach_max_quality() {
                        return Err(Reason::MaxQualityOutOfReach.into());
                    }
                    search.keep_promising(bound);
                    quality_bound = Some(bound);
                }
                search.prune_if_large(fastest)?;
            }
            context.report(stats.expanded_labels);
        }
        Ok(search.finish(fastest, quality_bound)?)
    }
}

pub(super) fn shortest_at_max_quality(
    context: &SolveContext<'_>,
    stats: &mut Statistics,
) -> Result<Solution, NoAnswer> {
    let _timer = ScopedTimer::new("Tropical / Horizon");
    // Horizon still runs if max quality is required, because it can prove that there is no solution.
    let settings = context.settings();
    if settings.allow_non_max_quality_solutions
        && quality_limit::max_quality_verdict(&settings) == Verdict::Impossible
    {
        return Err(Reason::MaxQualityOutOfReach.into());
    }
    HorizonSolver::with_reward_bound(context, stats)?.solve(stats)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoundTiming {
    BeforeLength,
    AfterEqualWork,
}

impl CellUpdates {
    fn for_labels(labels: u64) -> Self {
        Self(labels.saturating_mul(UPDATES_PER_LABEL))
    }
}

fn search_work(stats: &Statistics) -> CellUpdates {
    CellUpdates::for_labels(stats.expanded_labels as u64)
}

fn quality_bound_is_due(
    context: &SolveContext<'_>,
    layer_size: usize,
    work: CellUpdates,
) -> Result<bool, SolverException> {
    // Planning takes time too. Tests always plan.
    let small = if cfg!(test) { 0 } else { layer_size };
    if work <= CellUpdates::for_labels(small as u64) {
        return Ok(false);
    }
    Ok(match context.quality_bound_cost()? {
        TableCost::NoTable => true,
        TableCost::Fill(table_work) => work >= table_work,
    })
}

#[derive(Clone, Copy, Default)]
struct LabelCounts {
    expanded: usize,
    /// How many of them the bounds of this length allow with one step fewer.
    one_fewer: usize,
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
    /// The growth increases with each length until one succeeds.
    fn stalled(self) -> bool {
        self.expanded + self.two_fewer <= 2 * self.one_fewer
    }

    fn forecast(self) -> u64 {
        let n = self.expanded as u64;
        (n * n / self.one_fewer.max(1) as u64).min(n * FULL_SEARCH_ACTIONS.len() as u64)
    }
}

impl<'a> HorizonSolver<'a> {
    fn check_length(
        &mut self,
        steps: NonZeroU8,
        stats: &mut Statistics,
    ) -> Result<Verdict, SolverException> {
        self.bound
            .check_length(steps, search_work(stats), self.context.stop(), stats)
    }

    fn prepare_quality_bound(
        &mut self,
        steps: NonZeroU8,
        previous: Option<LabelCounts>,
        stats: &mut Statistics,
    ) -> Result<Option<&'a QualityBound>, NoAnswer> {
        let context = self.context;
        if let Some(bound) = context.cached_quality_bound() {
            return Ok(Some(bound));
        }
        if !self.settings.allow_non_max_quality_solutions {
            return Ok(None);
        }
        let stalled = previous.is_some_and(LabelCounts::stalled);
        if !stalled && !self.bound.stopped_early {
            if self.timing == BoundTiming::AfterEqualWork
                || !self.length_is_expensive(steps, previous, stats)?
            {
                return Ok(None);
            }
            // Wide columns seldom rule out max quality. Wait until the search justifies the cost.
            if context.quality_bound_column_width()? == Some(ColumnWidth::Wide) {
                self.timing = BoundTiming::AfterEqualWork;
                return Ok(None);
            }
        }
        let free = || self.bound.free_least_useful().ok_or(OutOfMemory);
        let bound = context.build_quality_bound(free, stats)?;
        if stalled && !bound.has_table() {
            return Err(Reason::SearchStalled.into());
        }
        Ok(Some(bound))
    }

    fn length_is_expensive(
        &self,
        steps: NonZeroU8,
        previous: Option<LabelCounts>,
        stats: &Statistics,
    ) -> Result<bool, SolverException> {
        const MISSES: u8 = 4;
        let first = *self.bound.candidate_lengths.start();
        Ok(steps.get() - first >= MISSES
            || stats.expanded_labels > self.bound.layer_size()
            || match previous {
                Some(previous) => {
                    let work = CellUpdates::for_labels(previous.forecast());
                    quality_bound_is_due(self.context, self.bound.layer_size(), work)?
                }
                None => false,
            })
    }

    fn with_reward_bound(
        context: &'a SolveContext<'a>,
        stats: &mut Statistics,
    ) -> Result<Self, NoAnswer> {
        let craft = context.settings();
        let settings = HorizonSettings::new(craft);
        let requirement = Requirement::select(&craft.simulator_settings);
        let bound = Self::price_bound(context, settings, requirement, stats);
        let may_lack_progress = match &bound {
            Ok(bound) => *bound.candidate_lengths.start() > DEFAULT_HORIZON,
            Err(NoAnswer::GaveUp(_)) => true,
            Err(NoAnswer::Failed(_)) => false,
        };
        let progress_graph = if requirement == Requirement::Quality && may_lack_progress {
            Self::check_progress(context, stats)?
        } else {
            None
        };
        Ok(Self {
            context,
            settings,
            bound: bound?,
            timing: if settings.allow_non_max_quality_solutions {
                BoundTiming::BeforeLength
            } else {
                BoundTiming::AfterEqualWork
            },
            progress_graph,
            progress_bound: OnceCell::new(),
        })
    }

    fn price_bound(
        context: &SolveContext<'_>,
        settings: HorizonSettings,
        requirement: Requirement,
        stats: &mut Statistics,
    ) -> Result<RewardInSteps, NoAnswer> {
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
        RewardInSteps::build(
            settings,
            requirement,
            context.reward_rule(),
            contour_is_cheaper,
            context.memory(),
            context.stop(),
            stats,
        )
    }

    fn check_progress(
        context: &SolveContext<'_>,
        stats: &mut Statistics,
    ) -> Result<Option<ProgressGraph>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon / Progress Certificate");
        let stop = context.stop();
        let graph = reward_in_steps::optional(ProgressGraph::explore(
            context.settings(),
            context.memory(),
            stop,
        ))?;
        if let Some(graph) = &graph
            && reward_in_steps::optional(graph.check_progress(stop, stats))?
                == Some(Verdict::Impossible)
        {
            return Err(SolverException::NoSolution);
        }
        Ok(graph)
    }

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
                let built = reward_in_steps::optional(built)?;
                progress_bound.get_or_init(|| built)
            }
        };
        Ok(table.as_ref())
    }
}

#[cfg(test)]
pub(super) mod tests;
