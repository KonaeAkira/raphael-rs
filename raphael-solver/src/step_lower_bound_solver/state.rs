use std::num::NonZeroU8;

use raphael_sim::*;

use crate::{
    SolverSettings,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo},
};

/// Resources of the states used to sample actions. Enough to use any `ActionCombo`.
const CP: u16 = 1000;
const DURABILITY: u16 = 100;

/// What an action or a macro gains and spends.
#[derive(Debug, Default, Clone, Copy)]
pub struct ResourceUsage {
    pub quality: i32,
    pub cp: i32,
    /// In units of 5 durability.
    pub durability: i32,
    /// Number of durability-restoring steps.
    pub restoration_steps: i32,
}

impl std::ops::AddAssign for ResourceUsage {
    fn add_assign(&mut self, other: Self) {
        self.quality += other.quality;
        self.cp += other.cp;
        self.durability += other.durability;
        self.restoration_steps += other.restoration_steps;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReducedState {
    pub step_budget: NonZeroU8,
    pub id: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Template {
    /// Compressed unreliable_quality
    pub cuq: u8,
    pub effects: Effects,
}

impl Template {
    pub fn optimize_settings(settings: &mut Settings) {
        // Covered by the restoration step in `transitions`.
        settings.allowed_actions = (settings.allowed_actions)
            .remove(Action::MasterMend)
            .remove(Action::ImmaculateMend)
            .remove(Action::Manipulation)
            .remove(Action::TrainedPerfection);
        // TricksOfTheTrade must be able to restore CP.
        settings.max_cp = 2 * CP;
    }

    pub fn from_state(
        state: SimulationState,
        steps_budget: NonZeroU8,
        settings: &SolverSettings,
    ) -> Self {
        let mut effects = state.effects;

        // The durability that these effects save is credited when a state is looked up.
        effects.set_trained_perfection_available(false);
        effects.set_trained_perfection_active(false);
        effects.set_manipulation(0);
        // Make it so that QuickInnovation can be used an arbitrary amount of times instead of just once.
        effects.set_quick_innovation_available(true);

        // Make the effect of GreatStrides last forever.
        // This decreases the number of unique states as now the effect only has 2 possible states instead of [0,3].
        // This only has a small impact on the quality of the step lower bound.
        if effects.great_strides() != 0 {
            effects.set_great_strides(3);
        }

        // Having more unreliable_quality is never worse, so rounding up is admissible.
        let cuq = (state.unreliable_quality).div_ceil(2 * settings.base_quality()) as u8;

        Self { cuq, effects }.limit_effects(steps_budget)
    }

    pub fn limit_effects(self, steps_budget: NonZeroU8) -> Self {
        let mut effects = self.effects;

        // The remaining Stellar Steady Hand effect is enough to last until the end of the synthesis,
        // so there is no need to ever use Stellar Steady Hand again.
        if effects.stellar_steady_hand() >= steps_budget.get() {
            effects.set_stellar_steady_hand_charges(0);
        }

        // Clamp all effects down to the steps budget to reduce the number of unique states.
        if effects.waste_not() > steps_budget.get() {
            effects.set_waste_not(steps_budget.get());
        }
        if effects.veneration() > steps_budget.get() {
            effects.set_veneration(steps_budget.get());
        }
        if effects.innovation() > steps_budget.get() {
            effects.set_innovation(steps_budget.get());
        }
        if effects.stellar_steady_hand() > steps_budget.get() {
            effects.set_stellar_steady_hand(steps_budget.get());
        }

        Self { effects, ..self }
    }

    pub fn rounding_variants(self) -> impl Iterator<Item = Self> {
        let rounded_down = (self.cuq.checked_sub(1)).map(|cuq| Self { cuq, ..self });
        std::iter::once(self).chain(rounded_down)
    }

    pub fn to_state(self, settings: &SolverSettings) -> SimulationState {
        SimulationState {
            durability: DURABILITY,
            cp: CP,
            progress: 0,
            quality: 0,
            unreliable_quality: u16::from(self.cuq) * (2 * settings.base_quality()),
            effects: self.effects,
        }
    }

    /// Returns the number of steps, the child state, and what was gained and spent.
    pub fn transitions(
        self,
        settings: &SolverSettings,
    ) -> impl Iterator<Item = (u8, SimulationState, ResourceUsage)> {
        let state = self.to_state(settings);
        // Without enough durability the efficiency of Groundwork is halved and the synthesis ends.
        let low_durability_state = SimulationState {
            durability: 10,
            ..state
        };
        let restoration = {
            let child = SimulationState {
                effects: state.effects.with_combo(Combo::None).tick_down(),
                unreliable_quality: if state.effects.adversarial_guard_active() {
                    state.unreliable_quality
                } else {
                    0
                },
                ..state
            };
            let usage = ResourceUsage {
                restoration_steps: 1,
                ..ResourceUsage::default()
            };
            (1, child, usage)
        };
        FULL_SEARCH_ACTIONS
            .into_iter()
            .map(move |action| (state, action))
            .chain([(
                low_durability_state,
                ActionCombo::Single(Action::Groundwork),
            )])
            .filter_map(|(state, action)| {
                let child = use_action_combo(settings, state, action).ok()?;
                let usage = ResourceUsage {
                    quality: i32::from(child.quality),
                    cp: i32::from(state.cp) - i32::from(child.cp),
                    durability: i32::from((state.durability - child.durability).div_ceil(5)),
                    restoration_steps: 0,
                };
                Some((action.steps(), child, usage))
            })
            .chain([restoration])
    }
}
