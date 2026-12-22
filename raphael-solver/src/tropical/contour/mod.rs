//! Exact all-length optimization, including strict full-quality queries.
//! A truncated proposal can supply a witness. Only an independent
//! exhaustive search can return an optimal result.
mod bound;
mod expand;
mod policy;
mod progress;
mod quality_bound;

#[cfg(test)]
use std::cmp::Reverse;
use std::num::NonZeroU16;
use std::ops::ControlFlow::{self, Break, Continue};

use raphael_sim::*;
use rayon::prelude::*;

#[cfg(test)]
use crate::{AtomicFlag, actions::FULL_SEARCH_ACTIONS};
use crate::{
    SolverException, SolverSettings,
    actions::{ActionCombo, use_action_combo},
    tropical::{Candidate, Query, Score, Statistics},
    utils::ScopedTimer,
};
use quality_bound::Ceiling;
pub(crate) use quality_bound::PooledQualityBound;

#[derive(Clone, Copy)]
struct Label {
    state: SimulationState,
    duration: u16,
    action: ActionCombo,
    parent: usize,
    upper: u16,
}

// The allocation bounds in the depth proof use these lower bounds on stride.
const _: () = assert!(size_of::<Label>() >= 24);
const _: () = assert!(size_of::<(usize, ActionCombo)>() >= 1);

impl Label {
    fn dominates(self, r: Self, ceiling: Ceiling) -> bool {
        let a = self.state;
        let b = r.state;
        a.cp >= b.cp
            && a.durability >= b.durability
            && a.quality >= b.quality
            && (self.duration <= r.duration || ceiling.below_cap() && a.quality > b.quality)
    }
    fn key(&self) -> (u64, u16) {
        (self.state.effects.into_bits(), self.state.progress)
    }
}

// Exact at fixed depth under normal conditions. Higher durability may
// upgrade an underfunded last Groundwork but cannot shorten a live prefix.
fn reduce(v: &mut [Label], ceiling: Ceiling) -> usize {
    use std::ops::Range;

    fn covered(v: &[Label], a: Label, ceiling: Ceiling) -> bool {
        let mut k = 0;
        while k < v.len() {
            if v[k].dominates(a, ceiling) {
                return true;
            }
            k += 1;
        }
        false
    }

    fn insert(v: &mut [Label], run: Range<usize>, a: Label, ceiling: Ceiling) -> usize {
        let mut j = run.start;
        let mut used = run.end;
        while j < used {
            if a.dominates(v[j], ceiling) {
                used -= 1;
                v[j] = v[used];
            } else {
                j += 1;
            }
        }
        v[used] = a;
        used + 1
    }

    fn step(v: &mut [Label], run: Range<usize>, a: Label, ceiling: Ceiling) -> Range<usize> {
        let start = if run.start < run.end && v[run.start].key() != a.key() {
            run.end
        } else {
            run.start
        };
        if covered(&v[start..run.end], a, ceiling) {
            start..run.end
        } else {
            start..insert(v, start..run.end, a, ceiling)
        }
    }

    let mut run = 0..0;
    let mut i = 0;
    while i < v.len() {
        let a = v[i];
        run = step(v, run, a, ceiling);
        i += 1;
    }
    run.end
}

fn order_labels(v: &mut [Label]) {
    v.par_sort_unstable_by_key(Label::key);
}

fn compact(v: &mut Vec<Label>, ceiling: Ceiling) {
    order_labels(v);
    let used = reduce(v, ceiling);
    v.truncate(used);
}

mod depth;
impl depth::Report for Query<'_> {
    fn report(&self, processed: usize) {
        self.report(processed);
    }
}

mod layers;
mod pass;
use pass::{Buffer, Frontier};
mod trace;
use layers::{Levels, Pending};
use trace::Trace;

#[cfg(test)]
type Rank = (u16, Reverse<u16>, Reverse<u16>, u16);

#[cfg(test)]
impl Score {
    fn rank(self, target: u16) -> Rank {
        (
            self.quality.min(target),
            Reverse(self.steps),
            Reverse(self.duration),
            self.quality,
        )
    }
}

// Only an exhaustive pass can issue a conclusion. The proposal is a
// separate call whose only useful output is a legal incumbent.
struct Pass<'a> {
    engine: Engine<'a>,
    sweep: Sweep,
    interval: Interval,
    incumbent: Option<Candidate>,
}

struct Sweep {
    projection: expand::Projection,
    span: NonZeroU16,
}

impl Sweep {
    fn new(settings: SolverSettings, span: NonZeroU16) -> Self {
        Self {
            projection: expand::Projection::Sampled(progress::Breakpoints::new(settings)),
            span,
        }
    }
}

enum Interval {
    Root(u16),
    Resume(Crossings),
}

