use std::{cmp::Reverse, collections::BinaryHeap};

use raphael_sim::*;
use rustc_hash::FxHashMap;

use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    utils::ScopedTimer,
};

/// The only way to increase the InnerQuiet effect is to use Quality-increasing actions,
/// which means that all states with InnerQuiet must have some amount of Quality.
#[derive(Debug, Clone, Copy)]
pub struct MinQualityLut {
    lut: [u16; 22],
}

impl MinQualityLut {
    pub fn new(settings: &SolverSettings) -> Self {
        let _timer = ScopedTimer::new("MinQualityLut");
        let mut lut = [u16::MAX; 22];
        let mut min_unreliable_quality = FxHashMap::default();
        let queue_entry = |state: SimulationState| {
            let effects = strip_buffs(state.effects);
            Reverse((state.quality, state.unreliable_quality, effects))
        };
        let initial_state = SimulationState::new(&settings.simulator_settings);
        let mut queue = BinaryHeap::from([queue_entry(initial_state)]);
        // States are visited in order of ascending Quality.
        while let Some(Reverse((quality, unreliable_quality, effects))) = queue.pop() {
            // More `unreliable_quality` never leads to less Quality.
            let min_unreliable_quality = min_unreliable_quality.entry(effects).or_insert(u16::MAX);
            if unreliable_quality >= *min_unreliable_quality {
                continue;
            }
            *min_unreliable_quality = unreliable_quality;

            let min_quality = &mut lut[Self::index(effects)];
            *min_quality = quality.min(*min_quality);

            let state = SimulationState {
                cp: 500,
                durability: 100,
                progress: 0,
                quality,
                unreliable_quality,
                effects,
            };
            let children = FULL_SEARCH_ACTIONS
                .into_iter()
                .filter_map(|action| use_action_combo(settings, state, action).ok())
                .filter(|child| !child.is_final(&settings.simulator_settings));
            queue.extend(children.map(queue_entry));
        }
        Self { lut }
    }

    /// Returns a lower bound on the Quality of all states with the given effects.
    pub fn get(&self, effects: Effects) -> u16 {
        self.lut[Self::index(effects)]
    }

    fn index(effects: Effects) -> usize {
        11 * usize::from(effects.heart_and_soul_available()) + usize::from(effects.inner_quiet())
    }
}

/// Removes effects that cannot lead to less Quality.
fn strip_buffs(effects: Effects) -> Effects {
    effects
        .with_muscle_memory(0)
        .with_veneration(0)
        .with_innovation(0)
        .with_quick_innovation_available(false)
        .with_great_strides(0)
        .with_waste_not(0)
        .with_manipulation(0)
        .with_trained_perfection_active(false)
}

#[cfg(test)]
mod tests {
    use crate::test_utils::*;

    use super::*;

    #[test_case::test_matrix(
        [90, 100],
        [
            REGULAR_ACTIONS,
            WITH_SPECIALIST_ACTIONS,
            ActionMask::none().add(Action::Observe).add(Action::Reflect).add(Action::AdvancedTouch),
            ActionMask::none().add(Action::Observe).add(Action::StellarSteadyHand).add(Action::HastyTouch).add(Action::StandardTouch),
        ],
        [false, true]
    )]
    fn lut_is_lower_bound(job_level: u8, allowed_actions: ActionMask, adversarial: bool) {
        let settings = SolverSettings {
            simulator_settings: Settings {
                max_cp: 500,
                max_durability: 60,
                max_progress: 10000,
                max_quality: 10000,
                base_progress: 100,
                base_quality: 100,
                job_level,
                allowed_actions,
                adversarial,
                backload_progress: false,
                stellar_steady_hand_charges: 1,
            },
            allow_non_max_quality_solutions: true,
        };
        let min_quality_lut = MinQualityLut::new(&settings);
        for state in generate_random_states(settings, 100_000) {
            assert!(
                state.quality >= min_quality_lut.get(state.effects),
                "{state:?}"
            );
        }
    }
}
