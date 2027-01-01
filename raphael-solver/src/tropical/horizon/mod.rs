//! Exact fixed-length search for macros that reach the quality cap.
//!
//! For each length the real simulator determines legality. Relaxed remaining
//! rewards can reject a prefix, but only an exhausted layer can win.
//! If Horizon gives up at a length, Contour solves the whole craft from the start.
mod bound;
mod durability;
mod length;
mod quality_limit;
mod settings;

use super::{
    Candidate, CheckedSettings, CraftSettings, Query, Score, Statistics, TableCost, Updates,
    best_quality,
    bound_table::{self, BoundTable, FrozenBound},
    contour::{ColumnWidth, PooledQualityBound},
    label_list::LabelList,
    layer::{Pending, PendingLabel, PrunedLayer, SameDepth, group_by_effects},
    reversed,
    shared_action::SharedAction,
    sort_key,
    state_block::{StateBlock, States},
    trace::{Entry, Recorded, Trace},
    view::{Edge, State},
};
use crate::{
    AtomicFlag, SolverException,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, duration, use_action_combo},
    utils::ScopedTimer,
};
use bound::{Axis, Bound, BoundError, Child, ChildBound, Frozen, LayerBound, Verdict};
use dp_tables::{
    BuildError, Graph, Recurrence, Transition,
    memory::{Buffer, MemoryBudget, OutOfMemory, map_bytes},
    one_if as done_if,
};
use durability::{DurabilityGraph, ProgressInSteps};
use length::FixedLength;
use raphael_sim::{Action, Effects, SimulationState};
use rustc_hash::{FxBuildHasher, FxHashMap};
use settings::{CapExcluded, HorizonSettings, WasteNotRule};
use std::cell::OnceCell;
use std::cmp::Reverse;
use std::hash::BuildHasher;
use std::num::NonZeroU8;
use std::ops::AddAssign;
use tropical_algebra::Monomial;

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
/// A bound with more nodes is not built.
const NODE_LIMIT: usize = 24_000;
const CHUNK: usize = 96;
/// The number of cell updates (see `Estimate::updates`) that filling Contour's table does in the
/// time in which Horizon expands one label. This is the median of 476 crafts in a native build on
/// a GitHub runner. `Bound::choose_prices` assumes that updates of Horizon's tables take as long.
const UPDATES_PER_LABEL: u64 = 3_900;

const PART: usize = CHUNK * 512;

pub(super) enum HorizonResult {
    Solved(Candidate),
    /// Only the query's plan or bound and the counters survive a handoff.
    Handoff,
}

enum AtLength {
    Fastest(Candidate),
    Exhausted(LabelCounts),
    Handoff,
}

pub(super) type RewardRule =
    fn(&Graph<State, Edge>, u16) -> Result<Recurrence<State, Edge>, BuildError>;

struct HorizonSolver<'a> {
    query: &'a Query<'a>,
    settings: HorizonSettings,
    bound: Bound,
    timing: BoundTiming,
    /// The graph for `durability`, if it was explored before the table is needed.
    durability_graph: Option<DurabilityGraph>,
    durability: OnceCell<Option<ProgressInSteps>>,
}