// A failed pass has exhausted the portion above its floor. A complete set
// of first crossings covers one further interval, with its own parent trace.
struct Crossings {
    floor: u16,
    trace: Trace,
    levels: Levels,
}

impl Interval {
    fn floor(&self) -> u16 {
        match self {
            Self::Root(floor) => *floor,
            Self::Resume(seed) => seed.floor,
        }
    }

    fn begin(
        self,
        settings: SolverSettings,
        ceiling: Ceiling,
        incumbent: Option<Candidate>,
        lower: Option<u16>,
    ) -> depth::SearchState {
        let mut pending = Pending::new();
        let (trace, saved, buffer) = if ceiling.upper() < self.floor() {
            // A rejected root supplies no coverage for the next interval.
            (Trace::new(), Levels::new(), None)
        } else {
            match self {
                Self::Resume(seed) => (seed.trace, seed.levels, None),
                Self::Root(_) => {
                    pending.seed(Label {
                        state: SimulationState::new(&settings.simulator_settings),
                        duration: 0,
                        parent: usize::MAX,
                        action: ActionCombo::None,
                        upper: ceiling.upper(),
                    });
                    let buffer = lower.map(Buffer::new);
                    (Trace::new(), Levels::new(), buffer)
                }
            }
        };
        depth::SearchState {
            frontier: Frontier {
                pending,
                incumbent,
                buffer,
            },
            saved,
            trace,
        }
    }
}

#[derive(Clone, Copy)]
struct Engine<'a> {
    settings: SolverSettings,
    quality_bound: &'a PooledQualityBound,
    stop: &'a crate::AtomicFlag,
}

impl Engine<'_> {
    fn visit<R: depth::Report>(
        self,
        interval: Interval,
        lower: Option<u16>,
        incumbent: Option<Candidate>,
        projection: &expand::Projection,
        reporter: &R,
        stats: &mut Statistics,
    ) -> (depth::SearchState, pass::Status) {
        let schedule = depth::Schedule {
            settings: self.settings,
            quality_bound: self.quality_bound,
            projection,
            stop: self.stop,
            floor: interval.floor(),
        };
        let state = interval.begin(
            self.settings,
            self.quality_bound.ceiling(),
            incumbent,
            lower,
        );
        state.exhaust(schedule, reporter, stats)
    }
}

impl Query<'_> {
    fn engine(&self, stats: &mut Statistics) -> Result<Engine<'_>, SolverException> {
        Ok(Engine {
            settings: self.settings(),
            quality_bound: self.quality_bound(stats)?,
            stop: self.stop(),
        })
    }

    pub(crate) fn all_lengths(
        &self,
        stats: &mut Statistics,
    ) -> Result<Vec<Action>, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Contour");
        let engine = self.engine(stats)?;
        let seed = if engine.proposing() {
            let _timer = ScopedTimer::new("Tropical / Contour / Proposal");
            engine.propose(self, stats)?
        } else {
            None
        };
        let best = {
            let _timer = ScopedTimer::new("Tropical / Contour / Proof");
            engine.exhaustive(seed).finish(self, stats)?
        };
        if self.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        self.replay(best.ok_or(SolverException::NoSolution)?)
    }
}

fn capped(incumbent: Option<&Candidate>, cap: u16) -> u16 {
    match incumbent {
        Some(candidate) => candidate.score.quality.min(cap),
        None => 0,
    }
}

impl<'a> Engine<'a> {
    fn proposing(self) -> bool {
        self.settings.allow_non_max_quality_solutions && self.quality_bound.has_table()
    }

    fn propose<R: depth::Report>(
        self,
        reporter: &R,
        stats: &mut Statistics,
    ) -> Result<Option<Candidate>, SolverException> {
        let (state, status) = self.visit(
            Interval::Root(0),
            None,
            None,
            &expand::Projection::Exact,
            reporter,
            stats,
        );
        match status {
            pass::Status::Interrupted => Err(SolverException::Interrupted),
            pass::Status::ProposalLimit | pass::Status::Complete => Ok(state.frontier.incumbent),
        }
    }

    /// A strict request exhausts just the cap. Without a pooled bound,
    /// one pass down to zero avoids repeatedly visiting the same labels.
    fn exhaustive(self, incumbent: Option<Candidate>) -> Pass<'a> {
        let span =
            NonZeroU16::new(policy::span(self.settings.base_quality())).unwrap_or(NonZeroU16::MIN);
        let sweep = Sweep::new(self.settings, span);
        let cap = self.settings.max_quality();
        let floor = if !self.settings.allow_non_max_quality_solutions {
            cap
        } else if !self.quality_bound.has_table() {
            0
        } else {
            self.quality_bound
                .ceiling()
                .upper()
                .saturating_sub(sweep.span.get() - 1)
                .max(capped(incumbent.as_ref(), cap))
        };
        Pass {
            engine: self,
            sweep,
            interval: Interval::Root(floor),
            incumbent,
        }
    }
}

