mod atomic_flag;
#[cfg(not(feature = "tropical"))]
mod pareto_front_builder;

pub use atomic_flag::AtomicFlag;
#[cfg(not(feature = "tropical"))]
pub use pareto_front_builder::{ParetoFrontBuilder, ParetoValue};
use raphael_sim::*;

#[cfg(not(feature = "tropical"))]
use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
};

pub struct ScopedTimer {
    name: &'static str,
    timer: web_time::Instant,
}

impl ScopedTimer {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            timer: web_time::Instant::now(),
        }
    }
}

impl Drop for ScopedTimer {
    fn drop(&mut self) {
        log::info!(
            "Timer \"{}\" elapsed: {} seconds",
            self.name,
            self.timer.elapsed().as_secs_f32()
        );
    }
}

#[cfg(not(feature = "tropical"))]
/// The only way to increase the InnerQuiet effect is to use Quality-increasing actions,
/// which means that all states with InnerQuiet must have some amount of Quality.
/// This function finds a lower-bound on the minimum amount of Quality a state with `n` InnerQuiet can have.
pub fn compute_iq_quality_lut(settings: &SolverSettings) -> [u16; 11] {
    if settings.simulator_settings.adversarial {
        // TODO: implement this for adversarial mode
        return [0; 11];
    }
    if settings
        .simulator_settings
        .is_action_allowed::<HeartAndSoul>()
    {
        // TODO: implement this for heart and soul
        return [0; 11];
    }
    let mut result = [u16::MAX; 11];
    result[0] = 0;
    for iq in 0..10 {
        let state = SimulationState {
            cp: 500,
            durability: 100,
            progress: 0,
            quality: 0,
            unreliable_quality: 0,
            effects: Effects::new()
                .with_special_quality_state(SpecialQualityState::AdversarialGuard)
                .with_inner_quiet(iq),
        };
        for action in FULL_SEARCH_ACTIONS {
            if let Ok(new_state) = use_action_combo(settings, state, action) {
                let new_iq = new_state.effects.inner_quiet();
                if new_iq > iq {
                    let action_quality = new_state.quality;
                    result[usize::from(new_iq)] = std::cmp::min(
                        result[usize::from(new_iq)],
                        result[usize::from(iq)] + action_quality,
                    );
                }
            }
        }
    }
    result
}

/// Returns the maximum additional Progress gained by using action `A` with Muscle Memory.
/// Other Progress-boosting effects need to be taken into account since they may affect rounding.
fn muscle_memory_progress_gain<A: ActionImpl>(state: &SimulationState, settings: &Settings) -> u16 {
    let mut result = 0;
    for veneration in [0, 1] {
        let mut state = *state;
        state.effects.set_veneration(veneration);
        state.effects.set_muscle_memory(0);
        let progress_without_muscle_memory = A::progress_increase(&state, settings);
        state.effects.set_muscle_memory(1);
        let progress_with_muscle_memory = A::progress_increase(&state, settings);
        result = result.max(progress_with_muscle_memory - progress_without_muscle_memory);
    }
    result
}

/// Returns the maximum additional Progress gained by having the Muscle Memory effect.
pub fn maximum_muscle_memory_utilization(settings: &Settings) -> u16 {
    let mut state = SimulationState::new(settings);
    let mut result = 0;
    if settings.is_action_allowed::<BasicSynthesis>() {
        result = result.max(muscle_memory_progress_gain::<BasicSynthesis>(
            &state, settings,
        ));
    }
    if settings.is_action_allowed::<CarefulSynthesis>() {
        result = result.max(muscle_memory_progress_gain::<CarefulSynthesis>(
            &state, settings,
        ));
    }
    if settings.is_action_allowed::<Groundwork>() {
        // Prevent Groundwork efficiency from halving in very-low durability settings.
        state.effects.set_trained_perfection_active(true);
        result = result.max(muscle_memory_progress_gain::<Groundwork>(&state, settings));
    }
    if settings.is_action_allowed::<PrudentSynthesis>() {
        result = result.max(muscle_memory_progress_gain::<PrudentSynthesis>(
            &state, settings,
        ));
    }
    if settings.is_action_allowed::<DelicateSynthesis>() {
        result = result.max(muscle_memory_progress_gain::<DelicateSynthesis>(
            &state, settings,
        ));
    }
    if settings.is_action_allowed::<HeartAndSoul>()
        && settings.is_action_allowed::<IntensiveSynthesis>()
    {
        result = result.max(muscle_memory_progress_gain::<IntensiveSynthesis>(
            &state, settings,
        ));
    }
    if settings.stellar_steady_hand_charges != 0
        && settings.is_action_allowed::<StellarSteadyHand>()
        && settings.is_action_allowed::<RapidSynthesis>()
    {
        result = result.max(muscle_memory_progress_gain::<RapidSynthesis>(
            &state, settings,
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(base_progress: u16) -> Settings {
        Settings {
            max_cp: 500,
            max_durability: 60,
            max_progress: 10000,
            max_quality: 10000,
            base_progress,
            base_quality: 100,
            job_level: 100,
            allowed_actions: ActionMask::regular(),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        }
    }

    #[test]
    fn test_maximum_muscle_memory_utilization() {
        // Groundwork (360% efficiency) is the best action to use Muscle Memory on.
        assert_eq!(maximum_muscle_memory_utilization(&settings(100)), 360);
        // Because of rounding, Muscle Memory is sometimes worth an additional point
        // when other effects such as Veneration are also active:
        // floor(274 * 3.6 * 2.0) - floor(274 * 3.6 * 1.0) = 1972 - 986 = 986
        // floor(274 * 3.6 * 2.5) - floor(274 * 3.6 * 1.5) = 2466 - 1479 = 987
        assert_eq!(maximum_muscle_memory_utilization(&settings(274)), 987);
    }
}