/// Bound quality for the remaining progress, or progress for the remaining quality.
/// Charge each action for the CP and durability it spends.
pub(super) fn reward_in_exact_steps(
    graph: &Graph<State, Edge>,
    target: u16,
) -> Result<Recurrence<State, Edge>, BuildError> {
    dp_tables::all(graph)
        .budget(MAX_HORIZON.into())
        .demand(target)
        .max_plus(|actions, steps, target_left, reward| {
            actions.best(|Transition { to, edge, gain }| {
                let steps = steps - edge.steps;
                let target_left = target_left.saturating_sub(edge.toward_target);
                let can_stop = steps.is_zero() & target_left.is_zero() & edge.can_end;
                gain * (reward(to, steps, target_left) + done_if(can_stop))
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
        while let Some(prefixes) = search.next_prefixes()? {
            if search.expand(prefixes, stats)? == Verdict::Excluded {
                return Ok(AtLength::Handoff);
            }
        }
        search.finish()
    }
}

pub(super) fn shortest_at_full_quality(
    query: &Query<'_>,
    stats: &mut Statistics,
) -> Result<HorizonResult, SolverException> {
    let _timer = ScopedTimer::new("Tropical / Horizon");
    // If the craft must reach full quality, Horizon still runs, because it can prove that there is no
    // solution.
    let settings = query.settings();
    if settings.allow_non_max_quality_solutions
        && quality_limit::check_cap(&settings) == Verdict::Excluded
    {
        return Ok(HorizonResult::Handoff);
    }
    let Some(mut solver) = HorizonSolver::with_exact_step_bounds(query, stats)? else {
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

#[derive(Clone, Copy)]
struct Label {
    state: SimulationState,
    /// The number of steps so far that take 3 seconds. The others take 2.
    slow_steps: u8,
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

    fn group_effects(&self) -> Effects {
        split_timers(self.state.effects).0
    }

    type Rule = WasteNotRule;

    /// `remove_shorter_timers` needs the most. It has four lists: three of `u32` and one of `bool`.
    /// Its hash table has fewer than 16/7 places for each label, of 9 bytes each. `Pending` has memory
    /// for at least 16 labels, so the rounding of `map_bytes` does not matter.
    const INDEX_BYTES: usize = 3 * size_of::<u32>() + 1 + (16 * 9_usize).div_ceil(7);

    fn prune(
        labels: SameDepth<'_, Self>,
        rule: WasteNotRule,
        memory: &MemoryBudget,
    ) -> Result<Buffer<u32>, OutOfMemory> {
        prune(labels.labels(), rule, memory)
    }
}

/// The turns that are left of the effects that need not be equal in `Label::covers`.
struct Timers {
    manipulation: u8,
    waste_not: u8,
    great_strides: u8,
    innovation: u8,
    stellar_steady_hand: u8,
}

/// Return the effects without the timers, and the timers.
fn split_timers(effects: Effects) -> (Effects, Timers) {
    let timers = Timers {
        manipulation: effects.manipulation(),
        waste_not: effects.waste_not(),
        great_strides: effects.great_strides(),
        innovation: effects.innovation(),
        stellar_steady_hand: effects.stellar_steady_hand(),
    };
    let others = effects
        .with_manipulation(0)
        .with_waste_not(0)
        .with_great_strides(0)
        .with_innovation(0)
        .with_stellar_steady_hand(0);
    (others, timers)
}

impl Label {
    // A larger progress value can force premature completion. Keep it exact.
    #[cfg(test)]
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
    /// A label is not needed if the term of another label with the same key covers its term.
    fn term(&self) -> Monomial<3> {
        let best = best_quality(self.state);
        term(self.state.quality, best, self.state.cp, self.slow_steps)
    }
    /// Whether every finish of `other` also works from this label and is not slower. More
    /// durability and more turns of these effects never make a later action worse, but Waste Not
    /// and Innovation can prevent one (see `WasteNotRule` and below). Veneration and Muscle Memory
    /// must be equal, because more progress can finish the craft too early.
    fn covers(&self, other: &Self, rule: WasteNotRule) -> bool {
        let (effects, timers) = split_timers(self.state.effects);
        let (other_effects, other_timers) = split_timers(other.state.effects);
        // This names every timer, so that none is left out below.
        let Timers {
            manipulation,
            waste_not,
            great_strides,
            innovation,
            stellar_steady_hand,
        } = timers;
        effects == other_effects
            && self.state.progress == other.state.progress
            && self.state.durability >= other.state.durability
            && self.term().covers(other.term())
            && manipulation >= other_timers.manipulation
            && great_strides >= other_timers.great_strides
            && stellar_steady_hand >= other_timers.stellar_steady_hand
            && waste_not >= other_timers.waste_not
            && (rule == WasteNotRule::MoreIsBetter || waste_not == other_timers.waste_not)
            && innovation >= other_timers.innovation
            // Quick Innovation can be used only without Innovation.
            && (!effects.quick_innovation_available() || innovation == other_timers.innovation)
    }
    /// Whether this unfinished macro can still be better than the finished macro `best`, which has
    /// the same length. It still needs a final synthesis, which is a slow step.
    fn may_improve(&self, best: &Self) -> bool {
        self.slow_steps < best.slow_steps
    }
    /// Whether this finished macro is better than `other`, which has the same length.
    fn faster_than(&self, other: &Self) -> bool {
        let score = |v: &Self| (v.slow_steps, Reverse(v.state.quality));
        score(self) < score(other)
    }
}

fn term(quality: u16, best_quality: u32, cp: u16, slow_steps: u8) -> Monomial<3> {
    let powers = [cp.into(), best_quality as i32, -i32::from(slow_steps)];
    Monomial::new(quality.into(), powers)
}

// In each key group all earlier labels have at least as much CP.
// At equal CP, fewer slow steps win first, then greater quality.
// No later label can strictly dominate an earlier one.
fn prune(
    labels: &LabelList<Label>,
    rule: WasteNotRule,
    memory: &MemoryBudget,
) -> Result<Buffer<u32>, OutOfMemory> {
    let (mut entries, effects) = group_by_effects(labels, |effects| effects, Packed::new, memory)?;
    // The loops are faster with a slice, because the address of a slice stays in a register.
    let order = &mut *entries;
    let slowest = order.iter().map(|x| x.slow_steps()).max();
    let slowest = usize::from(slowest.unwrap_or(0));
    // best[t] is one more than the greatest quality of the earlier labels of this group with at
    // most t slow steps, or zero if there are none.
    let mut best = [0u32; u8::MAX as usize + 1];
    let mut used = 0;
    let mut fingerprints = memory.buffer(order.len())?;
    for (effects, range) in effects {
        order[range.clone()].sort_unstable();
        let first = used;
        let mut group = used;
        for i in range {
            let x = order[i];
            if used == group
                || order[used - 1].progress_and_durability() != x.progress_and_durability()
            {
                group = used;
                best[..=slowest].fill(0);
            }
            let t = usize::from(x.slow_steps());
            let q = 1 + u32::from(x.quality());
            // `best` holds only `quality`, which is enough to cover a label without
            // `unreliable_quality`. For the others, look for one label that covers both.
            if best[t] >= q
                && (x.unreliable_quality() == 0
                    || (order[group..used].iter().rev()).any(|y| y.term().covers(x.term())))
            {
                continue;
            }
            for y in &mut best[t..=slowest] {
                if *y >= q {
                    break;
                }
                *y = q;
            }
            order[used] = x;
            used += 1;
        }
        fingerprints.extend(order[first..used].iter().map(|x| x.fingerprint(effects)));
    }
    let mut kept = memory.collect(order[..used].iter().map(|x| x.index()))?;
    // Free this memory before the next step allocates.
    drop(entries);
    // Without memory for this step, all labels stay.
    let _ = remove_shorter_timers(labels, &mut kept, &fingerprints, rule, memory);
    Ok(kept)
}

/// The fields of a label that `prune` compares, in the order of the sort, and the index of the
/// label. `prune` reads these numbers instead of the labels, which are twice as large.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Packed(u128);

impl Packed {
    fn new(label: &Label, index: u32) -> Self {
        let state = &label.state;
        let key = sort_key([
            state.progress,
            state.durability,
            reversed(state.cp),
            label.slow_steps.into(),
        ]);
        let quality = [state.quality, state.unreliable_quality].map(reversed);
        let quality = sort_key([0, 0, quality[0], quality[1]]);
        Self(u128::from(key) << 64 | u128::from(quality) << 32 | u128::from(index))
    }

    /// See `Label::term`.
    fn term(self) -> Monomial<3> {
        let best = u32::from(self.quality()) + u32::from(self.unreliable_quality());
        term(self.quality(), best, self.cp(), self.slow_steps())
    }

    fn progress_and_durability(self) -> u32 {
        (self.0 >> 96) as u32
    }

    fn cp(self) -> u16 {
        reversed((self.0 >> 80) as u16)
    }

    fn slow_steps(self) -> u8 {
        (self.0 >> 64) as u8
    }

    fn quality(self) -> u16 {
        reversed((self.0 >> 48) as u16)
    }

    fn unreliable_quality(self) -> u16 {
        reversed((self.0 >> 32) as u16)
    }

    fn index(self) -> u32 {
        self.0 as u32
    }

    /// Labels that differ only in their durability and timers have the same fingerprint. `effects`
    /// are those of the label.
    fn fingerprint(self, effects: Effects) -> u32 {
        const DURABILITY: u128 = 0xffff << 96;
        let effects = split_timers(effects).0.into_bits();
        let numbers = (self.0 & !DURABILITY) >> 32;
        FxBuildHasher.hash_one((effects, (numbers >> 32) as u64, numbers as u32)) as u32
    }
}

/// Remove the index of each label that differs from another one of `kept` only in durability and
/// timers and is covered by it. The same actions in another order often lead to such labels.
///
/// Labels with different CP or quality are not compared, because that takes many more comparisons
/// and removes few more labels. If there is no memory, `kept` does not change.
///
/// The labels of `kept` must be different, and sorted by effects and then by durability. Labels with more
/// turns have greater effects, so only a later label can cover an earlier one.
fn remove_shorter_timers(
    labels: &LabelList<Label>,
    kept: &mut Buffer<u32>,
    fingerprints: &[u32],
    rule: WasteNotRule,
    memory: &MemoryBudget,
) -> Result<(), OutOfMemory> {
    const NONE: u32 = u32::MAX;
    let len = kept.len();
    debug_assert_eq!(len, fingerprints.len());
    // The last label with each fingerprint, and for each label the one before it. Covered labels
    // are left out.
    let _counted = memory.reserve(map_bytes::<u32, u32>(len))?;
    let mut last = FxHashMap::default();
    last.try_reserve(len)?;
    let mut previous = memory.buffer(len)?;
    let mut covered = memory.buffer(len)?;
    previous.resize(len, NONE);
    covered.resize(len, false);
    let (previous, covered, indices) = (&mut *previous, &mut *covered, &**kept);
    let label = |i: u32| labels.get(indices[i as usize] as usize);
    for (&fingerprint, i) in fingerprints.iter().zip(0..) {
        let last = last.entry(fingerprint).or_insert(NONE);
        let (mut newer, mut other) = (i, std::mem::replace(last, i));
        previous[i as usize] = other;
        while other != NONE {
            let (x, y) = (label(i), label(other));
            let older = previous[other as usize];
            debug_assert!(y.term() != x.term() || !y.covers(x, rule));
            if x.covers(y, rule) {
                covered[other as usize] = true;
                previous[newer as usize] = older;
            } else {
                newer = other;
            }
            other = older;
        }
    }
    let mut used = 0;
    for i in 0..len {
        if !covered[i] {
            kept[used] = kept[i];
            used += 1;
        }
    }
    kept.truncate(used);
    Ok(())
}

/// The parts of all groups, of at most `PART` labels each. A part can hold several small groups, so
/// that a small layer is still expanded in one step.
fn into_parts(
    layer: PrunedLayer<Label>,
    memory: &MemoryBudget,
) -> Result<Vec<Buffer<Label>>, OutOfMemory> {
    let mut parts = Vec::new();
    let mut small: Vec<Buffer<Label>> = Vec::new();
    let mut count = 0;
    for labels in layer.into_groups().into_iter().flatten() {
        if count + labels.len() > PART {
            parts.push(join(std::mem::take(&mut small), memory)?);
            count = 0;
        }
        count += labels.len();
        small.push(labels);
    }
    if !small.is_empty() {
        parts.push(join(small, memory)?);
    }
    Ok(parts)
}

fn join(
    mut lists: Vec<Buffer<Label>>,
    memory: &MemoryBudget,
) -> Result<Buffer<Label>, OutOfMemory> {
    if lists.len() == 1 {
        return Ok(lists.remove(0));
    }
    let mut joined = memory.buffer(lists.iter().map(|list| list.len()).sum())?;
    for list in lists {
        joined.extend(list.iter().copied());
    }
    Ok(joined)
}

// Worker threads borrow the prepared bounds, never the Query or its callback.
struct Checks<'a> {
    settings: HorizonSettings,
    bound: LayerBound<'a>,
    quality_bound: Option<&'a PooledQualityBound>,
    durability: Option<&'a ProgressInSteps>,
}

impl Checks<'_> {
    fn durability_allows(&self, bound: ChildBound<'_>, state: SimulationState) -> bool {
        self.durability
            .is_none_or(|b| b.allows(state, bound.steps_left().get()))
    }

    /// Contour's bound is not checked, because its result is the same for every number of steps.
    fn count(&self, labels: &[Label]) -> LabelCounts {
        const STEPS_FEWER: [NonZeroU8; 2] = [NonZeroU8::MIN, NonZeroU8::new(2).unwrap()];
        let mut allowed = [0; STEPS_FEWER.len()];
        for run in labels.chunk_by(|a, b| a.state.effects == b.state.effects) {
            let effects = run[0].state.effects;
            let bounds = STEPS_FEWER.map(|steps_fewer| match self.bound.after(steps_fewer) {
                Some(Child::Unfinished(bound)) => {
                    Some((bound, self.bound.freeze(effects, steps_fewer)))
                }
                _ => None,
            });
            for labels in run.chunks(StateBlock::LEN) {
                let states = States::new(labels.iter().map(|v| v.state));
                for (allowed, bounds) in allowed.iter_mut().zip(&bounds) {
                    if let Some((bound, frozen)) = bounds {
                        *allowed += self.count_block(labels, states, *bound, frozen.as_ref());
                    }
                }
            }
        }
        let [one_fewer, two_fewer] = allowed;
        LabelCounts {
            expanded: labels.len(),
            one_fewer,
            two_fewer,
        }
    }

    /// The number of `labels` that `bound` allows. `states` are their states, which all have the
    /// effects of `frozen`.
    fn count_block(
        &self,
        labels: &[Label],
        states: States,
        bound: ChildBound<'_>,
        frozen: Option<&Frozen<'_>>,
    ) -> usize {
        let Some(frozen) = frozen else {
            let allowed =
                |v: &&Label| bound.allows(v.state) && self.durability_allows(bound, v.state);
            return labels.iter().filter(allowed).count();
        };
        (labels.iter().zip(frozen.upper(states).to_array()))
            .filter(|&(v, upper)| upper >= 0 && self.durability_allows(bound, v.state))
            .count()
    }

    fn expand(&self, labels: &Recorded<'_, Label>) -> Result<Vec<Label>, OutOfMemory> {
        // An unfinished child cannot finish if its bound is negative.
        let min_upper = 0;
        bound_table::expand(
            &self.settings,
            labels,
            self.bound,
            min_upper,
            |v, parent, shared, upper| self.child(v, parent, shared, upper),
        )
    }

    #[inline]
    fn child(
        &self,
        v: &Label,
        parent: u32,
        shared: &SharedAction<Frozen<'_>>,
        upper: Option<i32>,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let child = self.bound.after(shared.steps())?;
        let state = shared.apply(&self.settings, v.state)?;
        let allowed = match child {
            Child::Last => state.progress >= sim.max_progress && state.quality >= sim.max_quality,
            Child::Unfinished(_) if state.is_final(sim) => false,
            Child::Unfinished(bound) => {
                debug_assert!(upper.is_none() || bound.allows(state));
                (upper.is_some() || bound.allows(state))
                    && self.durability_allows(bound, state)
                    && self.quality_bound.is_none_or(|b| b.may_reach_cap(state))
            }
        };
        if !allowed {
            return None;
        }
        Some(Label {
            state,
            slow_steps: v.slow_steps + shared.slow_steps(),
            parent,
            action: Some(shared.action()),
        })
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

impl Updates {
    /// The work that takes as long as expanding `labels` labels.
    fn for_labels(labels: u64) -> Self {
        Self(labels.saturating_mul(UPDATES_PER_LABEL))
    }
}

fn search_work(stats: &Statistics) -> Updates {
    Updates::for_labels(stats.expanded_labels as u64)
}

/// Whether `work` costs as much as filling the table of Contour's bound. `layer_size` is the one of
/// Horizon's bound.
fn quality_bound_is_due(
    query: &Query<'_>,
    layer_size: usize,
    work: Updates,
) -> Result<bool, SolverException> {
    // Planning takes time too, so do not plan the bound for a small search. Tests always plan it.
    let small = if cfg!(test) { 0 } else { layer_size };
    if work <= Updates::for_labels(small as u64) {
        return Ok(false);
    }
    // If no table fits then the bound costs nothing, and `search` stops once its work slows.
    Ok(match query.quality_bound_cost()? {
        TableCost::NoTable => true,
        TableCost::Fill(table_work) => work >= table_work,
    })
}

/// The labels of a length that has no solution. The durability table can be built in the middle of
/// a length. The labels expanded before that count, even if this table excludes them.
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

    // Scheduling only. If the last failed length took b expansions, and its
    // bounds allow a of them with one step fewer, continuing the growth rate
    // predicts b*b/a next.
    // The alphabet cap limits an unstable forecast when a was tiny.
    // Neither the extrapolation nor its cap is a bound on live labels.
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
                .choose_prices(steps, search_work(stats), self.query.stop(), stats)?;
        Ok(verdict == Verdict::Excluded)
    }

    fn should_switch_to_contour(
        &mut self,
        steps: NonZeroU8,
        previous: Option<LabelCounts>,
        stats: &mut Statistics,
    ) -> Result<bool, SolverException> {
        let stalled = previous.is_some_and(LabelCounts::stalled);
        if self.query.cached_quality_bound().is_some() {
            return Ok(stalled);
        }
        if !self.settings.allow_non_max_quality_solutions {
            return Ok(false);
        }

        const MISSES: u8 = 4;
        let first = *self.bound.candidate_lengths.start();
        let expensive = self.timing == BoundTiming::BeforeLength
            && (steps.get() - first >= MISSES
                || stats.expanded_labels > self.bound.layer_size()
                || match previous {
                    Some(previous) => {
                        let work = Updates::for_labels(previous.forecast());
                        quality_bound_is_due(self.query, self.bound.layer_size(), work)?
                    }
                    None => false,
                });
        // Wide columns seldom rule out full quality. Wait until the search justifies the cost.
        if expensive && self.query.quality_bound_column_width()? == Some(ColumnWidth::Wide) {
            self.timing = BoundTiming::AfterEqualWork;
        }
        let due = expensive && self.timing == BoundTiming::BeforeLength;
        if !stalled && !self.bound.stopped_early && !due {
            return Ok(false);
        }
        let bytes = self.query.quality_bound_bytes()?;
        let bound = &mut self.bound;
        let free = || bound.free_least_useful().ok_or(OutOfMemory);
        self.query.memory().make_room(bytes, free)?;
        let quality = self.query.quality_with_cp_and_durability(stats)?;
        Ok(!quality.root_may_reach_cap() || stalled && !quality.has_table())
    }

    fn with_exact_step_bounds(
        query: &'a Query<'a>,
        stats: &mut Statistics,
    ) -> Result<Option<Self>, SolverException> {
        let craft = query.settings();
        let settings = HorizonSettings::new(craft);
        let axis = Axis::select(&craft.simulator_settings);
        let bound = Self::price_bound(query, settings, axis, stats)?;
        let first = bound.as_ref().map(|b| *b.candidate_lengths.start());
        let mut durability_graph = None;
        if axis == Axis::Quality && first.is_none_or(|steps| steps > DEFAULT_HORIZON) {
            // Even when Horizon has no candidate length, a progress proof can settle the craft.
            durability_graph = Self::check_progress(query, stats)?;
        }
        Ok(bound.map(|bound| Self {
            query,
            settings,
            bound,
            timing: if settings.allow_non_max_quality_solutions {
                BoundTiming::BeforeLength
            } else {
                BoundTiming::AfterEqualWork
            },
            durability_graph,
            durability: OnceCell::new(),
        }))
    }

    fn price_bound(
        query: &Query<'_>,
        settings: HorizonSettings,
        axis: Axis,
        stats: &mut Statistics,
    ) -> Result<Option<Bound>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon / Bound");
        let craft = query.settings();
        // The search retries a failed estimate when it needs Contour's bound.
        let contour_is_cheaper = |work| {
            craft.allow_non_max_quality_solutions
                && match query.quality_bound_cost() {
                    Ok(TableCost::Fill(cost)) => cost <= work,
                    Ok(TableCost::NoTable) => false,
                    Err(_) => true,
                }
        };
        match Bound::build(
            settings,
            axis,
            query.reward_rule(),
            contour_is_cheaper,
            query.memory(),
            query.stop(),
            stats,
        ) {
            Ok(bound) => Ok(Some(bound)),
            Err(BoundError::Interrupted) => Err(SolverException::Interrupted),
            Err(BoundError::CapExcluded(_)) if craft.required_quality() == craft.max_quality() => {
                Err(SolverException::NoSolution)
            }
            Err(BoundError::CapExcluded(_) | BoundError::Unavailable) => Ok(None),
        }
    }

    fn check_progress(
        query: &Query<'_>,
        stats: &mut Statistics,
    ) -> Result<Option<DurabilityGraph>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon / Progress Certificate");
        let stop = query.stop();
        let graph = bound::optional(DurabilityGraph::explore(
            query.settings(),
            query.memory(),
            stop,
        ))?;
        if let Some(graph) = &graph
            && bound::optional(graph.check_progress(stop, stats))? == Some(Verdict::Excluded)
        {
            return Err(SolverException::NoSolution);
        }
        Ok(graph)
    }

    // Schedule only after enough work to justify the extra
    // projection. The two admissible bounds intersect in any order.
    // Charging a layer per price is a performance choice.
    fn durability_bound<'b>(
        query: &Query<'_>,
        bound: LayerBound<'_>,
        graph: &mut Option<DurabilityGraph>,
        durability: &'b OnceCell<Option<ProgressInSteps>>,
        incoming: usize,
        stats: &mut Statistics,
    ) -> Result<Option<&'b ProgressInSteps>, SolverException> {
        if bound.axis() != Axis::Quality
            || stats.expanded_labels + incoming <= 4 * bound.layer_size()
        {
            return Ok(None);
        }
        let table = match durability.get() {
            Some(table) => table,
            None => {
                let _timer = ScopedTimer::new("Tropical / Horizon / Durability Projection");
                let stop = query.stop();
                let graph = match graph.take() {
                    Some(graph) => Ok(graph),
                    None => DurabilityGraph::explore(query.settings(), query.memory(), stop),
                };
                let built = graph.and_then(|graph| ProgressInSteps::build(&graph, stop, stats));
                let built = bound::optional(built)?;
                durability.get_or_init(|| built)
            }
        };
        Ok(table.as_ref())
    }
}

#[cfg(test)]
pub(super) mod tests;