impl Pass<'_> {
    fn finish<R: depth::Report>(
        mut self,
        reporter: &R,
        stats: &mut Statistics,
    ) -> Result<Option<Candidate>, SolverException> {
        loop {
            match self.advance(reporter, stats)? {
                Continue(next) => self = next,
                Break(best) => return Ok(best),
            }
        }
    }

    fn advance<R: depth::Report>(
        self,
        reporter: &R,
        stats: &mut Statistics,
    ) -> Result<ControlFlow<Option<Candidate>, Self>, SolverException> {
        let Self {
            engine,
            sweep,
            interval,
            incumbent,
        } = self;
        let floor = interval.floor();
        let lower = if floor > 0 && engine.settings.allow_non_max_quality_solutions {
            Some(floor.saturating_sub(sweep.span.get()))
        } else {
            None
        };
        let (state, status) = engine.visit(
            interval,
            lower,
            incumbent,
            &sweep.projection,
            reporter,
            stats,
        );
        if matches!(status, pass::Status::Interrupted) {
            return Err(SolverException::Interrupted);
        }
        let depth::SearchState {
            frontier, trace, ..
        } = state;
        let incumbent = frontier.incumbent;
        let Some(lower) = lower else {
            return Ok(Break(incumbent));
        };
        let best = capped(incumbent.as_ref(), engine.settings.max_quality());
        if best >= floor {
            return Ok(Break(incumbent));
        }
        let next = lower.max(best);
        let interval = match frontier.buffer {
            Some(buffer) => Interval::Resume(Crossings {
                floor: next,
                trace,
                levels: buffer.levels,
            }),
            None => Interval::Root(next),
        };
        Ok(Continue(Self {
            engine,
            sweep,
            interval,
            incumbent,
        }))
    }
}

#[cfg(test)]
pub(crate) fn solve(
    settings: SolverSettings,
    stop: &AtomicFlag,
    progress: &dyn Fn(usize),
    stats: &mut Statistics,
) -> Result<Vec<Action>, SolverException> {
    Query::new(settings, stop, progress)?.all_lengths(stats)
}

#[cfg(test)]
mod independent;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod feasibility {
    use super::*;

    #[test]
    fn a_zero_quality_finish_beats_an_empty_language() {
        let mut settings = SolverSettings {
            simulator_settings: Settings {
                max_cp: 40,
                max_durability: 10,
                max_progress: 120,
                max_quality: 1000,
                base_progress: 100,
                base_quality: 100,
                job_level: 100,
                allowed_actions: ActionMask::none().add(Action::BasicSynthesis),
                stellar_steady_hand_charges: 0,
                backload_progress: false,
                adversarial: false,
            },
            allow_non_max_quality_solutions: true,
        };
        let run = |s| solve(s, &AtomicFlag::new(), &|_| {}, &mut Statistics::default());
        assert_eq!(run(settings), Ok(vec![Action::BasicSynthesis]));
        settings.simulator_settings.max_progress += 1;
        assert_eq!(run(settings), Err(SolverException::NoSolution));
        settings.simulator_settings.adversarial = true;
        assert!(matches!(
            run(settings),
            Err(SolverException::InternalError(_))
        ));
    }
}

#[cfg(test)]
mod stellar {
    use super::*;

    // In this alphabet every action consumes CP, durability or a charge.
    // Enumerate without dominance, progress breakpoints or a time horizon.
    fn exact(settings: &SolverSettings, s: SimulationState, bound: &bound::Bound) -> Option<Rank> {
        if s.is_final(&settings.simulator_settings) {
            return (s.progress >= settings.max_progress()).then_some((
                s.quality.min(settings.max_quality()),
                Reverse(0),
                Reverse(0),
                s.quality,
            ));
        }
        let mut best = None;
        for action in FULL_SEARCH_ACTIONS {
            if let Ok(next) = use_action_combo(settings, s, action)
                && let Some((q, Reverse(n), Reverse(t), raw)) = exact(settings, next, bound)
            {
                best = best.max(Some((
                    q,
                    Reverse(n + u16::from(action.steps())),
                    Reverse(t + u16::from(action.duration())),
                    raw,
                )));
            }
        }
        if let Some((q, ..)) = best {
            assert!(bound.upper(s) >= i32::from(q), "{s:?}");
        }
        best
    }

