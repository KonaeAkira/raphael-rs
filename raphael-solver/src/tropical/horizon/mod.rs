//! Exact fixed-length search for macros that reach the quality cap.
//!
//! For each length the real simulator determines legality. Relaxed remaining
//! rewards can reject a prefix, but only an exhausted layer can win.
//! Withdrawing from a length delegates the entire query to the all-lengths proof.
mod bound;
mod durability;

use super::{
    Candidate, CheckedSettings, Query, Score, Statistics, best_quality,
    contour::PooledQualityBound,
    graph::NodeId,
    layer::{HasEffects, Layer},
    shared_action::SharedAction,
    trace::{Entry, ROOT, Trace},
};
use crate::{
    SolverException,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo},
    utils::ScopedTimer,
};
use bound::{Axis, Block, Bound, LANES};
use raphael_sim::{Action, Effects, SimulationState};
use rayon::prelude::*;
use std::cell::OnceCell;
use std::cmp::Reverse;

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
const LARGE_PENDING_LABELS: usize = if cfg!(test) { 8 } else { 4_000_000 };
const CHUNK: usize = 96;

// `Checks::expand` keeps one bit for each action.
const _: () = assert!(FULL_SEARCH_ACTIONS.len() < 64);

const PART: usize = CHUNK * 512;

#[derive(Clone, Copy)]
struct Label {
    state: SimulationState,
    duration: u16,
    parent: u32,
    action: ActionCombo,
}

impl HasEffects for Label {
    fn effects(&self) -> Effects {
        self.state.effects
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
        (self.parent, self.action)
    }
    fn covers(&self, other: &Self) -> bool {
        self.state.cp >= other.state.cp
            && self.state.quality >= other.state.quality
            && best_quality(self.state) >= best_quality(other.state)
            && self.duration <= other.duration
    }
}

// In each key group all earlier labels have at least as much CP.
// At equal CP, a shorter duration wins first, then greater quality.
// No later label can strictly dominate an earlier one.
fn prune(labels: &mut Vec<Label>, depth: u8) {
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
        let t = usize::from(x.duration - 2 * u16::from(depth));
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

/// Prune the labels and split them into parts of at most `PART`. A part can hold several
/// small groups, so that a small layer is still expanded in one step.
fn into_parts(mut layer: Layer<Label>, depth: u8) -> Vec<Vec<Label>> {
    layer.prune(|labels| prune(labels, depth));
    let mut parts: Vec<Vec<Label>> = Vec::new();
    for labels in layer.into_groups() {
        match parts.last_mut() {
            Some(part) if part.len() + labels.len() <= PART => part.extend(labels),
            _ => parts.extend(labels.chunks(PART).map(<[Label]>::to_vec)),
        }
    }
    parts
}

fn compact_pending(layers: &mut [Layer<Label>; 4], depth: u8, horizon: u8) -> usize {
    // A later batch cannot revive a dominated label. Each occupied slot
    // contains a single future depth, even across wraparound.
    for next in depth + 1..=(depth + 3).min(horizon - 1) {
        layers[usize::from(next) % 4].prune(|labels| prune(labels, next));
    }
    layers.iter().map(Layer::count).sum()
}

// Worker threads borrow the prepared bounds, never the Query or its callback.
struct Checks<'a> {
    settings: &'a CheckedSettings,
    bound: &'a Bound,
    quality_bound: Option<&'a PooledQualityBound>,
    durability: Option<&'a durability::Table>,
}

