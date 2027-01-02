//! Exact all-length optimization, including strict full-quality queries.
//! Each pass expands a limited number of labels per length. The others wait for the next pass.
mod beam;
mod expand;
mod pareto_front;
mod progress;
pub(super) mod quality_bound;
mod search_queue;

#[cfg(test)]
use std::cmp::Reverse;

use std::num::NonZeroUsize;

use raphael_sim::*;
use tropical_algebra::Monomial;

#[cfg(test)]
use crate::{
    AtomicFlag, SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
};
use crate::{
    SolverException,
    actions::ActionCombo,
    tropical::{
        CheckedSettings, Score, Solution, SolveContext, Statistics,
        layer::{EffectsKey, Pending, PendingLabel, QueuedLayer, SameDepth},
        reversed, sort_key,
        template_graph::{PooledEdge, Template},
        trace::{Entry, Recorded, Trace},
    },
    utils::ScopedTimer,
};
use beam::Beam;
use dp_tables::{
    BuildError, Graph, Recurrence, Transition,
    memory::{Buffer, MemoryBudget, OutOfMemory},
    one_if as done_if,
};
use pareto_front::SortEntry;
use progress::Breakpoints;
pub(super) use quality_bound::QualityBound;
use quality_bound::RootBound;

const TWICE: NonZeroUsize = NonZeroUsize::new(2).unwrap();

/// The most quality a macro can still earn while finishing progress.
/// The table spends CP, durability and the value of certain buffs from one pool.
pub(super) fn quality_with_cp_and_durability(
    graph: &Graph<Template, PooledEdge>,
    pooled_cp: u16,
    progress: i32,
) -> Result<Recurrence<Template, PooledEdge>, BuildError> {
    dp_tables::from_root(graph)
        .budget(pooled_cp)
        // For a refund, turns_left must fall by more than the CP returned.
        .fill_order(|state, cp| cp + state.turns_left())
        .demand(progress)
        .max_plus(|actions, cp, progress, quality| {
            actions.best(|Transition { to, edge, gain }| {
                let cp = cp.require(edge.min_cp) - edge.cost;
                let progress = progress.saturating_sub(edge.progress);
                let can_stop = progress.is_zero() & edge.can_end;
                gain * (quality(to, cp, progress) + done_if(can_stop))
            })
        })
}

fn solve(
    context: &SolveContext<'_>,
    stats: &mut Statistics,
) -> Result<Option<Solution>, SolverException> {
    let quality = context.quality_with_cp_and_durability(stats)?;
    let mut beam = Beam::from_root(context, quality)?;
    let mut width = beam.initial_width();
    while beam.has_waiting_labels() {
        beam.search_pass(width, stats)?;
        width = width.saturating_mul(TWICE);
    }
    Ok(beam.best_finish)
}

pub(super) fn best_at_any_length(
    context: &mut SolveContext<'_>,
    stats: &mut Statistics,
) -> Result<Solution, SolverException> {
    let _timer = ScopedTimer::new("Tropical / Contour");
    context.drop_bound_if_out_of_memory();
    let best = solve(context, stats)?;
    if context.stop().is_set() {
        return Err(SolverException::Interrupted);
    }
    best.ok_or(SolverException::NoSolution)
}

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
    /// `None` for the initial state, which has no parent.
    action: Option<ActionCombo>,
}

/// The fields of a `Label` with the state as one value.
struct LabelFields {
    state: SimulationState,
    duration: u16,
    upper: u16,
    parent: u32,
    action: Option<ActionCombo>,
}

const _: () = assert!(size_of::<Label>() == 32);

impl PendingLabel for Label {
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

    fn action(&self) -> Option<ActionCombo> {
        self.action
    }

    type Rule = RootBound;

    /// `group_by_effects` allocates an entry and a `u32`. Later `undominated` has the entries and
    /// the indices that it returns.
    const INDEX_BYTES: usize = size_of::<SortEntry>() + size_of::<u32>();

