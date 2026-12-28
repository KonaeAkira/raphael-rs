use crate::{
    SolverSettings,
    actions::{ActionCombo, use_action_combo},
};

use raphael_sim::*;

/// A high enough value to make sure that no action combo fails due to missing durability.
const MAX_DURABILITY: u16 = 100;

/// A reduced state without its CP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Template {
    pub compressed_unreliable_quality: u8,
    pub effects: Effects,
}

impl Template {
    /// Actions that do not cost CP always lead to an earlier group.
    /// The sum of the uses would also ensure this, but larger groups make worse use of the cache.
    pub fn group_id(self) -> [u8; 4] {
        [
            LimitedUse::TrainedPerfection,
            LimitedUse::HeartAndSoul,
            LimitedUse::QuickInnovation,
            LimitedUse::StellarSteadyHand,
        ]
        .map(|limited_use| self.effects.remaining_uses(limited_use))
    }

    /// Rounding can make `compressed_unreliable_quality` too high by one.
    pub fn rounding_variants(self) -> impl Iterator<Item = Self> {
        let rounded_down =
            (self.compressed_unreliable_quality.checked_sub(1)).map(|rounded_down| Self {
                compressed_unreliable_quality: rounded_down,
                ..self
            });
        std::iter::once(self).chain(rounded_down)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReducedState {
    pub cp: u16,
    pub template: Template,
}

impl ReducedState {
    pub fn from_state(
        mut state: SimulationState,
        settings: &SolverSettings,
        durability_cost: u16,
    ) -> Self {
        // Turn all current durability +5 extra durability into CP.
        // The +5 extra durability is to account for the possibility of a 10-durability action being used at the end while at 5 durability, resulting in -5 durability.
        // A final value of -10 durability isn't considered because the last action has to be a Progress-increasing action, and the only Progress action with more than 10 durability cost is Groundwork.
        // However, Groundwork has its efficiency halved when there is not enough durability to cover the full cost, which makes CarefulSynthesis a better option.
        let mut refunded_durability = state.durability.div_ceil(5) + 1;

        // Assume Manipulation effect can be used to its full potential (each tick restores 5 durability).
        refunded_durability += u16::from(state.effects.manipulation());
        state.effects.set_manipulation(0);

        // Assume TrainedPerfection can be used to its full potential (saving 20 durability)
        if state.effects.trained_perfection_active() || state.effects.trained_perfection_available()
        {
            refunded_durability += 4;
            state.effects.set_trained_perfection_active(false);
            state.effects.set_trained_perfection_available(false);
        }

        state.cp = (state.cp + refunded_durability * durability_cost).next_multiple_of(2);
        state.durability = MAX_DURABILITY;
        Self::from_state_inner(&state, settings, durability_cost).unwrap()
    }

    fn from_state_inner(
        state: &SimulationState,
        settings: &SolverSettings,
        durability_cost: u16,
    ) -> Option<Self> {
        let used_durability_cost = (MAX_DURABILITY - state.durability) / 5 * durability_cost;
        let cp = state.cp.checked_sub(used_durability_cost)?;
        let compressed_unreliable_quality = state
            .unreliable_quality
            .div_ceil(2 * settings.base_quality())
            as u8;
        let effects = {
            let great_strides_active = state.effects.great_strides() != 0;
            state
                .effects
                .with_great_strides(if great_strides_active { 3 } else { 0 })
        };
        let template = Template {
            compressed_unreliable_quality,
            effects,
        };
        Some(Self { cp, template })
    }

    fn to_simulation_state(self, settings: &SolverSettings) -> SimulationState {
        SimulationState {
            durability: MAX_DURABILITY,
            cp: self.cp,
            progress: 0,
            quality: 0,
            unreliable_quality: u16::from(self.template.compressed_unreliable_quality)
                * (2 * settings.base_quality()),
            effects: self.template.effects,
        }
    }

    /// Virtual action that does nothing but tick effects.
    pub fn use_virtual_ticker(&self, settings: &SolverSettings, durability_cost: u16) -> Self {
        let mut state = self.to_simulation_state(settings);
        if settings.simulator_settings.adversarial && !state.effects.adversarial_guard_active() {
            state.unreliable_quality = 0;
        }
        state.effects.set_combo(Combo::None);
        state.effects = state.effects.tick_down();
        if state.effects.stellar_steady_hand() == 0 {
            state.effects.set_expedience(false);
        }
        Self::from_state_inner(&state, settings, durability_cost).unwrap()
    }

    /// Does not round the CP of the resulting state.
    pub fn use_action(
        &self,
        action: ActionCombo,
        settings: &SolverSettings,
        durability_cost: u16,
        max_muscle_memory_progress: u16,
    ) -> Option<(Self, u16, u16)> {
        match action {
            ActionCombo::Single(
                Action::MasterMend | Action::ImmaculateMend | Action::Manipulation,
            ) => None,
            _ => {
                let state = self.to_simulation_state(settings);
                match use_action_combo(settings, state, action) {
                    Ok(mut state) => {
                        if state.effects.muscle_memory() != 0 {
                            state.effects.set_muscle_memory(0);
                            state.progress =
                                state.progress.saturating_add(max_muscle_memory_progress);
                        }
                        let solver_state =
                            Self::from_state_inner(&state, settings, durability_cost)?;
                        Some((solver_state, state.progress, state.quality))
                    }
                    Err(_) => None,
                }
            }
        }
    }
}
