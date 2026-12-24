//! Exact all-length optimization, including strict full-quality queries.
//! A truncated proposal can supply a witness. Only an independent
//! exhaustive search can return an optimal result.
mod bound;
mod depth;
mod expand;
mod frontier;
mod layers;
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
use crate::{
    AtomicFlag, SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
};
use crate::{
    SolverException,
    actions::ActionCombo,
    tropical::{
        Candidate, CheckedSettings, Query, Score, Statistics, best_quality,
        label_list::LabelList,
        layer::{EffectsKey, Layer, Pending, PendingLabel, PrunedLayer},
        trace::{Entry, ROOT, Recorded, Trace},
    },
    utils::ScopedTimer,
};
use expand::SearchMode;
use frontier::{BandPlan, Frontier, LowerBands, Status};
use layers::LabelsByDepth;
use progress::Breakpoints;
use quality_bound::Ceiling;
pub(super) use quality_bound::PooledQualityBound;

/// A search holds millions of labels. The fields of the state are stored directly, because
/// `SimulationState` ends in padding that would make a label 40 bytes.
#[derive(Clone, Copy)]
struct Label {
    effects: Effects,
    parent: u32,
    cp: u16,
    durability: u16,
    progress: u16,
    quality: u16,
    unreliable_quality: u16,
    duration: u16,
    upper: u16,
    action: ActionCombo,
}

const _: () = assert!(size_of::<Label>() == 32);

// The allocation bounds in the depth proof use these lower bounds on stride.
const _: () = assert!(size_of::<Label>() >= 24);
const _: () = assert!(size_of::<Entry>() >= 1);

impl PendingLabel for Label {
    fn effects(&self) -> Effects {
        self.effects
    }

    fn action(&self) -> ActionCombo {
        self.action
    }

    type Rule = Ceiling;

    fn prune(labels: &mut Vec<Self>, _depth: u16, ceiling: Ceiling) {
        compact(labels, ceiling);
    }
}

impl Label {
    fn new(
        state: SimulationState,
        duration: u16,
        action: ActionCombo,
        parent: u32,
        upper: u16,
    ) -> Self {
        let SimulationState {
            cp,
            durability,
            progress,
            quality,
            unreliable_quality,
            effects,
        } = state;
        Self {
            effects,
            parent,
            cp,
            durability,
            progress,
            quality,
            unreliable_quality,
            duration,
            upper,
            action,
        }
    }

    fn entry(&self) -> Entry {
        (self.parent, self.action)
    }

    fn state(&self) -> SimulationState {
        SimulationState {
            cp: self.cp,
            durability: self.durability,
            progress: self.progress,
            quality: self.quality,
            unreliable_quality: self.unreliable_quality,
            effects: self.effects,
        }
    }

    // The final quality of any suffix is min(quality + b, best_quality + a), where
    // a and b depend only on the suffix. Compare both, and require both to be
    // greater before a longer duration is allowed.
    fn dominates(self, r: Self, ceiling: Ceiling) -> bool {
        let a = self.state();
        let b = r.state();
        a.cp >= b.cp
            && a.durability >= b.durability
            && a.quality >= b.quality
            && best_quality(a) >= best_quality(b)
            && (self.duration <= r.duration
                || ceiling.below_cap()
                    && a.quality > b.quality
                    && best_quality(a) > best_quality(b))
    }
    fn key(&self) -> (EffectsKey, u16) {
        (EffectsKey::new(self.effects), self.progress)
    }
}

// Exact at fixed depth. Higher durability may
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

/// Start from the original state, even if Horizon has already built the bound.
pub(super) struct ContourSolver<'a> {
    query: &'a Query<'a>,
    quality_bound: &'a PooledQualityBound,
}

impl<'a> ContourSolver<'a> {
    fn new(query: &'a Query<'a>, stats: &mut Statistics) -> Result<Self, SolverException> {
        Ok(Self {
            query,
            quality_bound: query.quality_bound(stats)?,
        })
    }

