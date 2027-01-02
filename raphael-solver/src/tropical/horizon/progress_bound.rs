//! Bounds on the progress of a craft with exact durability and effects. The graph leaves out
//! quality, which only removes constraints.
use super::{DEFAULT_HORIZON, NODE_LIMIT, bound::Verdict};
use crate::{
    AtomicFlag,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo},
    tropical::{CraftSettings, Statistics, TABLE_BYTES, polyfill},
};
use dp_tables::{
    Bound, BuildError, Cost, Cover, End, FourPoints, Graph, MayHaveWalk, Position, Scratch, Table,
    Transition, memory::MemoryBudget, one,
};
use raphael_sim::{Action, Effects, Settings, SimulationState, SpecialQualityState};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Node {
    durability: u16,
    effects: Effects,
}

impl Node {
    /// The craft is over. No other node has a durability of 0.
    const END: Self = Self {
        durability: 0,
        effects: Effects::new(),
    };

    fn new(state: SimulationState) -> Self {
        // `explore` allows quality in every state, so `Forbidden` would only duplicate nodes.
        let effects = state
            .effects
            .strip_quality_effects()
            .with_special_quality_state(SpecialQualityState::Normal);
        Self {
            durability: state.durability,
            effects,
        }
    }
}

/// What an action does to the parts of a craft that are not in a `Node`.
#[derive(Clone, Copy, PartialEq)]
struct Edge {
    steps: u8,
    progress: u16,
    /// Negative if the action restores CP.
    cp: i32,
}

/// How actions and crafts look to `check_progress`: CP is the budget and progress is the demand.
///
/// The simulator can restore less CP than an action gives, so a craft never has more than its budget.
struct CpTerms;

impl CpTerms {
    fn action(edge: &Edge) -> (Cost, Cover) {
        // Only an action that adds progress can finish a craft.
        let end = if edge.progress > 0 {
            End::Allowed
        } else {
            End::Forbidden
        };
        (Cost::new(edge.cp), Cover::new(edge.progress.into(), end))
    }

    fn craft(settings: &Settings) -> Position<Node> {
        Position {
            node: Node::new(SimulationState::new(settings)),
            budget: settings.max_cp.into(),
            demand: settings.max_progress.into(),
        }
    }
}

/// How actions and crafts look to `ProgressInSteps`: steps are the budget, and progress is the score.
/// The table does not limit CP. Actions pay for it with progress instead.
#[derive(Clone, Copy)]
struct StepTerms {
    /// The progress for one CP. Each price gives an upper bound, because a craft gets the same price
    /// for its CP as its actions pay.
    cp_prices: [i32; 4],
}

impl StepTerms {
    fn score(self, edge: &Edge) -> [i32; 4] {
        (self.cp_prices).map(|price| i32::from(edge.progress) - price * edge.cp)
    }

    fn craft(state: SimulationState, steps: u8) -> Position<Node> {
        Position {
            node: Node::new(state),
            budget: steps.into(),
            demand: 0,
        }
    }

    fn credit(self, state: SimulationState) -> [i32; 4] {
        (self.cp_prices).map(|price| price * i32::from(state.cp))
    }
}

/// The actions of a craft with its full durability. Both questions read this graph.
pub(super) struct DurabilityGraph {
    settings: CraftSettings,
    graph: Graph<Node, Edge>,
}

