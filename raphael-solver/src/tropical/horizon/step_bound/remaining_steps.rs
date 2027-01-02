//! The bounds of the labels that have a number of steps left.
use super::{
    prices::UNIT,
    solver::StepBound,
    state::{Requirement, Resources},
    template_graph::{AFTER_NORMAL, AFTER_POOR, Places, TemplateGraph, UNRELIABLE_LEVELS},
};
use crate::tropical::{
    CellUpdates,
    bound_table::{BoundTable, Finished, FrozenBound},
    state_block::States,
};
use raphael_sim::{Effects, SimulationState};
use std::num::NonZeroU8;
use tropical_algebra::{MaxPlus, number::Number};
use wide::{CmpGt, CmpLt, i32x8};

/// The bounds for the layers of one length, from the first layer to the last. The tables cover
/// every length below `remaining`, the number of steps left for the labels of the next layer.
pub struct RemainingLayers<'a> {
    pub(super) bound: &'a mut StepBound,
    pub(super) remaining: u8,
}

impl RemainingLayers<'_> {
    /// Free the part that this layer and the later ones do not read, then the oldest table.
    pub fn free_least_useful(&mut self) -> Option<()> {
        let bytes = self.bound.prices.bytes();
        self.bound.prices.shorten_to(self.remaining);
        if self.bound.prices.bytes() < bytes {
            return Some(());
        }
        self.bound.free_least_useful()
    }

    /// `written_bytes` is the size of the labels of the earlier layers. If the tables take fewer
    /// bytes, free the part that this layer and the later ones do not read. If the next length
    /// needs that part again, filling it writes fewer than `written_bytes`.
    pub fn next_layer(&mut self, written_bytes: usize) -> Option<LayerBound<'_>> {
        self.remaining = self.remaining.checked_sub(1)?;
        if written_bytes > self.bound.prices.bytes() {
            // A child of these labels has fewer than `remaining` steps left.
            self.bound.prices.shorten_to(self.remaining);
        }
        Some(self.current())
    }

    /// The bound that `next_layer` returned last, with the tables that are left.
    pub fn current(&self) -> LayerBound<'_> {
        LayerBound {
            bound: self.bound,
            remaining: NonZeroU8::MIN.saturating_add(self.remaining),
        }
    }
}

/// The bound for labels that have `remaining` steps left. `StepBound::prepare` has extended the
/// tables to every shorter length.
#[derive(Clone, Copy)]
pub struct LayerBound<'a> {
    pub(super) bound: &'a StepBound,
    remaining: NonZeroU8,
}

pub enum Child<'a> {
    /// No steps are left after this child.
    Last,
    Unfinished(ChildBound<'a>),
}

#[derive(Clone, Copy)]
pub struct ChildBound<'a> {
    bound: &'a StepBound,
    steps_left: NonZeroU8,
}

impl<'a> LayerBound<'a> {
    pub fn layer_size(self) -> usize {
        self.bound.layer_size()
    }

    pub fn requirement(self) -> Requirement {
        self.bound.requirement()
    }

    pub fn chosen_work(self) -> CellUpdates {
        self.bound.chosen_work
    }

    /// Return `None` if fewer than `steps` steps are left.
    #[inline]
    pub fn after(self, steps: NonZeroU8) -> Option<Child<'a>> {
        let left = self.remaining.get().checked_sub(steps.get())?;
        Some(NonZeroU8::new(left).map_or(Child::Last, |steps_left| {
            Child::Unfinished(ChildBound {
                bound: self.bound,
                steps_left,
            })
        }))
    }
}

/// The nodes for the two cases of the states with the same effects.
struct Cases {
    normal: Places,
    /// `None` if the graph has no node for the Poor case. Without adversarial mode that is always
    /// so.
    poor: Option<Places>,
}

impl Cases {
    /// Return `None` if the graph has no node for the Normal case.
    fn find(graph: &TemplateGraph, effects: Effects) -> Option<Self> {
        Some(Self {
            normal: graph.find(effects, AFTER_NORMAL)?,
            poor: (graph.model.settings.simulator_settings.adversarial)
                .then(|| graph.find(effects, AFTER_POOR))
                .flatten(),
        })
    }