impl Checks<'_> {
    fn expand(&self, labels: &[Label], start: u32, remaining: u8) -> Vec<Label> {
        let mut out = Vec::new();
        let mut actions = Vec::new();
        let mut blocks = Vec::new();
        let mut parent = start;
        for run in labels.chunk_by(|a, b| a.state.effects == b.state.effects) {
            let effects = run[0].state.effects;
            actions.clear();
            actions.extend(SharedAction::all(self.settings, effects, run.len(), |e| {
                self.bound.locate(e)
            }));
            let all = (1u64 << actions.len()) - 1;
            blocks.clear();
            blocks.extend(run.chunks(LANES).map(|labels| Block::new(labels, all)));
            for (action, shared) in actions.iter().enumerate() {
                self.bound.reject(&mut blocks, shared, remaining, action);
            }
            let kept = blocks.iter().flat_map(|block| block.kept);
            for (v, mut kept) in run.iter().zip(kept) {
                while kept != 0 {
                    let shared = &actions[kept.trailing_zeros() as usize];
                    kept &= kept - 1;
                    if let Some(child) = self.child(v, parent, shared, remaining) {
                        out.push(child);
                    }
                }
                parent += 1;
            }
        }
        out
    }

    #[inline]
    fn child(
        &self,
        v: &Label,
        parent: u32,
        shared: &SharedAction<NodeId>,
        remaining: u8,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let after = remaining.checked_sub(shared.steps)?;
        let state = shared.apply(self.settings, v.state)?;
        let keep = if state.is_final(sim) {
            after == 0 && state.progress >= sim.max_progress && state.quality >= sim.max_quality
        } else {
            after != 0
                && self.bound.may_finish_at_cap(shared.place, state, after)
                && self.durability.is_none_or(|b| b.allows(state, after))
                && self.quality_bound.is_none_or(|b| b.may_reach_cap(state))
        };
        keep.then(|| Label {
            state,
            duration: v.duration + shared.duration,
            parent,
            action: shared.action,
        })
    }
}

// Scheduling only. If the last two failed lengths took a and b
// expansions, continuing the growth rate predicts b*b/a next.
// The alphabet cap limits an unstable forecast when a was tiny.
// Neither the extrapolation nor its cap is a bound on live labels.
fn forecast_large(older: usize, recent: usize) -> bool {
    if older == 0 {
        return false;
    }
    let n = recent as u64;
    let predicted = (n * n / older as u64).min(n * FULL_SEARCH_ACTIONS.len() as u64);
    predicted > LARGE_PENDING_LABELS as u64
}

pub(super) enum Outcome {
    Solved(Candidate),
    /// Only the query's cached bound and the counters survive a handoff.
    Handoff,
}

pub(super) struct HorizonSolver<'a> {
    query: &'a Query<'a>,
    bound: Bound,
    durability: OnceCell<Option<durability::Table>>,
}