impl DurabilityGraph {
    pub(super) fn explore(
        craft: CraftSettings,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Self, BuildError> {
        const CP: u16 = 2000;
        let root = Node::new(SimulationState::new(&craft.simulator_settings));
        let mut settings = **craft;
        settings.simulator_settings.max_progress = u16::MAX;
        // The simulator limits CP to `max_cp`, so leave room for the CP that Tricks restores.
        settings.simulator_settings.max_cp = CP + polyfill::TRICKS_OF_THE_TRADE_CP;
        let graph = Graph::explore(root, NODE_LIMIT, memory, stop, |node, out| {
            if node == Node::END {
                return;
            }
            let mut state = SimulationState {
                cp: CP,
                durability: node.durability,
                progress: 0,
                quality: 0,
                unreliable_quality: 0,
                effects: (node.effects)
                    .with_inner_quiet(polyfill::MOST_INNER_QUIET)
                    .with_quick_innovation_available(true),
            };
            for via in FULL_SEARCH_ACTIONS {
                // Both free touches have the same timing, but only one of them needs Expedience.
                (state.effects).set_expedience(via == ActionCombo::Single(Action::DaringTouch));
                let Ok(after) = use_action_combo(&settings, state, via) else {
                    continue;
                };
                let is_over = after.durability == 0 || after.progress == u16::MAX;
                let edge = Edge {
                    steps: via.steps(),
                    progress: after.progress,
                    cp: i32::from(CP) - i32::from(after.cp),
                };
                out.to(if is_over { Node::END } else { Node::new(after) }, edge);
            }
        });
        Ok(Self {
            settings: craft,
            graph: graph?,
        })
    }

    /// `Excluded` if no macro of any length finishes the craft, at any quality.
    pub(super) fn check_progress(
        &self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Verdict, BuildError> {
        let Self { settings, graph } = self;
        let craft = CpTerms::craft(&settings.simulator_settings);
        let scratch = Scratch {
            bytes: TABLE_BYTES,
            stop,
        };
        let answer = graph.may_have_walk(craft, &scratch, |_, edge, _| CpTerms::action(edge))?;
        // `may_have_walk` can stop before it has computed all of these.
        let values = graph.node_count() * (usize::from(settings.max_cp()) + 1);
        stats.bound_values = stats.bound_values.saturating_add(values);
        Ok(match answer {
            MayHaveWalk::Yes => Verdict::Unknown,
            MayHaveWalk::No(_) => Verdict::Excluded,
        })
    }
}

/// Upper bounds on the progress that a craft can still make in a number of steps.
pub(super) struct ProgressInSteps {
    target: u16,
    terms: StepTerms,
    table: Table<Node, FourPoints>,
}

impl ProgressInSteps {
    pub(super) fn build(
        DurabilityGraph { settings, graph }: &DurabilityGraph,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BuildError> {
        let sim = &settings.simulator_settings;
        // The bounds hold for all prices that are not negative. These go up to the base progress for
        // eight CP.
        let base = i32::from(sim.base_progress);
        let terms = StepTerms {
            cp_prices: [0, base / 32, base / 16, base / 8],
        };
        let table = dp_tables::all(graph)
            .budget(DEFAULT_HORIZON.into())
            .max_plus(|actions, steps, progress| {
                one()
                    + actions.best(|Transition { to, edge, gain }| {
                        gain * progress(to, steps - edge.steps)
                    })
            })?
            .layout(&Scratch {
                bytes: TABLE_BYTES,
                stop,
            })?
            .earns(FourPoints, |edge| terms.score(edge))?
            .reserve()?
            .fill(stop)?;
        stats.bound_values += 4 * graph.node_count() * (usize::from(DEFAULT_HORIZON) + 1);
        Ok(Self {
            target: sim.max_progress,
            terms,
            table,
        })
    }

    /// One upper bound for each price, or `None` if the table does not cover the state.
    fn upper(&self, state: SimulationState, steps: u8) -> Option<[i32; 4]> {
        let Bound::AtMost(scores) = self.table.bound(StepTerms::craft(state, steps)) else {
            return None;
        };
        let credit = self.terms.credit(state);
        Some(std::array::from_fn(|i| scores[i] + credit[i]))
    }

    pub(super) fn allows(&self, state: SimulationState, steps: u8) -> bool {
        let missing = i32::from(self.target.saturating_sub(state.progress));
        self.upper(state, steps)
            .is_none_or(|upper| upper.into_iter().all(|progress| progress >= missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SolverSettings;
    use crate::tropical::tests::settings;
    use Action::*;

    fn table(settings: SolverSettings) -> ProgressInSteps {
        let craft = CraftSettings::new(settings).unwrap();
        let stop = AtomicFlag::new();
        let memory = MemoryBudget::unlimited();
        let graph = DurabilityGraph::explore(craft, &memory, &stop).unwrap();
        ProgressInSteps::build(&graph, &stop, &mut Statistics::default()).unwrap()
    }

    fn verdict(settings: SolverSettings) -> Verdict {
        let craft = CraftSettings::new(settings).unwrap();
        let stop = AtomicFlag::new();
        let memory = MemoryBudget::unlimited();
        let graph = DurabilityGraph::explore(craft, &memory, &stop).unwrap();
        let verdict = graph.check_progress(&stop, &mut Statistics::default());
        verdict.unwrap()
    }

    /// The most progress of any macro with `k` steps. Every state on the way must have a bound that is
    /// not too low.
    fn exact(
        settings: SolverSettings,
        state: SimulationState,
        k: u8,
        table: &ProgressInSteps,
    ) -> u16 {
        if state.is_final(&settings.simulator_settings) || k == 0 {
            return state.progress;
        }
        let mut best = state.progress;
        for via in FULL_SEARCH_ACTIONS {
            if via.steps() <= k
                && let Ok(child) = use_action_combo(&settings, state, via)
            {
                best = best.max(exact(settings, child, k - via.steps(), table));
            }
        }
        for upper in table.upper(state, k).unwrap() {
            assert!(
                upper >= i32::from(best - state.progress),
                "{state:?} {k} {best} {upper}"
            );
        }
        best
    }

    #[test]
    fn every_price_covers_exact_progress_after_any_prefix() {
        for actions in [
            &[
                BasicSynthesis,
                CarefulSynthesis,
                Veneration,
                Groundwork,
                WasteNot,
                Manipulation,
                MasterMend,
            ][..],
            &[
                BasicTouch,
                CarefulSynthesis,
                PrudentSynthesis,
                TrainedPerfection,
                TricksOfTheTrade,
                HeartAndSoul,
                IntensiveSynthesis,
                MuscleMemory,
                QuickInnovation,
            ][..],
            &[
                RapidSynthesis,
                HastyTouch,
                DaringTouch,
                StellarSteadyHand,
                Groundwork,
                DelicateSynthesis,
            ][..],
            &[
                TrainedEye,
                BasicTouch,
                BasicSynthesis,
                MuscleMemory,
                Veneration,
                Manipulation,
            ][..],
        ] {
            let mut s = settings(actions);
            if actions.contains(&StellarSteadyHand) {
                s.simulator_settings.stellar_steady_hand_charges = 1;
            }
            s.simulator_settings.max_durability = 25;
            s.simulator_settings.max_progress = 900;
            let table = table(s);
            for cp in [0, 7, 18, 86, 164, 165, 275] {
                let mut state = SimulationState::new(&s.simulator_settings);
                state.cp = cp;
                let achieved = exact(s, state, 6, &table);
                if achieved > 0 {
                    let mut probe = s;
                    probe.simulator_settings.max_cp = cp;
                    probe.simulator_settings.max_progress = achieved;
                    // The exact walk may have used a clipped refund. Lifting
                    // the clip never justifies declaring it impossible.
                    assert_eq!(verdict(probe), Verdict::Unknown);
                }
            }
        }
    }

    // Without a price on CP, the bound is exact when no action depends on what the table drops.
    #[test]
    fn a_free_price_gives_the_exact_progress_with_enough_cp() {
        let mut s = settings(&[
            BasicSynthesis,
            Veneration,
            Groundwork,
            WasteNot,
            Manipulation,
            HeartAndSoul,
            IntensiveSynthesis,
        ]);
        s.simulator_settings.max_cp = 1000;
        s.simulator_settings.max_durability = 25;
        s.simulator_settings.max_progress = u16::MAX;
        let state = SimulationState::new(&s.simulator_settings);
        let table = table(s);
        for k in 0..=7 {
            let achieved = exact(s, state, k, &table);
            assert_eq!(
                table.upper(state, k).unwrap()[0],
                i32::from(achieved),
                "{k}"
            );
        }
    }

    #[test]
    fn progress_shortfall_requires_a_global_upper_bound() {
        let mut s = settings(&[BasicSynthesis, CarefulSynthesis, BasicTouch]);
        s.simulator_settings.max_cp = 14;
        s.simulator_settings.max_durability = 20;
        s.simulator_settings.base_progress = 100;
        for (target, expected) in [
            (240, Verdict::Unknown),
            (360, Verdict::Unknown),
            (361, Verdict::Excluded),
        ] {
            s.simulator_settings.max_progress = target;
            assert_eq!(verdict(s), expected);
        }
    }
}
