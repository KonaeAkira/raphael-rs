use crate::actions::*;
use crate::effects::*;
use crate::{Condition, Settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SimulationState {
    pub cp: u16,
    pub durability: u16,
    pub progress: u16,
    pub quality: u16,            // previous unguarded action = Poor
    pub unreliable_quality: u16, // previous unguarded action = Normal, diff with quality
    pub effects: Effects,
}

impl SimulationState {
    pub fn new(settings: &Settings) -> Self {
        Self {
            cp: settings.max_cp,
            durability: settings.max_durability,
            progress: 0,
            quality: 0,
            unreliable_quality: 0,
            effects: Effects::initial(settings),
        }
    }

    pub fn from_macro(settings: &Settings, actions: &[Action]) -> Result<Self, ActionError> {
        let mut state = Self::new(settings);
        for action in actions {
            state = state.use_action(*action, Condition::Normal, settings)?;
        }
        Ok(state)
    }

    pub fn from_macro_continue_on_error(
        settings: &Settings,
        actions: &[Action],
    ) -> (Self, Vec<Result<(), ActionError>>) {
        let mut state = Self::new(settings);
        let mut errors = Vec::new();
        for action in actions {
            state = match state.use_action(*action, Condition::Normal, settings) {
                Ok(new_state) => {
                    errors.push(Ok(()));
                    new_state
                }
                Err(err) => {
                    errors.push(Err(err));
                    state
                }
            };
        }
        (state, errors)
    }

    pub fn is_final(&self, settings: &Settings) -> bool {
        self.durability == 0 || self.progress >= settings.max_progress
    }

    fn check_common_preconditions<A: ActionImpl>(
        &self,
        settings: &Settings,
        condition: Condition,
    ) -> Result<(), ActionError> {
        if settings.job_level < A::LEVEL_REQUIREMENT {
            Err(ActionError::InsufficientLevels)
        } else if !settings.allowed_actions.has_mask(A::ACTION_MASK) {
            Err(ActionError::Disabled)
        } else if self.is_final(settings) {
            Err(ActionError::StateIsFinal)
        } else if A::cp_cost(self, settings, condition) > self.cp {
            Err(ActionError::InsufficientCP)
        } else {
            Ok(())
        }
    }

    pub fn use_action_impl<A: ActionImpl>(
        &self,
        settings: &Settings,
        condition: Condition,
    ) -> Result<Self, ActionError> {
        self.check_common_preconditions::<A>(settings, condition)?;

        let mut state = *self;

        if let Some(limited_use) = A::ACTION.limited_use() {
            state.effects = state
                .effects
                .spend(limited_use)
                .ok_or(ActionError::NoRemainingUses)?;
        }

        // Keep this after the `limited_use()` check. Quick Innovation has a precondition
        // we'd otherwise check even when it has no remaining uses.
        A::precondition(self, settings, condition)?;

        if A::base_durability_cost(&state, settings) != 0 {
            state.durability = state
                .durability
                .saturating_sub(A::durability_cost(self, settings, condition));
        }

        state.cp -= A::cp_cost(self, settings, condition);

        let quality_increase = A::quality_increase(self, settings, condition);
        if settings.adversarial {
            let guard_active = state.effects.adversarial_guard_active();
            if quality_increase != 0 {
                if guard_active {
                    state.quality = state.quality.saturating_add(quality_increase);
                    state.unreliable_quality = 0;
                } else {
                    let adversarial_quality_increase =
                        A::quality_increase(self, settings, Condition::Poor);
                    let quality_diff = quality_increase - adversarial_quality_increase;
                    state.quality = state
                        .quality
                        .saturating_add(adversarial_quality_increase)
                        .saturating_add(std::cmp::min(state.unreliable_quality, quality_diff));
                    state.unreliable_quality =
                        quality_diff.saturating_sub(state.unreliable_quality);
                }
            } else if A::INCREASES_STEP_COUNT && !guard_active {
                state.unreliable_quality = 0;
            }
        } else {
            state.quality = state.quality.saturating_add(quality_increase);
        }
        if quality_increase != 0 && settings.job_level >= 11 {
            state
                .effects
                .set_inner_quiet(std::cmp::min(10, state.effects.inner_quiet() + 1));
        }

        let progress_increase = A::progress_increase(self, settings);
        state.progress = state.progress.saturating_add(progress_increase);

        if state.is_final(settings) {
            return Ok(state);
        }

        let is_synthesis_begin = state.effects.combo() == Combo::SynthesisBegin;
        state.effects =
            Effects::from_bits(state.effects.into_bits() & A::EFFECT_RESET_MASK.into_bits());
        if !A::INCREASES_STEP_COUNT && is_synthesis_begin {
            // SynthesisBegin is implemented as a combo but it is in reality not a combo.
            // Actions that require the SynthesisBegin "combo" actually check the step count,
            // which does not increase when using actions such as QuickInnovation.
            state.effects.set_combo(Combo::SynthesisBegin);
        }

        if A::INCREASES_STEP_COUNT {
            if state.effects.manipulation() != 0 {
                state.durability =
                    std::cmp::min(settings.max_durability, state.durability.saturating_add(5));
            }
            state.effects = state.effects.tick_down();
        }

        A::transform(&mut state, settings, condition);

        state.effects =
            Effects::from_bits(state.effects.into_bits() | A::EFFECT_SET_MASK.into_bits());

        if progress_increase != 0 && settings.backload_progress {
            state.effects = state
                .effects
                .strip_quality_effects()
                .with_special_quality_state(SpecialQualityState::Forbidden);
            state.unreliable_quality = 0;
        } else if settings.adversarial && quality_increase != 0 {
            state
                .effects
                .set_special_quality_state(SpecialQualityState::AdversarialGuard);
        }

        Ok(state)
    }

    pub fn use_action(
        &self,
        action: Action,
        condition: Condition,
        settings: &Settings,
    ) -> Result<Self, ActionError> {
        match action {
            Action::BasicSynthesis => self.use_action_impl::<BasicSynthesis>(settings, condition),
            Action::BasicTouch => self.use_action_impl::<BasicTouch>(settings, condition),
            Action::MasterMend => self.use_action_impl::<MasterMend>(settings, condition),
            Action::Observe => self.use_action_impl::<Observe>(settings, condition),
            Action::TricksOfTheTrade => {
                self.use_action_impl::<TricksOfTheTrade>(settings, condition)
            }
            Action::WasteNot => self.use_action_impl::<WasteNot>(settings, condition),
            Action::Veneration => self.use_action_impl::<Veneration>(settings, condition),
            Action::StandardTouch => self.use_action_impl::<StandardTouch>(settings, condition),
            Action::GreatStrides => self.use_action_impl::<GreatStrides>(settings, condition),
            Action::Innovation => self.use_action_impl::<Innovation>(settings, condition),
            Action::WasteNot2 => self.use_action_impl::<WasteNot2>(settings, condition),
            Action::ByregotsBlessing => {
                self.use_action_impl::<ByregotsBlessing>(settings, condition)
            }
            Action::PreciseTouch => self.use_action_impl::<PreciseTouch>(settings, condition),
            Action::MuscleMemory => self.use_action_impl::<MuscleMemory>(settings, condition),
            Action::CarefulSynthesis => {
                self.use_action_impl::<CarefulSynthesis>(settings, condition)
            }
            Action::Manipulation => self.use_action_impl::<Manipulation>(settings, condition),
            Action::PrudentTouch => self.use_action_impl::<PrudentTouch>(settings, condition),
            Action::AdvancedTouch => self.use_action_impl::<AdvancedTouch>(settings, condition),
            Action::Reflect => self.use_action_impl::<Reflect>(settings, condition),
            Action::PreparatoryTouch => {
                self.use_action_impl::<PreparatoryTouch>(settings, condition)
            }
            Action::Groundwork => self.use_action_impl::<Groundwork>(settings, condition),
            Action::DelicateSynthesis => {
                self.use_action_impl::<DelicateSynthesis>(settings, condition)
            }
            Action::IntensiveSynthesis => {
                self.use_action_impl::<IntensiveSynthesis>(settings, condition)
            }
            Action::TrainedEye => self.use_action_impl::<TrainedEye>(settings, condition),
            Action::HeartAndSoul => self.use_action_impl::<HeartAndSoul>(settings, condition),
            Action::PrudentSynthesis => {
                self.use_action_impl::<PrudentSynthesis>(settings, condition)
            }
            Action::TrainedFinesse => self.use_action_impl::<TrainedFinesse>(settings, condition),
            Action::RefinedTouch => self.use_action_impl::<RefinedTouch>(settings, condition),
            Action::QuickInnovation => self.use_action_impl::<QuickInnovation>(settings, condition),
            Action::ImmaculateMend => self.use_action_impl::<ImmaculateMend>(settings, condition),
            Action::TrainedPerfection => {
                self.use_action_impl::<TrainedPerfection>(settings, condition)
            }
            Action::StellarSteadyHand => {
                self.use_action_impl::<StellarSteadyHand>(settings, condition)
            }
            Action::RapidSynthesis => self.use_action_impl::<RapidSynthesis>(settings, condition),
            Action::HastyTouch => self.use_action_impl::<HastyTouch>(settings, condition),
            Action::DaringTouch => self.use_action_impl::<DaringTouch>(settings, condition),
        }
    }
}
