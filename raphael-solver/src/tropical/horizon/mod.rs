//! Exact fixed-length search for macros that reach the quality cap.
//!
//! For each length the real simulator determines legality. Relaxed remaining
//! rewards can reject a prefix, but only an exhausted layer can win.
//! Withdrawing from a length delegates the entire query to the all-lengths proof.
mod bound;
mod deferred;
mod durability;
mod length_table;
mod settings;

use super::{
    Candidate, CheckedSettings, CraftSettings, Query, Score, Statistics, best_quality, bound_table,
    contour::{ColumnWidth, PooledQualityBound},
    graph::{BoundError, NodeId},
    label_list::append,
    layer::{Pending, PendingLabel, PrunedLayer},
    shared_action::SharedAction,
    trace::{Entry, Recorded, Trace},
};
use crate::{
    AtomicFlag, SolverException,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo},
    utils::ScopedTimer,
};
use bound::{Axis, Bound, Frozen, LayerBound, SlowLimit};
use deferred::Deferred;
use raphael_sim::{Action, SimulationState};
use rayon::prelude::*;
use settings::{CapExcluded, HorizonSettings};
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::collections::TryReserveError;

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
/// A bound with more nodes is not built.
const NODE_LIMIT: usize = 24_000;
const MAXIMUM_TABLE_BYTES: usize = 1300 << 20;
const CHUNK: usize = 96;
/// Build the pooled bound before a length that is expected to expand more labels than this, unless
/// the columns of its table are wide.
const LARGE_LENGTH: u64 = if cfg!(test) { 8 } else { 4_000_000 };
/// The number of cell updates (see `FittingPlan::work`) that filling Contour's table does in the
/// time in which Horizon expands one label. This is the median of 476 crafts in a native build on
/// a GitHub runner.
const UPDATES_PER_LABEL: u64 = 3_900;

const PART: usize = CHUNK * 512;

#[derive(Clone, Copy)]
struct Label {
    state: SimulationState,
    duration: u16,
    /// A lower bound on the slow steps of every macro of this length that starts with these steps
    /// and reaches the cap. A slow step takes 3 seconds instead of 2.
    least_slow: u8,
    parent: u32,
    /// `None` for the initial state, which has no parent.
    action: Option<ActionCombo>,
}

impl PendingLabel for Label {
    fn state(&self) -> SimulationState {
        self.state
    }

    fn action(&self) -> Option<ActionCombo> {
        self.action
    }

    type Rule = ();

    fn prune(labels: &mut Vec<Self>, depth: u16, (): ()) {
        prune(labels, depth);
    }
}

impl Label {
    // A larger progress value can force premature completion. Keep it exact.
    fn key(&self) -> (u64, u16, u16) {
        (
            self.state.effects.into_bits(),
            self.state.progress,
            self.state.durability,
        )
    }
    fn entry(&self) -> Entry {
        self.action.map(|action| (self.parent, action))
    }
    fn covers(&self, other: &Self) -> bool {
        self.state.cp >= other.state.cp
            && self.state.quality >= other.state.quality
            && best_quality(self.state) >= best_quality(other.state)
            && self.duration <= other.duration
    }
    /// Whether this finished macro is better than `other`, which has the same length.
    fn faster_than(&self, other: &Self) -> bool {
        let score = |v: &Self| (v.duration, Reverse(v.state.quality));
        score(self) < score(other)
    }
}