    fn prune(
        labels: SameDepth<'_, Self>,
        root_bound: RootBound,
        memory: &MemoryBudget,
    ) -> Result<Buffer<u32>, OutOfMemory> {
        pareto_front::undominated(
            labels.labels(),
            pareto_front::Older::default(),
            root_bound,
            memory,
        )
    }
}

impl From<LabelFields> for Label {
    fn from(fields: LabelFields) -> Self {
        let LabelFields {
            state,
            duration,
            upper,
            parent,
            action,
        } = fields;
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
}

impl Label {
    fn entry(&self) -> Entry {
        self.action.map(|action| (self.parent, action))
    }

    fn key(&self) -> (EffectsKey, u16) {
        (EffectsKey::new(self.effects), self.progress)
    }

    /// A pass expands the labels with the highest ranks. The others wait.
    fn rank(&self) -> u64 {
        sort_key([self.upper, self.quality, self.cp, reversed(self.duration)])
    }
}

#[derive(Clone, Copy)]
enum Steps {
    Same(RootBound),
    /// Any finish of the longer label also works from the shorter one. It then gives at least the
    /// same quality in fewer steps, so the durations do not matter. The term of the shorter label
    /// has the shortest duration, so it can also be compared with a term for `Same`.
    Fewer,
}

impl Label {
    // Removing dominated labels is exact at a fixed depth, and also if the dominating label has
    // fewer steps and was expanded. Higher durability may upgrade an underfunded last Groundwork
    // but cannot shorten a live prefix.
    //
    // The final quality of any suffix is min(quality + b, best_quality + a), where
    // a and b depend only on the suffix, or `u16::MAX` if that is less. If both qualities
    // are greater then the final quality is greater, unless both reach max quality.
    /// A label is not needed if the term of another label with the same key dominates its term.
    fn term(self, steps: Steps) -> Monomial<4> {
        TermFields {
            cp: self.cp,
            durability: self.durability,
            quality: self.quality,
            best_quality: self.quality.saturating_add(self.unreliable_quality),
            duration: self.duration,
        }
        .term(steps)
    }
}

struct TermFields {
    cp: u16,
    durability: u16,
    quality: u16,
    best_quality: u16,
    duration: u16,
}

impl TermFields {
    fn term(self, steps: Steps) -> Monomial<4> {
        let (time, needed) = match steps {
            Steps::Same(root_bound) => {
                let time = i32::from(u16::MAX - self.duration);
                (
                    time,
                    if root_bound.below_max_quality() {
                        0
                    } else {
                        time
                    },
                )
            }
            Steps::Fewer => (u16::MAX.into(), u16::MAX.into()),
        };
        // One point of quality is worth more than any duration.
        let value = |quality: u16| ((i32::from(quality) - (1 << 15)) << 16) | time;
        Monomial::new(
            self.cp.into(),
            [
                self.durability.into(),
                value(self.quality),
                value(self.best_quality),
                needed,
            ],
        )
    }
}

impl Label {
    fn root(context: &SolveContext<'_>, root_bound: RootBound) -> Self {
        Self::from(LabelFields {
            state: SimulationState::new(&context.settings().simulator_settings),
            duration: 0,
            upper: root_bound.upper(),
            parent: 0,
            action: None,
        })
    }
}

#[cfg(test)]
mod independent;
#[cfg(test)]
mod tests;

#[test]
fn a_label_dominates_another_one() {
    let root = RootBound::from_root(10, Some(10)).unwrap();
    let below = RootBound::from_root(10, Some(5)).unwrap();
    let max = u16::MAX;
    let label = |[cp, durability, quality, unreliable_quality, duration]: [u16; 5]| Label {
        effects: Effects::new(),
        parent: 0,
        cp,
        durability,
        progress: 0,
        quality,
        unreliable_quality,
        duration,
        upper: 0,
        action: None,
    };
    let a = [5, 5, 5, 5, 5];
    for (a, b, expected) in [
        (a, a, [true, true, true]),
        (a, [6, 5, 5, 5, 5], [false, false, false]),
        (a, [5, 6, 5, 5, 5], [false, false, false]),
        (a, [5, 5, 6, 4, 5], [false, false, false]),
        (a, [5, 5, 4, 7, 5], [false, false, false]),
        (a, [5, 5, 3, 6, 5], [true, true, true]),
        (a, [5, 5, 5, 5, 4], [false, false, true]),
        (a, [5, 5, 4, 5, 4], [false, true, true]),
        (a, [5, 5, 4, 6, 4], [false, false, true]),
        (a, [5, 5, 5, 4, 4], [false, false, true]),
        ([5, 5, max, 9, 5], [5, 5, max, 0, 5], [true, true, true]),
        ([0, 0, max, max, max], [0, 0, 0, 0, 0], [false, true, true]),
    ] {
        let steps = [Steps::Same(root), Steps::Same(below), Steps::Fewer];
        let dominates = steps.map(|steps| label(a).term(steps).dominates(label(b).term(steps)));
        assert_eq!(dominates, expected, "{a:?} {b:?}");
    }
}

#[cfg(test)]
mod feasibility {
    use super::*;
    use crate::tropical::ProgressReporter;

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
            let mut context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {}))?;
            let winner = best_at_any_length(&mut context, &mut Statistics::default())?;
            context.replay(winner)
        };
        assert_eq!(run(settings), Ok(vec![Action::BasicSynthesis]));
        settings.simulator_settings.max_progress += 1;
        assert_eq!(run(settings), Err(SolverException::NoSolution));
    }
}