    #[test]
    fn rapid_and_daring_suffixes_survive_the_resource_projection() {
        use Action::*;
        let actions = [
            BasicSynthesis,
            BasicTouch,
            RapidSynthesis,
            StellarSteadyHand,
            HastyTouch,
            DaringTouch,
            Veneration,
        ];
        let mut settings = SolverSettings {
            simulator_settings: Settings {
                max_cp: 24,
                max_durability: 40,
                max_progress: 520,
                max_quality: 1600,
                base_progress: 101,
                base_quality: 100,
                job_level: 100,
                allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
                stellar_steady_hand_charges: 1,
                backload_progress: false,
                adversarial: false,
            },
            allow_non_max_quality_solutions: true,
        };
        let stop = AtomicFlag::new();
        for charges in [1, 2] {
            settings.simulator_settings.stellar_steady_hand_charges = charges;
            for progress in [505, 506, 765] {
                settings.simulator_settings.max_progress = progress;
                let sim = &settings.simulator_settings;
                let mut stats = Statistics::default();
                let query = Query::new(settings, &stop, &|_| {}).unwrap();
                let table = bound::Bound::build(&query, &mut stats).unwrap();
                let value = exact(&settings, SimulationState::new(sim), &table);
                for scale in [policy::RAPID, 2 * policy::RAPID] {
                    let coarse = bound::Bound::coarse(&query, scale, &mut stats).unwrap();
                    assert_eq!(value, exact(&settings, SimulationState::new(sim), &coarse));
                }
                let actions = solve(settings, &stop, &|_| {}, &mut stats).unwrap();
                let s = SimulationState::from_macro(sim, &actions).unwrap();
                assert!(s.progress >= progress);
                assert_eq!(
                    value,
                    Some((
                        s.quality.min(sim.max_quality),
                        Reverse(actions.len() as u16),
                        Reverse(actions.iter().map(|a| u16::from(a.time_cost())).sum()),
                        s.quality,
                    ))
                );
            }
        }
    }

    // Force the upper pass to fail one point above the true optimum.
    // A tied winner in the next interval may be discovered at a terminal
    // in the first pass or need a saved nonterminal and its parent trace.
    #[test]
    fn next_interval_recovers_exact_scores_and_parent_paths() {
        use Action::*;
        let stop = AtomicFlag::new();
        let mut saved_paths = 0;
        let actions = [
            BasicSynthesis,
            CarefulSynthesis,
            BasicTouch,
            StandardTouch,
            Innovation,
            GreatStrides,
            TrainedPerfection,
        ];
        for cp in [0, 7, 17, 18, 24, 35, 36, 43, 50, 54, 61, 72, 89] {
            for progress in [115, 121, 182, 235, 301] {
                let settings = SolverSettings {
                    simulator_settings: Settings {
                        max_cp: cp,
                        max_durability: 30,
                        max_progress: progress,
                        max_quality: 1600,
                        base_progress: 101,
                        base_quality: 100,
                        job_level: 100,
                        allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
                        stellar_steady_hand_charges: 0,
                        backload_progress: false,
                        adversarial: false,
                    },
                    allow_non_max_quality_solutions: true,
                };
                let sim = &settings.simulator_settings;
                let mut stats = Statistics::default();
                let query = Query::new(settings, &stop, &|_| {}).unwrap();
                let bound = query.quality_bound(&mut stats).unwrap().table();
                let Some(best) = exact(&settings, SimulationState::new(sim), bound) else {
                    continue;
                };
                // A real first floor never exceeds the root ceiling.
                if bound.upper(SimulationState::new(sim)) <= i32::from(best.0) {
                    continue;
                }
                let pass = Pass {
                    engine: query.engine(&mut stats).unwrap(),
                    sweep: Sweep::new(settings, NonZeroU16::MIN),
                    interval: Interval::Root(best.0 + 1),
                    incumbent: None,
                };
                let next = pass
                    .advance(&query, &mut stats)
                    .unwrap()
                    .continue_value()
                    .expect("first floor is infeasible");
                let winner = &next.incumbent;
                assert!(winner.as_ref().is_none_or(|w| w.score.quality <= best.0));
                if winner.is_none()
                    && matches!(&next.interval, Interval::Resume(x) if x.levels.has_labels())
                {
                    saved_paths += 1;
                }
                let winner = next
                    .advance(&query, &mut stats)
                    .unwrap()
                    .break_value()
                    .unwrap()
                    .unwrap();
                assert_eq!(winner.score.rank(sim.max_quality), best);
                let replay = SimulationState::from_macro(sim, &winner.actions).unwrap();
                assert!(replay.progress >= progress);
                assert_eq!(replay.quality, best.3);
                assert_eq!(winner.actions.len(), usize::from(best.1.0));
                assert_eq!(
                    winner
                        .actions
                        .iter()
                        .map(|a| u16::from(a.time_cost()))
                        .sum::<u16>(),
                    best.2.0
                );
            }
        }
        assert!(saved_paths > 0);
    }
}