// In each key group all earlier labels have at least as much CP.
// At equal CP, a shorter duration wins first, then greater quality.
// No later label can strictly dominate an earlier one.
fn prune(labels: &mut Vec<Label>, depth: u16) {
    if labels.is_empty() {
        return;
    }
    // `Pending::prune` also passes layers deeper than `MAX_HORIZON`, which are always empty.
    // Without them `depth` is at most `MAX_HORIZON`, so every index of `best` is in range. This
    // makes formal verification easier.
    debug_assert!(depth <= MAX_HORIZON.into());
    labels.par_sort_unstable_by_key(|x| {
        (
            x.key(),
            Reverse(x.state.cp),
            x.duration,
            Reverse(x.state.quality),
            Reverse(x.state.unreliable_quality),
        )
    });
    // Every action waits two or three seconds. best[t] includes all
    // waits through 2 * depth + t. Zero means no earlier label.
    let mut best = [0u32; MAX_HORIZON as usize + 1];
    let mut used = 0;
    let mut group = 0;
    for i in 0..labels.len() {
        let x = labels[i];
        if used == 0 || labels[used - 1].key() != x.key() {
            group = used;
            best[..=usize::from(depth)].fill(0);
        }
        let t = usize::from(x.duration - 2 * depth);
        let q = 1 + u32::from(x.state.quality);
        // `best` holds only `quality`, which is enough to cover a label without
        // `unreliable_quality`. For the others, look for one label that covers both.
        if best[t] >= q
            && (x.state.unreliable_quality == 0 || labels[group..used].iter().any(|y| y.covers(&x)))
        {
            continue;
        }
        for y in &mut best[t..=usize::from(depth)] {
            if *y >= q {
                break;
            }
            *y = q;
        }
        labels[used] = x;
        used += 1;
    }
    labels.truncate(used);
}

/// Split the labels into parts of at most `PART`. A part can hold several
/// small groups, so that a small layer is still expanded in one step.
fn into_parts(layer: PrunedLayer<Label>) -> Result<Vec<Vec<Label>>, TryReserveError> {
    let mut parts: Vec<Vec<Label>> = Vec::new();
    for labels in layer.into_groups() {
        match parts.last_mut() {
            Some(part) if part.len() + labels.len() <= PART => append(part, &labels)?,
            _ => {
                for chunk in labels.chunks(PART) {
                    let mut part = Vec::new();
                    append(&mut part, chunk)?;
                    parts.try_reserve(1)?;
                    parts.push(part);
                }
            }
        }
    }
    Ok(parts)
}

// Worker threads borrow the prepared bounds, never the Query or its callback.
struct Checks<'a> {
    settings: HorizonSettings,
    bound: LayerBound<'a>,
    quality_bound: Option<&'a PooledQualityBound>,
    durability: Option<&'a durability::Table>,
}

impl Checks<'_> {
    fn expand(&self, labels: &Recorded<'_, Label>) -> Result<Vec<Label>, TryReserveError> {
        // An unfinished child cannot finish if its bound is negative.
        let min_upper = 0;
        bound_table::expand(
            &self.settings,
            labels,
            self.bound,
            min_upper,
            |v, parent, shared, _| self.child(v, parent, shared),
        )
    }

    #[inline]
    fn child(&self, v: &Label, parent: u32, shared: &SharedAction<Frozen<'_>>) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let bound = self.bound.after(shared.steps())?;
        let child = shared.apply(&self.settings, v.state)?;
        let state = child.state();
        let duration = v.duration + shared.duration();
        let used = (duration - 2 * u16::from(bound.steps_taken())) as u8;
        let least_slow = if state.is_final(sim) {
            let reaches_cap = bound.is_end()
                && state.progress >= sim.max_progress
                && state.quality >= sim.max_quality;
            reaches_cap.then_some(used)
        } else if bound.is_end() {
            None
        } else {
            let left = bound.least_slow_left(child);
            left.map(|left| used + left).filter(|_| {
                self.durability
                    .is_none_or(|b| b.allows(state, bound.steps_left()))
                    && self.quality_bound.is_none_or(|b| b.may_reach_cap(state))
            })
        }?;
        Some(Label {
            state,
            duration,
            least_slow,
            parent,
            action: Some(shared.action()),
        })
    }
}