    pub(super) fn solve(
        query: &'a Query<'a>,
        stats: &mut Statistics,
    ) -> Result<Candidate, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Contour");
        let solver = Self::new(query, stats)?;
        // Only an exhaustive pass can issue a conclusion. The proposal is a
        // separate call whose only useful output is a legal incumbent.
        let incumbent = if query.settings().allow_non_max_quality_solutions
            && solver.quality_bound.has_table()
        {
            let _timer = ScopedTimer::new("Tropical / Contour / Proposal");
            solver.propose(stats)?
        } else {
            None
        };
        let best = {
            let _timer = ScopedTimer::new("Tropical / Contour / Proof");
            solver.exhaustive(incumbent).finish(stats)?
        };
        if query.stop().is_set() {
            return Err(SolverException::Interrupted);
        }
        best.ok_or(SolverException::NoSolution)
    }

    fn search_interval(
        &self,
        interval: QualityInterval,
        plan: Option<BandPlan>,
        incumbent: Option<Candidate>,
        mode: SearchMode<'_>,
        stats: &mut Statistics,
    ) -> (depth::SearchState, Status) {
        let schedule = depth::Schedule {
            solver: self,
            mode,
            floor: interval.floor,
        };
        let state = interval.begin(
            self.query.settings(),
            self.quality_bound.ceiling(),
            incumbent,
            plan,
        );
        state.exhaust(schedule, stats)
    }

    fn propose(&self, stats: &mut Statistics) -> Result<Option<Candidate>, SolverException> {
        let (state, status) = self.search_interval(
            QualityInterval::root(0),
            None,
            None,
            SearchMode::Proposal,
            stats,
        );
        match status {
            Status::Interrupted => Err(SolverException::Interrupted),
            Status::TraceFull => Err(SolverException::SearchQueueCapacityExceeded),
            Status::ProposalLimit | Status::Complete => Ok(state.frontier.incumbent),
        }
    }

    /// A strict request exhausts just the cap. Without a pooled bound,
    /// one pass down to zero avoids repeatedly visiting the same labels.
    fn exhaustive(self, incumbent: Option<Candidate>) -> QualitySweep<'a> {
        let settings = self.query.settings();
        let span =
            NonZeroU16::new(policy::span(settings.base_quality())).unwrap_or(NonZeroU16::MIN);
        let cap = settings.max_quality();
        let floor = if !settings.allow_non_max_quality_solutions {
            cap
        } else if !self.quality_bound.has_table() {
            0
        } else {
            self.quality_bound
                .ceiling()
                .upper()
                .saturating_sub(span.get() - 1)
                .max(capped(incumbent.as_ref(), cap))
        };
        QualitySweep::new(self, span, floor, incumbent)
    }
}

fn capped(incumbent: Option<&Candidate>, cap: u16) -> u16 {
    match incumbent {
        Some(candidate) => candidate.score.quality.min(cap),
        None => 0,
    }
}

enum Start {
    Root,
    Resume {
        trace: Trace,
        labels: LabelsByDepth,
        lower: LowerBands,
    },
}

struct QualityInterval {
    floor: u16,
    start: Start,
}

impl QualityInterval {
    fn root(floor: u16) -> Self {
        Self {
            floor,
            start: Start::Root,
        }
    }

    fn begin(
        self,
        settings: CheckedSettings,
        ceiling: Ceiling,
        incumbent: Option<Candidate>,
        plan: Option<BandPlan>,
    ) -> depth::SearchState {
        let mut pending = Pending::new();
        let (trace, saved, lower) = if ceiling.upper() < self.floor {
            // A rejected root supplies no coverage for the next interval.
            (Trace::new(), LabelsByDepth::new(), None)
        } else {
            match self.start {
                Start::Resume {
                    trace,
                    labels,
                    lower,
                } => (trace, labels, Some(lower)),
                Start::Root => {
                    pending.seed(Label::new(
                        SimulationState::new(&settings.simulator_settings),
                        0,
                        ActionCombo::None,
                        ROOT,
                        ceiling.upper(),
                    ));
                    (
                        Trace::new(),
                        LabelsByDepth::new(),
                        plan.map(|plan| LowerBands::new(self.floor, plan)),
                    )
                }
            }
        };
        depth::SearchState {
            frontier: Frontier {
                pending,
                incumbent,
                lower,
            },
            saved,
            trace,
        }
    }
}

/// Search successively lower quality intervals until a full interval proves
/// the incumbent optimal or all permitted scores have been exhausted.
struct QualitySweep<'a> {
    solver: ContourSolver<'a>,
    breakpoints: Breakpoints,
    plan: BandPlan,
    interval: QualityInterval,
    incumbent: Option<Candidate>,
}

impl<'a> QualitySweep<'a> {
    fn new(
        solver: ContourSolver<'a>,
        span: NonZeroU16,
        floor: u16,
        incumbent: Option<Candidate>,
    ) -> Self {
        Self {
            breakpoints: Breakpoints::new(solver.query.settings()),
            solver,
            plan: BandPlan {
                span,
                limit: policy::CACHE_PENDING,
            },
            interval: QualityInterval::root(floor),
            incumbent,
        }
    }

    fn finish(mut self, stats: &mut Statistics) -> Result<Option<Candidate>, SolverException> {
        loop {
            match self.advance(stats)? {
                Continue(next) => self = next,
                Break(best) => return Ok(best),
            }
        }
    }