#[cfg(test)]
mod stellar {
    use super::{independent::Rank, *};
    use crate::tropical::ProgressReporter;
    use quality_bound::Table;

    // In this alphabet every action consumes CP, durability or a charge.
    // Enumerate without dominance, progress classes or a time horizon.
    fn exact(settings: &SolverSettings, s: SimulationState, bound: &Table) -> Option<Rank> {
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
                let mut context =
                    SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
                let bound = context
                    .quality_with_cp_and_durability(&mut stats)
                    .unwrap()
                    .table();
                let value = exact(&settings, SimulationState::new(sim), bound);
                quality_bound::for_each_table(&settings, |table| {
                    assert_eq!(value, exact(&settings, SimulationState::new(sim), table));
                });
                let actions = best_at_any_length(&mut context, &mut stats)
                    .unwrap()
                    .actions;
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

    // Labels of the optimum wait in the narrow passes, so the answer comes from a later pass.
    #[test]
    fn every_first_width_leads_to_the_same_score() {
        use Action::*;
        let stop = AtomicFlag::new();
        let mut improved = 0;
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
                let context =
                    SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
                let quality = context.quality_with_cp_and_durability(&mut stats).unwrap();
                let Some(best) = exact(&settings, SimulationState::new(sim), quality.table())
                else {
                    continue;
                };
                for (first, forget) in (1..5).flat_map(|first| [(first, false), (first, true)]) {
                    let mut beam = Beam::from_root(&context, quality).unwrap();
                    for width in first.. {
                        let width = NonZeroUsize::new(width).unwrap();
                        beam.search_pass(width, &mut stats).unwrap();
                        while forget && beam.forget_expanded().is_some() {}
                        let found = beam.best_finish.as_ref();
                        let optimal = found.is_some_and(|x| x.score.rank(sim.max_quality) == best);
                        if !beam.has_waiting_labels() {
                            break;
                        }
                        improved += usize::from(!optimal);
                    }
                    let winner = beam.best_finish.unwrap();
                    assert_eq!(winner.score.rank(sim.max_quality), best);
                    assert!(crate::tropical::solve_context::replay_valid(
                        context.settings(),
                        &winner
                    ));
                }
            }
        }
        assert!(improved > 0);
    }
}