// Scheduling only. If the last two failed lengths took a and b
// expansions, continuing the growth rate predicts b*b/a next.
// The alphabet cap limits an unstable forecast when a was tiny.
// Neither the extrapolation nor its cap is a bound on live labels.
fn forecast_large(attempts: &[Attempt]) -> bool {
    let [.., older, recent] = attempts else {
        return false;
    };
    let n = recent.expanded as u64;
    let predicted = (n * n / older.expanded as u64).min(n * FULL_SEARCH_ACTIONS.len() as u64);
    predicted > LARGE_LENGTH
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

/// Whether the search has cost as much as filling the table of Contour's bound.
fn quality_bound_is_due(
    query: &Query<'_>,
    bound: LayerBound<'_>,
    stats: &Statistics,
) -> Result<bool, SolverException> {
    // Planning takes time too, so do not plan the bound for a small search. Tests always plan it.
    let small = if cfg!(test) { 0 } else { bound.layer_size() };
    if stats.expanded_labels <= small {
        return Ok(false);
    }
    let updates = (stats.expanded_labels as u64).saturating_mul(UPDATES_PER_LABEL);
    // If no table fits then the bound costs nothing, and `search` stops once its work slows.
    let work = query.quality_bound_work()?;
    Ok(work.is_none_or(|work| updates >= work))
}

/// The bounds that remove labels and were not built at the start of the search.
#[derive(Clone, Copy, PartialEq, Eq)]
struct OptionalBounds {
    quality: bool,
    durability: bool,
    slow_steps: bool,
}

/// A length that has no solution.
#[derive(Clone, Copy)]
struct Attempt {
    /// The number of labels that the search expanded. It is not zero, because the search
    /// expands the initial state.
    expanded: usize,
    /// The optional bounds at the start of this length.
    bounds: OptionalBounds,
}

/// The work grows faster with each length until one succeeds. If the growth slows, full
/// quality is probably out of reach. A bound built during these lengths removes labels,
/// so the counts do not compare.
fn stalled(attempts: &[Attempt], bounds: OptionalBounds) -> bool {
    let same = |last| attempts.iter().rev().take(last).all(|x| x.bounds == bounds);
    let shrinks = matches!(attempts, [.., older, recent]
        if recent.expanded <= older.expanded && same(2));
    let slows = matches!(attempts, [.., oldest, older, recent]
        if recent.expanded + oldest.expanded <= 2 * older.expanded
            && same(3));
    shrinks || slows
}

pub(super) enum HorizonResult {
    Solved(Candidate),
    /// Only the query's plan or bound and the counters survive a handoff.
    Handoff,
}

pub(super) struct HorizonSolver<'a> {
    query: &'a Query<'a>,
    settings: HorizonSettings,
    bound: Bound,
    durability: OnceCell<Option<durability::Table>>,
}

