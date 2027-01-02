//! Two live prefixes reach the first terminal progress on exactly the
//! same suffix step if no possible future progress sum separates them.
use super::*;
use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};

pub(super) struct Breakpoints {
    ordinary: Vec<u16>,
    specialist: Vec<u16>,
}

fn gains_without_muscle_memory(
    settings: CheckedSettings,
    heart_and_soul_available: bool,
) -> Vec<usize> {
    let mut settings = *settings;
    let sim = &mut settings.simulator_settings;
    sim.max_progress = u16::MAX;
    let effects = Effects::initial(sim)
        .with_combo(Combo::None)
        .with_heart_and_soul_available(heart_and_soul_available)
        .with_stellar_steady_hand(u8::from(sim.stellar_steady_hand_charges != 0));
    let mut gains = Vec::new();
    for combo in FULL_SEARCH_ACTIONS {
        for (durability, veneration) in [(5, 0), (5, 1), (100, 0), (100, 1)] {
            let state = SimulationState {
                cp: u16::MAX,
                durability,
                progress: 0,
                quality: 0,
                unreliable_quality: 0,
                effects: effects.with_veneration(veneration),
            };
            if let Ok(child) = use_action_combo(&settings, state, combo) {
                let gain = usize::from(child.progress);
                if gain != 0 && !gains.contains(&gain) {
                    gains.push(gain);
                }
            }
        }
    }
    gains
}

fn representatives(sums: &[bool]) -> Vec<u16> {
    let mut ids = Vec::with_capacity(sums.len());
    let mut first = 0;
    for p in 0..sums.len() {
        // At p, the test p + delta >= target changes exactly when
        // target - p is one of the represented future sums.
        if p > 0 && sums[sums.len() - p] {
            first = p as u16;
        }
        ids.push(first);
    }
    ids
}

impl Breakpoints {
    pub(super) fn new(settings: CheckedSettings) -> Self {
        let sim = &settings.simulator_settings;
        let mut sums = vec![false; usize::from(sim.max_progress)];
        sums[0] = true;
        for g in gains_without_muscle_memory(settings, false) {
            for x in g..sums.len() {
                sums[x] |= sums[x - g];
            }
        }
        let ordinary = representatives(&sums);
        // An Intensive Synthesis can spend the single Heart and Soul.
        // Read from the ordinary row so we can add it at most once.
        let mut larger = sums.clone();
        for g in gains_without_muscle_memory(settings, true) {
            for x in g..sums.len() {
                larger[x] |= sums[x - g];
            }
        }
        Self {
            ordinary,
            specialist: representatives(&larger),
        }
    }
    pub(super) fn round_down(&self, s: SimulationState) -> u16 {
        if s.effects.combo() == Combo::SynthesisBegin
            || s.effects.muscle_memory() != 0
            || s.effects.heart_and_soul_active()
        {
            return s.progress;
        }
        let ids = if s.effects.heart_and_soul_available() {
            &self.specialist
        } else {
            &self.ordinary
        };
        ids[usize::from(s.progress)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains_are_those_of_the_simulator() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[
            BasicSynthesis,
            DelicateSynthesis,
            Groundwork,
            HeartAndSoul,
            IntensiveSynthesis,
            RapidSynthesis,
            StellarSteadyHand,
        ]);
        settings.simulator_settings.base_progress = 100;
        settings.simulator_settings.stellar_steady_hand_charges = 1;
        let settings = CheckedSettings::new(settings).unwrap();
        let sorted = |heart_and_soul_available| {
            let mut gains = gains_without_muscle_memory(settings, heart_and_soul_available);
            gains.sort_unstable();
            gains
        };
        assert_eq!(sorted(false), [120, 150, 180, 225, 270, 360, 500, 540, 750]);
        assert_eq!(
            sorted(true),
            [120, 150, 180, 225, 270, 360, 400, 500, 540, 600, 750]
        );
    }
}
