//! Exact fixed-length search for macros that reach the quality cap.
//!
//! For each length the real simulator determines legality. Relaxed remaining
//! rewards can reject a prefix, but only an exhausted layer can win.
//! Withdrawing from a length delegates the entire query to the all-lengths proof.
mod bound;
mod durability;

use super::{Candidate, Query, Score, Statistics, contour::PooledQualityBound};
use crate::{
    SolverException, SolverSettings,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo},
    utils::ScopedTimer,
};
use bound::{Axis, Bound};
use raphael_sim::{Action, SimulationState};
use rayon::prelude::*;
use std::cell::OnceCell;
use std::cmp::Reverse;

const DEFAULT_HORIZON: u8 = 30;
const MAX_HORIZON: u8 = 2 * DEFAULT_HORIZON;
const MAX_EXPANDED_LABELS: usize = 12_000_000;
const MAX_PENDING_LABELS: usize = 4_000_000;
const CHUNK: usize = 96;
const ROOT: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Label {
    state: SimulationState,
    duration: u16,
    parent: u32,
    action: ActionCombo,
}

impl Label {
    // A larger progress value can force premature completion. Keep it exact.
    fn key(&self) -> (u64, u16, u16, u16) {
        (
            self.state.effects.into_bits(),
            self.state.progress,
            self.state.durability,
            self.state.unreliable_quality,
        )
    }
    #[cfg(test)]
    fn covers(&self, other: &Self) -> bool {
        self.state.cp >= other.state.cp
            && self.state.quality >= other.state.quality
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
        )
    });
    // Every action waits two or three seconds. best[t] includes all
    // waits through 2 * depth + t. Zero means no earlier label.
    let mut best = [0u32; MAX_HORIZON as usize + 1];
    let mut used = 0;
    for i in 0..labels.len() {
        let x = labels[i];
        if used == 0 || labels[used - 1].key() != x.key() {
            best[..=usize::from(depth)].fill(0);
        }
        let t = usize::from(x.duration - 2 * u16::from(depth));
        let q = 1 + u32::from(x.state.quality);
        if best[t] >= q {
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

fn compact_pending(layers: &mut [Vec<Label>; 4], depth: u8, horizon: u8) {
    // A later batch cannot revive a dominated label. Each occupied slot
    // contains a single future depth, even across wraparound.
    for next in depth + 1..=(depth + 3).min(horizon - 1) {
        prune(&mut layers[usize::from(next) % 4], next);
    }
}

fn reconstruct(trace: &[(u32, ActionCombo)], last: Label) -> Vec<Action> {
    let mut cursor = last.parent;
    let mut suffix = vec![last.action];
    while cursor != ROOT {
        let (parent, action) = trace[cursor as usize];
        if action != ActionCombo::None {
            suffix.push(action);
        }
        cursor = parent;
    }
    suffix
        .into_iter()
        .rev()
        .flat_map(|a| a.actions().iter().copied())
        .collect()
}

// Worker threads borrow the prepared bounds, never the Query or its callback.
struct Checks<'a> {
    settings: &'a SolverSettings,
    bound: &'a Bound,
    quality_bound: Option<&'a PooledQualityBound>,
    durability: Option<&'a durability::Table>,
}

impl Checks<'_> {
    fn expand(&self, labels: &[Label], start: usize, remaining: u8) -> Vec<Label> {
        let sim = &self.settings.simulator_settings;
        let mut out = Vec::new();
        for (i, v) in labels.iter().enumerate() {
            for action in FULL_SEARCH_ACTIONS {
                let lines = action.steps();
                if lines > remaining {
                    continue;
                }
                let Ok(state) = use_action_combo(self.settings, v.state, action) else {
                    continue;
                };
                if state.is_final(sim) {
                    if lines != remaining
                        || state.progress < sim.max_progress
                        || state.quality < sim.max_quality
                    {
                        continue;
                    }
                } else if lines == remaining
                    || !self.bound.may_finish_at_cap(state, remaining - lines)
                    || self
                        .durability
                        .is_some_and(|b| !b.allows(state, remaining - lines))
                    || self.quality_bound.is_some_and(|b| !b.may_reach_cap(state))
                {
                    continue;
                }
                out.push(Label {
                    state,
                    duration: v.duration + u16::from(action.duration()),
                    parent: (start + i) as u32,
                    action,
                });
            }
        }
        out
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
    predicted > MAX_PENDING_LABELS as u64
}

pub(super) enum Outcome {
    Solved(Candidate),
    /// Only the query's cached bound and the counters survive a handoff.
    Handoff,
}

pub(super) struct HorizonSolver<'a> {
    query: &'a Query<'a>,
    axis: Axis,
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
            .is_none_or(|bound| bound.first_candidate_length > DEFAULT_HORIZON);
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
            axis,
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
        if self.axis != Axis::Quality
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
        let (mut older, mut recent) = (0, 0);
        for horizon in self.bound.first_candidate_length..=self.bound.last_candidate_length {
            let probe = query.cached_quality_bound().is_none()
                && settings.allow_non_max_quality_solutions
                && (horizon - self.bound.first_candidate_length >= MISSES
                    || stats.expanded_labels > self.bound.layer_size()
                    || forecast_large(older, recent));
            if probe && !query.quality_bound(stats)?.root_may_reach_cap() {
                return Ok(Outcome::Handoff);
            }
            let before = stats.expanded_labels;
            if self.bound.prepare(horizon, stop, stats).is_none() {
                return if stop.is_set() {
                    Err(SolverException::Interrupted)
                } else {
                    Ok(Outcome::Handoff)
                };
            }
            // Combos take one to three lines. A fourth slot lets us take
            // the input layer before generating its three possible outputs.
            let mut layers: [Vec<Label>; 4] = Default::default();
            let mut trace = Vec::new();
            layers[0].push(initial);
            stats.generated_labels += 1;
            let mut best: Option<Label> = None;
            for depth in 0..horizon {
                if stop.is_set() {
                    return Err(SolverException::Interrupted);
                }
                let mut current = std::mem::take(&mut layers[usize::from(depth) % 4]);
                prune(&mut current, depth);
                let offset = trace.len();
                if stats.expanded_labels + current.len() > MAX_EXPANDED_LABELS {
                    return Ok(Outcome::Handoff);
                }
                let durability = self.durability_bound(current.len(), stats);
                trace.extend(current.iter().map(|v| (v.parent, v.action)));
                let remaining = horizon - depth;
                let checks = Checks {
                    settings: &settings,
                    bound: &self.bound,
                    quality_bound: query.cached_quality_bound(),
                    durability,
                };
                // Bound transient storage even when one layer fans out widely.
                // A budget exit must discard any provisional winner.
                for (part, input) in current.chunks(CHUNK * 512).enumerate() {
                    if stop.is_set() {
                        return Err(SolverException::Interrupted);
                    }
                    let start = offset + part * CHUNK * 512;
                    let siblings = input
                        .par_chunks(CHUNK)
                        .enumerate()
                        .map(|(i, chunk)| checks.expand(chunk, start + i * CHUNK, remaining))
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
                    if layers.iter().map(Vec::len).sum::<usize>() > MAX_PENDING_LABELS {
                        compact_pending(&mut layers, depth, horizon);
                        if layers.iter().map(Vec::len).sum::<usize>() > MAX_PENDING_LABELS {
                            return Ok(Outcome::Handoff);
                        }
                    }
                }
                query.report(stats.expanded_labels);
            }
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            if let Some(last) = best {
                let candidate = Candidate {
                    actions: reconstruct(&trace, last),
                    score: Score {
                        quality: last.state.quality,
                        steps: u16::from(horizon),
                        duration: last.duration,
                    },
                };
                return Ok(Outcome::Solved(candidate));
            }
            (older, recent) = (recent, stats.expanded_labels - before);
        }
        Ok(Outcome::Handoff)
    }
}

#[cfg(test)]
pub(super) mod tests;