impl<'a> HorizonSolver<'a> {
    pub(super) fn solve(
        query: &'a Query<'a>,
        stats: &mut Statistics,
    ) -> Result<HorizonResult, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon");
        let settings = query.settings();
        let horizon_settings = HorizonSettings::new(settings);
        let stop = query.stop();
        let sim = &settings.simulator_settings;
        let axis = Axis::select(sim);
        let timer = ScopedTimer::new("Tropical / Horizon / Envelope");
        let bound = BoundError::optional(Bound::build(horizon_settings, axis, stop, stats))?;
        drop(timer);
        let cap_required = settings.required_quality() == sim.max_quality;
        let bound = match bound {
            Some(Err(CapExcluded { .. })) if cap_required => {
                return Err(SolverException::NoSolution);
            }
            Some(Err(CapExcluded { .. })) | None => None,
            Some(Ok(bound)) => Some(bound),
        };
        // If no length up to the default horizon can finish, the required
        // progress may be out of reach at every length.
        let long = bound
            .as_ref()
            .is_none_or(|bound| *bound.candidate_lengths.start() > DEFAULT_HORIZON);
        if long && axis == Axis::Quality {
            let _timer = ScopedTimer::new("Tropical / Horizon / Progress Certificate");
            let upper =
                BoundError::optional(durability::progress_upper_bound(settings, stop, stats))?;
            if upper.is_some_and(|p| p < sim.max_progress) {
                return Err(SolverException::NoSolution);
            }
        }
        let Some(bound) = bound else {
            return Ok(HorizonResult::Handoff);
        };
        let mut solver = Self {
            query,
            settings: horizon_settings,
            bound,
            durability: OnceCell::new(),
        };
        match solver.search(stats) {
            // Contour can still solve the query once this search has freed its memory.
            Err(SolverException::OutOfMemory | SolverException::SearchQueueCapacityExceeded) => {
                Ok(HorizonResult::Handoff)
            }
            result => result,
        }
    }

    // Schedule only after enough work to justify the extra
    // projection. The two admissible bounds intersect in any order.
    // Charging a layer per price is a performance choice.
    fn durability_bound<'b>(
        settings: HorizonSettings,
        stop: &AtomicFlag,
        bound: LayerBound<'_>,
        durability: &'b OnceCell<Option<durability::Table>>,
        incoming: usize,
        stats: &mut Statistics,
    ) -> Result<Option<&'b durability::Table>, SolverException> {
        if bound.axis() != Axis::Quality
            || stats.expanded_labels + incoming <= 4 * bound.layer_size()
        {
            return Ok(None);
        }
        let table = match durability.get() {
            Some(table) => table,
            None => {
                let _timer = ScopedTimer::new("Tropical / Horizon / Durability Projection");
                let built = durability::Table::build(settings, stop, stats);
                let built = BoundError::optional(built)?;
                durability.get_or_init(|| built)
            }
        };
        Ok(table.as_ref())
    }

    fn optional_bounds(&self) -> OptionalBounds {
        let quality_bound = self.query.cached_quality_bound();
        OptionalBounds {
            quality: quality_bound.is_some_and(PooledQualityBound::has_table),
            durability: self.durability.get().is_some_and(Option::is_some),
            slow_steps: self.bound.prices_slow_steps(),
        }
    }

    fn search(&mut self, stats: &mut Statistics) -> Result<HorizonResult, SolverException> {
        let query = self.query;
        let settings = self.settings;
        let stop = query.stop();
        let sim = &settings.simulator_settings;
        let initial = Label {
            state: SimulationState::new(sim),
            duration: 0,
            least_slow: 0,
            parent: 0,
            action: None,
        };
        // Both budgets are empirical. Only work at shorter, exhausted
        // lengths counts. Rejections require the actual bound.
        const MISSES: u8 = 4;
        let mut attempts: Vec<Attempt> = Vec::new();
        let lengths = self.bound.candidate_lengths.clone();
        let first = *lengths.start();
        // If lower quality is allowed and the cap is out of reach then Contour needs the bound
        // anyway, so building it early saves the rest of this search.
        let mut timing = if settings.allow_non_max_quality_solutions {
            BoundTiming::BeforeLength
        } else {
            BoundTiming::AfterEqualWork
        };
        // Tests start with a limit of zero. Every macro has a slow step, so the limit has to rise.
        let mut price_slow = cfg!(test);
        for horizon in lengths {
            let stalled = stalled(&attempts, self.optional_bounds());
            let built_quality_bound = query.cached_quality_bound().is_some();
            if stalled && built_quality_bound {
                return Ok(HorizonResult::Handoff);
            }
            let large =
                stats.expanded_labels > self.bound.layer_size() || forecast_large(&attempts);
            let untested = !built_quality_bound && settings.allow_non_max_quality_solutions;
            let expensive = horizon - first >= MISSES || large;
            // A table with wide columns seldom shows that the cap is out of reach.
            if untested
                && expensive
                && timing == BoundTiming::BeforeLength
                && query.quality_bound_column_width()? == Some(ColumnWidth::Wide)
            {
                timing = BoundTiming::AfterEqualWork;
            }
            if untested && (stalled || expensive && timing == BoundTiming::BeforeLength) {
                let quality_bound = query.quality_bound(stats)?;
                // A bound without a table removes no labels, so the search would stay stalled.
                let useless = stalled && !quality_bound.has_table();
                if useless || !quality_bound.root_may_reach_cap() {
                    return Ok(HorizonResult::Handoff);
                }
            }
            let before = stats.expanded_labels;
            // Policy only. Tables with a price for slow steps pay off only in a large search.
            price_slow |= large;
            let mut most_slow = horizon;
            if price_slow {
                let limit = self.bound.limit_slow_steps(horizon, stop, stats);
                match BoundError::optional(limit)? {
                    Some(SlowLimit::Excluded) => continue,
                    Some(SlowLimit::AtMost(limit)) => {
                        most_slow = if cfg!(test) { 0 } else { limit }
                    }
                    None => {}
                }
            }
            let bounds = self.optional_bounds();
            let prepared = BoundError::optional(self.bound.prepare(horizon, stop, stats))?;
            let Some(mut layers) = prepared else {
                return Ok(HorizonResult::Handoff);
            };
            let mut pending = Pending::new();
            let mut trace = Trace::new();
            pending.push(initial)?;
            stats.generated_labels += 1;
            let mut best: Option<Label> = None;
            let mut deferred = Deferred::default();
            let mut written_bytes = 0;
            loop {
                // If the limit can rise, the tables are read again, so do not free any part.
                let freeable = if price_slow { 0 } else { written_bytes };
                let Some(bound) = layers.next_layer(freeable) else {
                    let Some(limit) = deferred.next_limit(best) else {
                        break;
                    };
                    most_slow = limit;
                    let prepared = BoundError::optional(self.bound.prepare(horizon, stop, stats))?;
                    let Some(again) = prepared else {
                        return Ok(HorizonResult::Handoff);
                    };
                    layers = again;
                    pending = Pending::new();
                    continue;
                };
                if stop.is_set() {
                    return Err(SolverException::Interrupted);
                }
                let current = into_parts(deferred.advance(most_slow, &mut pending)?)?;
                let count = current.iter().map(Vec::len).sum::<usize>();
                // The sum over all layers can exceed `usize` on the web.
                written_bytes =
                    written_bytes.saturating_add(count.saturating_mul(size_of::<Label>()));
                let durability =
                    Self::durability_bound(settings, stop, bound, &self.durability, count, stats)?;
                // Bound transient storage even when one layer fans out widely.
                for input in current {
                    if stop.is_set() {
                        return Err(SolverException::Interrupted);
                    }
                    let checks = Checks {
                        settings,
                        bound,
                        quality_bound: query.cached_quality_bound(),
                        durability,
                    };
                    // The closure makes formal verification easier than a method path does.
                    #[expect(clippy::redundant_closure_for_method_calls)]
                    let input = trace.record(&input, |label| label.entry())?;
                    let siblings = input
                        .par_chunks(CHUNK)
                        .map(|chunk| checks.expand(&chunk))
                        .collect::<Result<Vec<_>, _>>()?;
                    stats.expanded_labels += input.labels().len();
                    for out in siblings {
                        stats.generated_labels += out.len();
                        for v in out {
                            if best.is_some_and(|best| v.least_slow > best.least_slow) {
                                continue;
                            }
                            if v.state.progress >= sim.max_progress {
                                if best.is_none_or(|best| v.faster_than(&best)) {
                                    best = Some(v);
                                }
                            } else {
                                pending.push(v)?;
                            }
                        }
                    }
                    // A solution proves that the cap can be reached. The bound could still remove
                    // labels, but do not build it only for that.
                    if best.is_none()
                        && checks.quality_bound.is_none()
                        && (pending.exceeds_limit()
                            || timing == BoundTiming::AfterEqualWork
                                && quality_bound_is_due(query, bound, stats)?)
                    {
                        let quality_bound = query.quality_bound(stats)?;
                        if !quality_bound.root_may_reach_cap() {
                            return Ok(HorizonResult::Handoff);
                        }
                        pending.retain(|v| quality_bound.may_reach_cap(v.state));
                    }
                    if pending.exceeds_limit() {
                        // Remove the labels that were added before `best` was found and are slower.
                        if let Some(best) = best {
                            pending.retain(|v| v.least_slow <= best.least_slow);
                        }
                        // A later batch cannot revive a dominated label.
                        pending.prune(())?;
                    }
                }
                query.report(stats.expanded_labels);
            }
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            if let Some(last) = best {
                let candidate = Candidate {
                    actions: trace.actions(last.entry()),
                    score: Score {
                        quality: last.state.quality,
                        steps: u16::from(horizon),
                        duration: last.duration,
                    },
                };
                return Ok(HorizonResult::Solved(candidate));
            }
            attempts.push(Attempt {
                expanded: stats.expanded_labels - before,
                bounds,
            });
        }
        Ok(HorizonResult::Handoff)
    }
}

#[cfg(test)]
pub(super) mod tests;