    /// The smaller value of the cases of each state. `value` gets the quality that the case has
    /// earned, and is negative if the case excludes the state. The cases are those of
    /// `UnreliableLevels::cases` for `UNRELIABLE_LEVELS`.
    #[inline]
    fn least(&self, states: &States, value: impl Fn(Places, i32x8) -> i32x8) -> i32x8 {
        let normal = value(self.normal, states.quality + states.unreliable_quality);
        let Some(poor) = self.poor else {
            return normal;
        };
        let has_poor = states.unreliable_quality.simd_gt(i32x8::ZERO);
        let excluded = normal.simd_lt(i32x8::ZERO);
        if !(has_poor & !excluded).any() {
            return normal;
        }
        has_poor.blend(normal.min(value(poor, states.quality)), normal)
    }
}

pub struct Frozen<'a> {
    child: ChildBound<'a>,
    nodes: Cases,
    effects: Effects,
    /// The progress that a state without progress needs besides the bonus of Muscle Memory.
    progress_needed: i32,
}

impl<'a> BoundTable for LayerBound<'a> {
    type Frozen = Frozen<'a>;

    fn freeze(self, effects: Effects, steps: NonZeroU8) -> Option<Frozen<'a>> {
        let Child::Unfinished(child) = self.after(steps)? else {
            return None;
        };
        let graph = &self.bound.prices.graph;
        Some(Frozen {
            child,
            nodes: Cases::find(graph, effects)?,
            effects,
            progress_needed: graph.model.progress_needed(effects),
        })
    }
}

impl FrozenBound for Frozen<'_> {
    /// `freeze` returns `None` if no steps are left, so a finished child is too short.
    const FINISHED: Finished = Finished::Drop;

    /// Negative if a table excludes the state. Otherwise the smallest difference between the value
    /// of a table and the reward that is still needed, in units of `1 / UNIT`.
    #[inline]
    fn upper(&self, states: States) -> i32x8 {
        let ChildBound { bound, steps_left } = self.child;
        let model = &bound.prices.graph.model;
        let k = steps_left.get();
        let quality = i32x8::splat(model.settings.max_quality().into());
        let progress = (i32x8::splat(self.progress_needed) - states.progress).at_least(0);
        let resources = Resources::from(states);
        self.nodes.least(&states, |places, earned| {
            let (demand, reward) = (model.terms).project(progress, (quality - earned).at_least(0));
            let demand = demand.to_array();
            let target = reward * UNIT;
            let mut excess = i32x8::MAX;
            for table in bound.prices.newest_first() {
                let bounds = table.bounds(k, places);
                let values = i32x8::new(bounds.cells_x8(demand));
                let MaxPlus(upper) = MaxPlus(values) * table.credit(resources, self.effects, k);
                excess = excess.min(upper - target);
                if excess.simd_lt(i32x8::ZERO).all() {
                    break;
                }
            }
            excess
        })
    }
}

impl ChildBound<'_> {
    #[inline]
    pub fn steps_left(self) -> NonZeroU8 {
        self.steps_left
    }

    /// Whether every table allows a macro through `state` that reaches max quality.
    #[inline]
    pub fn allows(self, state: SimulationState) -> bool {
        let graph = &self.bound.prices.graph;
        let allows = |(unreliable_level, more): (u8, i32)| {
            (graph.find(state.effects, unreliable_level)).is_none_or(|places| {
                self.places_allow(places, state, i32::from(state.quality) + more)
            })
        };
        let [a, b] = UNRELIABLE_LEVELS.cases(state.unreliable_quality);
        allows(a) && (a == b || allows(b))
    }

    #[inline]
    fn places_allow(self, places: Places, state: SimulationState, earned: i32) -> bool {
        let k = self.steps_left.get();
        let model = &self.bound.prices.graph.model;
        let progress = model.progress_needed(state.effects) - i32::from(state.progress);
        let (demand, reward) = model.terms.project(
            progress.max(0),
            (i32::from(model.settings.max_quality()) - earned).max(0),
        );
        (self.bound.prices.newest_first())
            .all(|table| table.upper(state, k, places, demand) >= reward * UNIT)
    }
}
