//! The bounds of the labels that have a number of steps left.
use super::{
    prices::UNIT,
    solver::RewardInSteps,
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

/// The tables cover every length below `remaining`.
pub struct RemainingLayers<'a> {
    pub(super) bound: &'a mut RewardInSteps,
    pub(super) remaining: u8,
}

impl RemainingLayers<'_> {
    pub fn free_least_useful(&mut self) -> Option<()> {
        let bytes = self.bound.price_tables.bytes();
        self.bound.price_tables.shorten_to(self.remaining);
        if self.bound.price_tables.bytes() < bytes {
            return Some(());
        }
        self.bound.free_least_useful()
    }

    /// Free what the later layers do not read if filling it again writes fewer bytes.
    pub fn next_layer(&mut self, written_bytes: usize) -> Option<LayerBound<'_>> {
        self.remaining = self.remaining.checked_sub(1)?;
        if written_bytes > self.bound.price_tables.bytes() {
            // A child of these labels has fewer than `remaining` steps left.
            self.bound.price_tables.shorten_to(self.remaining);
        }
        Some(self.current())
    }

    pub fn current(&self) -> LayerBound<'_> {
        LayerBound {
            bound: self.bound,
            remaining: NonZeroU8::MIN.saturating_add(self.remaining),
        }
    }
}

/// `RewardInSteps::prepare` has extended the tables to every length below `remaining`.
#[derive(Clone, Copy)]
pub struct LayerBound<'a> {
    pub(super) bound: &'a RewardInSteps,
    remaining: NonZeroU8,
}

pub enum Child<'a> {
    Last,
    Unfinished(ChildBound<'a>),
}

#[derive(Clone, Copy)]
pub struct ChildBound<'a> {
    bound: &'a RewardInSteps,
    steps_left: NonZeroU8,
}

impl<'a> LayerBound<'a> {
    pub fn layer_size(self) -> usize {
        self.bound.layer_size()
    }

    pub fn requirement(self) -> Requirement {
        self.bound.requirement()
    }

    pub fn spent_work(self) -> CellUpdates {
        self.bound.spent_work
    }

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

struct Cases {
    normal: Places,
    /// Always `None` without adversarial mode.
    poor: Option<Places>,
}

impl Cases {
    fn find(graph: &TemplateGraph, effects: Effects) -> Option<Self> {
        Some(Self {
            normal: graph.find(effects, AFTER_NORMAL)?,
            poor: (graph.model.settings.simulator_settings.adversarial)
                .then(|| graph.find(effects, AFTER_POOR))
                .flatten(),
        })
    }

    /// The cases are those of `UnreliableLevels::cases` for `UNRELIABLE_LEVELS`.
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
        let graph = &self.bound.price_tables.graph;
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

    /// Negative if a table excludes the state. In units of `1 / UNIT`.
    #[inline]
    fn upper(&self, states: States) -> i32x8 {
        let ChildBound { bound, steps_left } = self.child;
        let model = &bound.price_tables.graph.model;
        let k = steps_left.get();
        let quality = i32x8::splat(model.settings.max_quality().into());
        let progress = (i32x8::splat(self.progress_needed) - states.progress).at_least(0);
        let resources = Resources::from(states);
        self.nodes.least(&states, |places, earned| {
            let (demand, reward) = (model.terms).project(progress, (quality - earned).at_least(0));
            let demand = demand.to_array();
            let target = reward * UNIT;
            let mut excess = i32x8::MAX;
            for table in bound.price_tables.newest_first() {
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

    #[inline]
    pub fn allows(self, state: SimulationState) -> bool {
        let graph = &self.bound.price_tables.graph;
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
        let model = &self.bound.price_tables.graph.model;
        let progress = model.progress_needed(state.effects) - i32::from(state.progress);
        let (demand, reward) = model.terms.project(
            progress.max(0),
            (i32::from(model.settings.max_quality()) - earned).max(0),
        );
        (self.bound.price_tables.newest_first())
            .all(|table| table.upper(state, k, places, demand) >= reward * UNIT)
    }
}
