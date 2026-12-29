mod atomic_flag;
mod min_quality_lut;
mod quality_curve;

pub use atomic_flag::AtomicFlag;
pub use min_quality_lut::MinQualityLut;
pub use quality_curve::{ProgressScale, QualityCurve, QualityCurveBuilder};
use raphael_sim::*;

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
