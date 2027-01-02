//! Turns the steps of a craft into nodes and edges.
use super::{
    Amounts, CP, Craft, DURABILITY, ReducedState, Template, UnreliableLevels, Weights,
    actions::MergedStep, numbers, weigh, weights_at,
};
use crate::tropical::polyfill;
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
    pub initial: Effects,
    pub weights: Weights,
    pub(super) roomy: Settings,
}

impl<'g, V: Fn(&Craft) -> ReducedState + Sync> Explorer<'g, V> {
    pub fn new(setup: &'g Setup, reduce: V) -> Self {
        let settings = &setup.settings;
        let initial = Effects::initial(settings);
        Self {
            setup,
            initial,
            weights: weights_at(&reduce, initial),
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