impl<'a> HorizonSolver<'a> {
    pub(super) fn solve(
        query: &'a Query<'a>,
        stats: &mut Statistics,
    ) -> Result<Outcome, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Horizon");
        let settings = query.settings();
        let stop = query.stop();
        let sim = &settings.simulator_settings;
        let axis = Axis::select(sim);
        let timer = ScopedTimer::new("Tropical / Horizon / Envelope");
        let bound = Bound::build(query, axis, stats);
        drop(timer);
        if stop.is_set() {
            return Err(SolverException::Interrupted);
        }
        // If no length up to the default horizon can finish, the required
        // progress may be out of reach at every length.
        let long = bound
            .as_ref()
            .is_none_or(|bound| *bound.candidate_lengths.start() > DEFAULT_HORIZON);
        if long && axis == Axis::Quality {
            let _timer = ScopedTimer::new("Tropical / Horizon / Progress Certificate");
            let upper = durability::progress_upper_bound(settings, stop, stats);
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            if upper.is_some_and(|p| p < sim.max_progress) {
                return Err(SolverException::NoSolution);
            }
        }
        let Some(bound) = bound else {
            return Ok(Outcome::Handoff);
        };
        Self {
            query,
            bound,
            durability: OnceCell::new(),
        }
        .search(stats)
    }

    // Schedule only after enough work to justify the extra
    // projection. The two admissible bounds intersect in any order.
    // Charging a layer per price is a performance choice.
    fn durability_bound(
        &self,
        incoming: usize,
        stats: &mut Statistics,
    ) -> Option<&durability::Table> {
        if self.bound.axis() != Axis::Quality
            || stats.expanded_labels + incoming <= 4 * self.bound.layer_size()
        {
            return None;
        }
        self.durability
            .get_or_init(|| {
                let _timer = ScopedTimer::new("Tropical / Horizon / Durability Projection");
                durability::Table::build(self.query.settings(), self.query.stop(), stats)
            })
            .as_ref()
    }

    // The number of bounds in use that were not built at the start.
    fn optional_bounds(&self) -> usize {
        usize::from(self.query.cached_quality_bound().is_some())
            + usize::from(self.durability.get().is_some_and(Option::is_some))
    }

    fn search(&mut self, stats: &mut Statistics) -> Result<Outcome, SolverException> {
        let query = self.query;
        let settings = query.settings();
        let stop = query.stop();
        let sim = &settings.simulator_settings;
        let initial = Label {
            state: SimulationState::new(sim),
            duration: 0,
            parent: ROOT,
            action: ActionCombo::None,
        };
        // Both budgets are empirical. Only work at shorter, exhausted
        // lengths counts. Rejections require the actual bound.
        const MISSES: u8 = 4;
        let (mut oldest, mut older, mut recent) = (0, 0, 0);
        let (mut oldest_bounds, mut older_bounds, mut recent_bounds) = (0, 0, 0);
        let lengths = self.bound.candidate_lengths.clone();
        let first = *lengths.start();
        for horizon in lengths {
            // The work grows faster with each length until one succeeds. If the growth slows, full
            // quality is probably out of reach. A bound built during these lengths removes labels,
            // so the counts do not compare.
            let bounds = self.optional_bounds();
            let stalled = older > 0 && recent <= older && older_bounds == bounds
                || oldest > 0 && recent + oldest <= 2 * older && oldest_bounds == bounds;
            let untested =
                query.cached_quality_bound().is_none() && settings.allow_non_max_quality_solutions;
            if stalled && !untested {
                return Ok(Outcome::Handoff);
            }
            let probe = untested
                && (stalled
                    || horizon - first >= MISSES
                    || stats.expanded_labels > self.bound.layer_size()
                    || forecast_large(older, recent));
            if probe && !query.quality_bound(stats)?.root_may_reach_cap() {
                return Ok(Outcome::Handoff);
            }
            let before = stats.expanded_labels;
            (oldest_bounds, older_bounds, recent_bounds) =
                (older_bounds, recent_bounds, self.optional_bounds());
            if self.bound.prepare(horizon, stop, stats).is_none() {
                return if stop.is_set() {
                    Err(SolverException::Interrupted)
                } else {
                    Ok(Outcome::Handoff)
                };
            }
            // Combos take one to three lines. A fourth slot lets us take
            // the input layer before generating its three possible outputs.
            let mut layers: [Layer<Label>; 4] = Default::default();
            let mut trace = Trace::new();
            let mut compact_above = LARGE_PENDING_LABELS;
            layers[0].push(initial);
            stats.generated_labels += 1;
            let mut best: Option<Label> = None;
            for depth in 0..horizon {
                if stop.is_set() {
                    return Err(SolverException::Interrupted);
                }
                let layer = std::mem::take(&mut layers[usize::from(depth) % 4]);
                let current = into_parts(layer, depth);
                let count = current.iter().map(Vec::len).sum::<usize>();
                let durability = self.durability_bound(count, stats);
                let remaining = horizon - depth;
                // Bound transient storage even when one layer fans out widely.
                for input in current {
                    if stop.is_set() {
                        return Err(SolverException::Interrupted);
                    }
                    let checks = Checks {
                        settings: &settings,
                        bound: &self.bound,
                        quality_bound: query.cached_quality_bound(),
                        durability,
                    };
                    let Some(start) = trace.record(input.iter().map(Label::entry)) else {
                        return Ok(Outcome::Handoff);
                    };
                    let siblings = input
                        .par_chunks(CHUNK)
                        .enumerate()
                        .map(|(i, chunk)| {
                            checks.expand(chunk, start + (i * CHUNK) as u32, remaining)
                        })
                        .collect::<Vec<_>>();
                    stats.expanded_labels += input.len();
                    for out in siblings {
                        stats.generated_labels += out.len();
                        for v in out {
                            if v.state.progress >= sim.max_progress {
                                let score = |v: Label| (v.duration, Reverse(v.state.quality));
                                if best.is_none_or(|b| score(v) < score(b)) {
                                    best = Some(v);
                                }
                            } else {
                                let next = depth + v.action.steps();
                                layers[usize::from(next) % 4].push(v);
                            }
                        }
                    }
                    if layers.iter().map(Layer::count).sum::<usize>() > compact_above {
                        let quality_bound = query.quality_bound(stats)?;
                        if !quality_bound.root_may_reach_cap() {
                            return Ok(Outcome::Handoff);
                        }
                        if checks.quality_bound.is_none() {
                            for layer in &mut layers {
                                layer.retain(|v| quality_bound.may_reach_cap(v.state));
                            }
                        }
                        let pending = compact_pending(&mut layers, depth, horizon);
                        compact_above = LARGE_PENDING_LABELS.max(2 * pending);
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
                return Ok(Outcome::Solved(candidate));
            }
            (oldest, older, recent) = (older, recent, stats.expanded_labels - before);
        }
        Ok(Outcome::Handoff)
    }
}

#[cfg(test)]
pub(super) mod tests;
