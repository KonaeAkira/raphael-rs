//! Explores each reduced state once instead of each set of buffs.
use super::{
    Amounts, CP, Craft, DURABILITY, ReducedState, Template, UnreliableLevels, Weights,
    actions::MergedStep,
    buffs::{
        BUFFS, BuffUse, Enough, Found, KnownRepresentatives, MUSCLE_MEMORY, PERFECTION, Prepared,
        Representative, credit, gives,
    },
    numbers, weigh, weights_at,
};
use crate::{tropical::polyfill, utils::maximum_muscle_memory_utilization};
use dp_tables::{
    AtomicFlag, BuildError, Graph, GraphBuilder, Outcomes,
    memory::{Counted, MemoryBudget},
};
use raphael_sim::{Action, Combo, Effects, Settings};

#[derive(Clone)]
pub struct Setup {
    pub settings: Settings,
    pub actions: Vec<&'static [Action]>,
    pub unreliable_levels: UnreliableLevels,
}

/// A step in the units of the reduced state, before rounding.
#[derive(Clone, Copy)]
pub struct UnroundedEdge {
    pub cost: i32,
    pub cover: i32,
    pub earns: i32,
    pub can_end: bool,
}

pub struct Explorer<'g, V> {
    pub setup: &'g Setup,
    pub(super) reduce: V,
    pub(super) initial: Effects,
    pub weights: Weights,
    pub(super) roomy: Settings,
    /// In the order of `BUFFS`.
    pub(super) buffs: [BuffUse; BUFFS.len()],
}

impl<'g, V: Fn(&Craft) -> ReducedState + Sync> Explorer<'g, V> {
    pub fn new(setup: &'g Setup, reduce: V) -> Self {
        let settings = &setup.settings;
        let initial = Effects::initial(settings);
        let mut buffs = BUFFS.each_ref().map(|buff| {
            let reduce = |value| reduce(&Craft::empty((buff.with)(initial, value)));
            let none = reduce(0);
            let uses = !matches!(buff.enough, Enough::All | Enough::MostTurnsIfHidden);
            let most = if uses { buff.most } else { 0 };
            let credits: Vec<_> = (0..=most)
                .map(|value| credit(reduce(value), none))
                .collect();
            // With `backload_progress`, the first progress takes these buffs away. A craft
            // without them then loses less, if the function values them.
            let one = (buff.with)(Effects::new(), 1);
            let is_taken = settings.backload_progress && one.strip_quality_effects() != one;
            let has_value = credits.iter().any(|credit| *credit != [0; 3]);
            let values = (0..=buff.most).filter(|&value| (buff.can_be)(value, &initial));
            BuffUse {
                values: values.collect(),
                credits,
                fewer: !(is_taken && has_value && matches!(buff.enough, Enough::Last)),
                paid: false,
                found: Found::default(),
            }
        });
        let weights = weights_at(&reduce, initial);
        buffs[MUSCLE_MEMORY].paid = {
            let gain = i32::from(maximum_muscle_memory_utilization(settings));
            let gain = weights.progress_left.map(|weight| -weight * gain);
            let credit = buffs[MUSCLE_MEMORY].credits.last();
            credit.is_some_and(|&credit| gives(credit, gain))
        };
        buffs[PERFECTION].paid = {
            let [_, available, active] = buffs[PERFECTION].credits[..] else {
                unreachable!("`BUFFS` has three values for Trained Perfection");
            };
            let gain = weights
                .durability
                .map(|weight| weight * polyfill::PERFECTION_UNITS);
            gives(available, active) && gives(active, gain)
        };
        Self {
            setup,
            initial,
            weights,
            reduce,
            // There is room for every cost. A repair cannot restore more than the real maximum allows,
            // see `polyfill::most_restored_units`.
            roomy: Settings {
                max_cp: CP as u16 + polyfill::TRICKS_OF_THE_TRADE_CP,
                max_durability: (DURABILITY as u16).saturating_add(
                    polyfill::DURABILITY_UNIT * polyfill::most_restored_units(settings),
                ),
                max_progress: u16::MAX,
                ..*settings
            },
            buffs,
        }
    }

    pub fn root(&self) -> Template {
        Template {
            buffs: self.constant(self.initial).buffs,
            unreliable_level: 0,
        }
    }

    pub fn constant(&self, buffs: Effects) -> ReducedState {
        (self.reduce)(&Craft::empty(buffs))
    }

    pub fn representative(&self, buffs: Effects) -> Representative {
        let reduced = self.constant(buffs);
        Representative { buffs, reduced }
    }

    /// The node after a step without an action.
    pub fn wait(&self, node: Template, buffs: Effects) -> Template {
        let after = buffs.tick_down().with_combo(Combo::None);
        let unreliable_level = if buffs.adversarial_guard_active() {
            node.unreliable_level
        } else {
            0
        };
        let buffs = self.constant(after).buffs;
        Template {
            buffs,
            unreliable_level,
        }
    }

