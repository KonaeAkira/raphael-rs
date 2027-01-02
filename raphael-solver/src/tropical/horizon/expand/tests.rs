use super::*;
use crate::{
    AtomicFlag, SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    tropical::{
        CraftSettings, Statistics,
        horizon::{
            reward_in_steps::{Requirement, RewardInSteps},
            settings::WasteNotRule,
        },
        layer::{QueuedLayer, pruned},
        tests::settings,
        trace::Trace,
    },
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{Action, ActionMask, Settings};

#[test]
fn parts_keep_the_labels_that_one_prune_keeps() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    // The first count fits in one part. The second needs several.
    for count in [1000, 4 * PART as u32] {
        let mut labels = Vec::new();
        for i in 0..count {
            let mut state = SimulationState::new(&sim);
            state.progress = (i % 977) as u16;
            state.effects.set_inner_quiet((i % 11) as u8);
            state.cp = (i.wrapping_mul(2_654_435_761) >> 20) as u16;
            state.quality = (i.wrapping_mul(1_640_531_527) >> 20) as u16;
            let label = Label {
                state,
                slow_steps: (i % 7) as u8,
                parent: i,
                action: None,
            };
            labels.push(label);
        }
        let (_, layer) = QueuedLayer::new(10, labels.iter().copied()).into_depth_and_layer();
        assert_eq!(layer.count(), labels.len());
        let whole = pruned(labels, WasteNotRule::MoreIsBetter);
        let parts = layer.prune(WasteNotRule::MoreIsBetter, PART).unwrap();
        let parts = into_parts(parts, &MemoryBudget::unlimited()).unwrap();
        assert_eq!(parts.len() == 1, count == 1000);
        assert!(parts.iter().all(|part| part.len() <= PART));
        let sorted = |labels: &[Label]| {
            let mut parents: Vec<_> = labels.iter().map(|label| label.parent).collect();
            parents.sort_unstable();
            parents
        };
        let joined: Vec<Label> = parts.iter().flatten().copied().collect();
        assert_eq!(sorted(&joined), sorted(&whole));
    }
}

#[test]
fn expansion_matches_the_simulator() {
    let mut rng = StdRng::seed_from_u64(0);
    for (requirement, max_progress, max_quality, adversarial) in [
        (Requirement::Progress, 2000, 5000, false),
        (Requirement::Quality, 6000, 1500, false),
        (Requirement::Progress, 2000, 5000, true),
        (Requirement::Quality, 6000, 1500, true),
    ] {
        let sim = Settings {
            max_cp: 400,
            max_durability: 40,
            max_progress,
            max_quality,
            base_progress: 200,
            base_quality: 200,
            job_level: 100,
            allowed_actions: ActionMask::all(),
            adversarial,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        };
        let settings = SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: false,
        };
        let stop = AtomicFlag::new();
        let settings = HorizonSettings::new(CraftSettings::new(settings).unwrap());
        let mut stats = Statistics::default();
        let mut bound =
            RewardInSteps::without_contour(settings, requirement, &stop, &mut stats).unwrap();
        let mut layers = bound
            .prepare(11.try_into().unwrap(), &stop, &mut stats)
            .unwrap();
        let (mut kept, mut finished, mut possible, mut fewer) = (0, 0, 0, 0);
        for remaining in (1..=11u8).rev() {
            let bound = layers.next_layer(0).unwrap();
            for _ in 0..20 {
                let mut labels = Vec::new();
                for _ in 0..3 {
                    let mut state = SimulationState::new(&sim);
                    for _ in 0..rng.random_range(0..12) {
                        let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
                        if let Ok(child) = use_action_combo(&settings, state, action)
                            && !child.is_final(&sim)
                        {
                            state = child;
                        }
                    }
                    labels.extend((0..rng.random_range(1..=CHUNK / 3)).map(|_| Label {
                        state: SimulationState {
                            cp: rng.random_range(0..=sim.max_cp),
                            durability: rng.random_range(1..=sim.max_durability),
                            progress: rng.random_range(0..max_progress),
                            quality: rng.random_range(0..=max_quality * 5 / 4),
                            unreliable_quality: if adversarial && rng.random() {
                                rng.random_range(0..500)
                            } else {
                                0
                            },
                            ..state
                        },
                        slow_steps: 3,
                        parent: 0,
                        action: None,
                    }));
                }
                let expansion = Expansion {
                    settings,
                    bound,
                    quality_bound: None,
                    progress_bound: None,
                };
                let mut expected = Vec::new();
                for (i, label) in labels.iter().enumerate() {
                    for action in FULL_SEARCH_ACTIONS {
                        let Some(after) = bound.after(action.steps().try_into().unwrap()) else {
                            continue;
                        };
                        let is_last = action.steps() == remaining;
                        assert_eq!(matches!(after, Child::Last), is_last);
                        let Ok(state) = use_action_combo(&settings, label.state, action) else {
                            continue;
                        };
                        let allowed = match after {
                            Child::Last => {
                                state.progress >= max_progress && state.quality >= max_quality
                            }
                            Child::Unfinished(_) if state.is_final(&sim) => false,
                            Child::Unfinished(bound) => bound.allows(state),
                        };
                        if allowed {
                            finished += usize::from(is_last);
                            let slow_steps = label.slow_steps + action.slow_steps();
                            expected.push((state, slow_steps, i as u32, action));
                        }
                    }
                }
                let allowed = |steps_fewer: u8| {
                    let allows = |label: &&Label| {
                        matches!(bound.after(steps_fewer.try_into().unwrap()),
                            Some(Child::Unfinished(bound)) if bound.allows(label.state))
                    };
                    labels.iter().filter(allows).count()
                };
                let counts = expansion.count(&labels);
                assert_eq!(counts.expanded, labels.len());
                assert_eq!([counts.one_fewer, counts.two_fewer], [1, 2].map(allowed));
                fewer += usize::from(counts.two_fewer < counts.one_fewer);
                let mut trace = Trace::new(&MemoryBudget::unlimited());
                let recorded = trace.record(&labels, Label::entry).unwrap();
                let result: Vec<_> = (expansion.expand(&recorded).unwrap().iter())
                    .map(|v| (v.state, v.slow_steps, v.parent, v.action.unwrap()))
                    .collect();
                assert_eq!(result, expected, "{requirement:?}, {remaining} steps left");
                kept += result.len();
                possible += labels.len() * FULL_SEARCH_ACTIONS.len();
            }
        }
        assert!(finished > 50, "{finished} finished");
        assert!(fewer > 20, "{fewer}");
        assert!(
            kept > possible / 20 && kept < possible / 2,
            "{kept} of {possible}"
        );
    }
}
