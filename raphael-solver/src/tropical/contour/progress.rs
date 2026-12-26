//! Two live prefixes reach the first terminal progress on exactly the
//! same suffix step if no possible future progress sum separates them.
use super::*;

pub(super) struct Breakpoints {
    ordinary: Vec<u16>,
    specialist: Vec<u16>,
}

// Exclude the opener and Muscle Memory at lookup. All later progress
// depends only on the action, Veneration and whether Groundwork can
// pay its durability cost. Sample the simulator's gain directly so
// temporary execution guards cannot remove a future increment.
fn record<A: ActionImpl>(
    sim: &Settings,
    durability: u16,
    veneration: u8,
    increments: &mut Vec<usize>,
) {
    let state = SimulationState {
        cp: 0,
        durability,
        progress: 0,
        quality: 0,
        unreliable_quality: 0,
        effects: Effects::new().with_veneration(veneration),
    };
    let gain = usize::from(A::progress_increase(&state, sim));
    if gain != 0 && !increments.contains(&gain) {
        increments.push(gain);
    }
}

fn sample<A: ActionImpl>(sim: &Settings, durability: u16, increments: &mut Vec<usize>) {
    if sim.is_action_allowed::<A>() {
        record::<A>(sim, durability, 0, increments);
        record::<A>(sim, durability, 1, increments);
    }
}

fn ordinary_gains(sim: &Settings) -> Vec<usize> {
    let mut gains = Vec::new();
    sample::<BasicSynthesis>(sim, 100, &mut gains);
    sample::<CarefulSynthesis>(sim, 100, &mut gains);
    sample::<DelicateSynthesis>(sim, 100, &mut gains);
    sample::<PrudentSynthesis>(sim, 100, &mut gains);
    sample::<Groundwork>(sim, 5, &mut gains);
    sample::<Groundwork>(sim, 100, &mut gains);
    if sim.stellar_steady_hand_charges != 0 {
        sample::<RapidSynthesis>(sim, 100, &mut gains);
    }
    gains
}

fn specialist_gains(sim: &Settings) -> Vec<usize> {
    let mut gains = Vec::new();
    sample::<IntensiveSynthesis>(sim, 100, &mut gains);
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
        for g in ordinary_gains(sim) {
            for x in g..sums.len() {
                sums[x] |= sums[x - g];
            }
        }
        let ordinary = representatives(&sums);
        // An Intensive Synthesis can spend the single Heart and Soul.
        // Read from the ordinary row so we can add it at most once.
        let mut larger = sums.clone();
        for g in specialist_gains(sim) {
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