    fn advance(
        self,
        stats: &mut Statistics,
    ) -> Result<ControlFlow<Option<Candidate>, Self>, SolverException> {
        let floor = self.interval.floor;
        let settings = self.solver.query.settings();
        let lower = (floor > 0 && settings.allow_non_max_quality_solutions)
            .then(|| floor.saturating_sub(self.plan.span.get()));
        let (state, status) = self.solver.search_interval(
            self.interval,
            lower.is_some().then_some(self.plan),
            self.incumbent,
            SearchMode::Exhaustive(&self.breakpoints),
            stats,
        );
        match status {
            Status::Interrupted => return Err(SolverException::Interrupted),
            Status::TraceFull => return Err(SolverException::SearchQueueCapacityExceeded),
            Status::ProposalLimit => unreachable!("only proposals can truncate an interval"),
            Status::Complete => {}
        }
        let depth::SearchState {
            frontier, trace, ..
        } = state;
        let incumbent = frontier.incumbent;
        let Some(lower) = lower else {
            return Ok(Break(incumbent));
        };
        let best = capped(incumbent.as_ref(), settings.max_quality());
        if best >= floor {
            return Ok(Break(incumbent));
        }
        // A failed pass has exhausted the portion above its floor. The first crossings
        // saved for the band below it are complete. Their parents are entries of `trace`.
        let start = match frontier.lower.and_then(LowerBands::next_band) {
            Some((labels, lower)) => Start::Resume {
                trace,
                labels,
                lower,
            },
            None => Start::Root,
        };
        Ok(Continue(Self {
            interval: QualityInterval {
                floor: lower.max(best),
                start,
            },
            incumbent,
            ..self
        }))
    }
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
        let stop = AtomicFlag::new();
        let run = |s| {
            let query = Query::new(s, &stop, &|_| {})?;
            query.replay(ContourSolver::solve(&query, &mut Statistics::default())?)
        };
        assert_eq!(run(settings), Ok(vec![Action::BasicSynthesis]));
        settings.simulator_settings.max_progress += 1;
        assert_eq!(run(settings), Err(SolverException::NoSolution));
    }
}

#[cfg(test)]
mod stellar {
    use super::*;

    // In this alphabet every action consumes CP, durability or a charge.
    // Enumerate without dominance, progress classes or a time horizon.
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
            assert!(bound.upper(s) >= Some(u32::from(q)), "{s:?}");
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
                for &scale in &policy::WIDTHS[1..] {
                    let coarse = bound::Bound::coarse(&query, scale, &mut stats).unwrap();
                    assert_eq!(value, exact(&settings, SimulationState::new(sim), &coarse));
                }
                let actions = ContourSolver::solve(&query, &mut stats).unwrap().actions;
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
        let (mut saved_paths, mut restarts, mut resumes) = (0, 0, 0);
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
                if bound.upper(SimulationState::new(sim)) <= Some(u32::from(best.0)) {
                    continue;
                }
                let solver = ContourSolver::new(&query, &mut stats).unwrap();
                let sweep = QualitySweep::new(solver, NonZeroU16::MIN, best.0 + 1, None);
                let next = sweep
                    .advance(&mut stats)
                    .unwrap()
                    .continue_value()
                    .expect("first floor is infeasible");
                let winner = &next.incumbent;
                assert!(winner.as_ref().is_none_or(|w| w.score.quality <= best.0));
                if winner.as_ref().is_none_or(|w| w.score.quality < best.0)
                    && matches!(&next.interval.start, Start::Resume { labels, .. } if labels.has_labels())
                {
                    saved_paths += 1;
                }
                let winner = next
                    .advance(&mut stats)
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
                // Several bands must fail before the optimum is reached.
                for gap in [2, 5, 40] {
                    if bound.upper(SimulationState::new(sim)) < Some(u32::from(best.0 + gap)) {
                        continue;
                    }
                    let span = NonZeroU16::new(gap.div_ceil(4)).unwrap();
                    // Small limits drop bands, so that later bands restart at the root.
                    for limit in [0, 3, 20, policy::CACHE_PENDING] {
                        let solver = ContourSolver::new(&query, &mut stats).unwrap();
                        let mut sweep = QualitySweep::new(solver, span, best.0 + gap, None);
                        sweep.plan.limit = limit;
                        let winner = loop {
                            match sweep.advance(&mut stats).unwrap() {
                                Continue(next) => sweep = next,
                                Break(winner) => break winner.unwrap(),
                            }
                            if matches!(sweep.interval.start, Start::Root) {
                                restarts += 1;
                            } else {
                                resumes += 1;
                            }
                        };
                        assert_eq!(winner.score.rank(sim.max_quality), best);
                        assert!(crate::tropical::query::replay_valid(
                            query.settings(),
                            &winner
                        ));
                    }
                }
            }
        }
        assert!(saved_paths > 0 && restarts > 0 && resumes > 0);
    }
}