    /// The graph of the nodes that the start of the craft can reach. `expand` returns the moves of a
    /// node.
    pub fn explore<E: Counted + Send, R: IntoIterator<Item = Outcomes<(Template, E)>>>(
        &mut self,
        node_limit: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        expand: impl Fn(&Self, Template, &[Representative]) -> R + Sync,
    ) -> Result<Graph<Template, E>, BuildError> {
        'again: loop {
            let mut representatives = KnownRepresentatives::new(memory);
            let mut graph = GraphBuilder::new(self.root(), node_limit, memory, stop)?;
            while let Some(batch) = graph.next_batch() {
                match self.find_representatives(batch.nodes(), &mut representatives, memory)? {
                    Prepared::Enough => {}
                    Prepared::NeedsMoreValues => continue 'again,
                }
                batch.expand(|node| expand(self, node, representatives.of(node)))?;
            }
            // `finish` needs memory to copy the graph.
            drop(representatives);
            return Ok(graph.finish()?);
        }
    }

    pub fn edges(&self, step: &MergedStep) -> [UnroundedEdge; 2] {
        let edge = |change: &_| self.edge(step.from, step.to, change, step.can_end);
        let first = edge(&step.changes[0]);
        if step.is_pair() {
            [first, edge(&step.changes[1])]
        } else {
            [first; 2]
        }
    }

    fn edge(
        &self,
        from: ReducedState,
        to: ReducedState,
        change: &Amounts<i32>,
        can_end: bool,
    ) -> UnroundedEdge {
        let weighed = weigh(&self.weights, *change);
        let [from, to] = [from, to].map(numbers);
        let [budget, needs, earns] = std::array::from_fn(|k| to[k] - from[k] + weighed[k]);
        UnroundedEdge {
            cost: -budget,
            cover: -needs,
            earns,
            can_end,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::contour::quality_bound::{NODE_LIMIT, PooledEdge, moves};

    #[test]
    fn the_representative_of_horizon_is_the_only_one() {
        use crate::{
            actions::{ActionCombo, FULL_SEARCH_ACTIONS},
            tropical::horizon::step_bound::{Requirement, Terms},
        };
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        let all = raphael_sim::ActionMask::all().remove(Action::TrainedPerfection);
        let mut nodes = 0;
        for i in 0..64 {
            let has = |bit| i >> bit & 1 == 1;
            settings.allowed_actions = all;
            if has(0) {
                settings.allowed_actions = all
                    .remove(Action::HeartAndSoul)
                    .remove(Action::QuickInnovation);
            }
            settings.adversarial = has(1);
            settings.backload_progress = has(2);
            settings.stellar_steady_hand_charges = if has(3) { 3 } else { 0 };
            let requirement = if has(4) {
                Requirement::Progress
            } else {
                Requirement::Quality
            };
            (settings.base_progress, settings.base_quality) =
                if has(5) { (100, 300) } else { (300, 100) };
            let setup = Setup {
                settings,
                actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
                unreliable_levels: UnreliableLevels::NONE_AND_ANY,
            };
            let terms = Terms::new(&settings, requirement);
            let mut explorer = Explorer::new(&setup, |craft| terms.reduce(craft));
            let memory = MemoryBudget::unlimited();
            let explored = explorer
                .explore(
                    NODE_LIMIT,
                    &memory,
                    &AtomicFlag::new(),
                    |explorer, node, representatives| {
                        let buffs: Vec<_> = representatives
                            .iter()
                            .map(|representative| representative.buffs)
                            .collect();
                        assert_eq!(buffs, [Terms::representative(node.buffs, explorer.initial)]);
                        moves(explorer, node, representatives, 1)
                    },
                )
                .unwrap();
            nodes += explored.node_count();
        }
        assert!(nodes > 10_000, "{nodes}");
    }

    /// The reduced state hides Great Strides. The number of its turns matters only with 10 Inner
    /// Quiet, which the first batches do not have, so the exploration starts again. The graph must
    /// be the same as if it had all representatives from the start.
    #[test]
    fn exploring_starts_again_if_the_representatives_are_not_enough() {
        use crate::{
            actions::{ActionCombo, FULL_SEARCH_ACTIONS},
            tropical::horizon::step_bound::{Requirement, Terms},
        };
        const GREAT_STRIDES: usize = 4;
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        settings.allowed_actions = raphael_sim::ActionMask::all();
        let setup = Setup {
            settings,
            actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
            unreliable_levels: UnreliableLevels::NONE_AND_ANY,
        };
        let terms = Terms::new(&settings, Requirement::Quality);
        let reduce = |craft: &Craft| {
            let turns = craft.buffs.great_strides();
            let reduced = terms.reduce(craft);
            let credit = if craft.buffs.inner_quiet() < 10 {
                turns.min(1)
            } else {
                turns
            };
            ReducedState {
                buffs: reduced.buffs.with_great_strides(0),
                value: reduced.value + i32::from(credit),
                ..reduced
            }
        };
        let memory = MemoryBudget::new(1 << 30);
        let graph = |fewer| {
            let mut explorer = Explorer::new(&setup, reduce);
            assert!(explorer.buffs[GREAT_STRIDES].fewer);
            explorer.buffs[GREAT_STRIDES].fewer = fewer;
            let stop = AtomicFlag::new();
            let explored = explorer.explore(
                NODE_LIMIT,
                &memory,
                &stop,
                |explorer, node, representatives| moves(explorer, node, representatives, 1),
            );
            assert!(!explorer.buffs[GREAT_STRIDES].fewer);
            explored.unwrap()
        };
        let rows = |graph: &Graph<Template, PooledEdge>| -> Vec<_> {
            let rows = graph.nodes().map(|(&node, moves)| {
                let moves = moves.map(|both| both.map(|(&to, &edge)| (to, edge)));
                (node, moves.collect::<Vec<_>>())
            });
            rows.collect()
        };
        let [again, at_once] = [true, false].map(graph);
        assert!(again.node_count() > 100);
        assert_eq!(rows(&again), rows(&at_once));
        drop((again, at_once));
        assert_eq!(memory.left(), 1 << 30);
    }
}
