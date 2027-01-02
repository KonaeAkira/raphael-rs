use super::*;
use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    tropical::{
        horizon::{MAX_HORIZON, expand::PART},
        layer::{Pending, pruned},
        tests::settings,
    },
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{Action, ActionMask, Settings};

#[test]
fn early_pruning_preserves_each_pending_frontier() {
    let s = settings(&[Action::BasicSynthesis]);
    let mut pending = Pending::new(&MemoryBudget::unlimited());
    // The layer of depth 3 is taken, so the next one has depth 4.
    (0..=3).for_each(|_| drop(pending.advance()));
    let mut late: [Vec<Label>; 3] = Default::default();
    let actions = [
        ActionCombo::Single(Action::BasicTouch),
        ActionCombo::StandardTouch,
        ActionCombo::AdvancedTouch,
    ];
    for ((d, action), late) in (4u8..).zip(actions).zip(&mut late) {
        let make = |cp, quality, slow_steps| Label {
            state: SimulationState {
                cp,
                quality,
                ..SimulationState::new(&s.simulator_settings)
            },
            slow_steps,
            parent: 0,
            action: Some(action),
        };
        *late = vec![make(9, 4, 0), make(10, 4, 0), make(8, 7, d), make(10, 4, 0)];
        for &label in &*late {
            assert!(pending.push(label).is_ok());
        }
    }
    pending.prune(WasteNotRule::MoreIsBetter).unwrap();
    for (d, late) in (4u16..).zip(late) {
        let (depth, layer) = pending.advance().into_depth_and_layer();
        assert_eq!((depth, layer.count()), (d, 2));
        let early: Vec<Label> = layer
            .prune(WasteNotRule::MoreIsBetter, PART)
            .unwrap()
            .into_groups()
            .iter()
            .flatten()
            .flatten()
            .copied()
            .collect();
        // A new prefix dominates both an earlier survivor and its discards.
        let mut x = late[0];
        x.state.cp = 11;
        x.state.quality = 5;
        let [early, late] = [early, late]
            .map(|labels| pruned([labels, vec![x]].concat(), WasteNotRule::MoreIsBetter));
        let keys = |a: &[Label]| {
            a.iter()
                .map(|v| (v.key(), v.state.cp, v.state.quality, v.slow_steps))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&early), keys(&late));
        assert_eq!(early.len(), 2);
    }
}

#[test]
fn cp_sweep_matches_pairwise_dominance() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    for (most_slow, losses) in [0, 1, 8, MAX_HORIZON]
        .into_iter()
        .flat_map(|most_slow| [1, 13].map(|losses| (most_slow, losses)))
    {
        let mut labels: Vec<_> = (0..341usize)
            .map(|i| {
                let mut state = SimulationState::new(&sim);
                state.progress = (i % 3) as u16;
                state.durability = 5 + (i % 2) as u16;
                state.cp = ((i * 11) % 49) as u16;
                state.quality = if i % 67 == 0 {
                    u16::MAX
                } else {
                    ((i * 37) % 79) as u16
                };
                state.unreliable_quality = ((i * 5) % losses).saturating_sub(6) as u16;
                Label {
                    state,
                    slow_steps: (i % (usize::from(most_slow) + 1)) as u8,
                    action: None,
                    parent: i as u32,
                }
            })
            .collect();
        labels.extend_from_within(..79);
        let copies = labels.len();
        labels.extend_from_within(..79);
        for label in &mut labels[copies..] {
            label.state.unreliable_quality += 1;
        }
        let all = labels.clone();
        let labels = pruned(labels, WasteNotRule::MoreIsBetter);
        assert!(labels.is_sorted_by_key(|x| (
            x.key(),
            Reverse(x.state.cp),
            x.slow_steps,
            Reverse(x.state.quality),
            Reverse(x.state.unreliable_quality),
        )));
        for x in all {
            assert!(
                labels
                    .iter()
                    .any(|y| y.dominates(&x, WasteNotRule::MoreIsBetter))
            );
        }
        for (i, x) in labels.iter().enumerate() {
            assert!(
                !labels
                    .iter()
                    .enumerate()
                    .any(|(j, y)| i != j && x.key() == y.key() && y.term().dominates(x.term()))
            );
        }
    }
}

fn random_settings(rng: &mut StdRng) -> Settings {
    let mut allowed_actions = ActionMask::all();
    for _ in 0..rng.random_range(0..6) {
        let removed = [
            Action::BasicTouch,
            Action::CarefulSynthesis,
            Action::PrudentTouch,
            Action::PrudentSynthesis,
            Action::Innovation,
            Action::QuickInnovation,
        ];
        allowed_actions = allowed_actions.remove(*removed.choose(rng).unwrap());
    }
    let job_level = *[10, 50, 66, 82, 88, 96, 100, 100].choose(rng).unwrap();
    Settings {
        max_cp: 500,
        max_durability: *[35, 40, 80].choose(rng).unwrap(),
        max_progress: rng.random_range(100..6000),
        max_quality: 5000,
        base_progress: rng.random_range(1..300),
        base_quality: rng.random_range(1..300),
        job_level,
        allowed_actions,
        adversarial: rng.random(),
        backload_progress: rng.random(),
        stellar_steady_hand_charges: if job_level < 96 { 0 } else { 2 },
    }
}

/// If this holds for two labels then it still holds after any action, or after an action that
/// replaces a prudent one. It is `Label::dominates`, but it also allows Expedience for only the
/// better label if the worse one has no Steady Hand. The worse label cannot use Expedience then,
/// and the better one loses it before the next Steady Hand.
#[test]
fn a_label_still_dominates_after_each_action() {
    let label = |state| Label {
        state,
        slow_steps: 0,
        parent: 0,
        action: None,
    };
    let dominates = |mut better: SimulationState, worse: SimulationState, rule| {
        if worse.effects.stellar_steady_hand() == 0 {
            (better.effects).set_expedience(worse.effects.expedience());
        }
        label(better).dominates(&label(worse), rule)
    };
    let mut rng = StdRng::seed_from_u64(0);
    let (mut replaced, mut finished, mut expedience) = (0, 0, 0);
    let mut checked = [0, 0];
    for _ in 0..1_000_000 {
        let sim = random_settings(&mut rng);
        let settings = SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: false,
        };
        let rule = WasteNotRule::new(&sim);
        let mut better = SimulationState::new(&sim);
        for _ in 0..rng.random_range(0..10) {
            let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
            if let Ok(child) = use_action_combo(&settings, better, action)
                && !child.is_final(&sim)
            {
                better = child;
            }
        }
        better.cp = rng.random_range(0..=sim.max_cp);
        better.durability = rng.random_range(1..=sim.max_durability);
        let mut worse = better;
        worse.durability = rng.random_range(1..=better.durability);
        if rng.random() {
            worse.cp = rng.random_range(0..=better.cp);
            worse.quality = rng.random_range(0..=better.quality);
            if sim.adversarial {
                worse.unreliable_quality = rng.random_range(0..=500);
            }
        }
        let e = better.effects;
        worse.effects = e
            .with_manipulation(rng.random_range(0..=e.manipulation()))
            .with_waste_not(rng.random_range(0..=e.waste_not()))
            .with_great_strides(rng.random_range(0..=e.great_strides()))
            .with_innovation(rng.random_range(0..=e.innovation()))
            .with_stellar_steady_hand(rng.random_range(0..=e.stellar_steady_hand()));
        if worse.effects.stellar_steady_hand() == 0 {
            worse.effects.set_expedience(false);
        }
        if !dominates(better, worse, rule) {
            continue;
        }
        expedience += usize::from(better.effects.expedience() != worse.effects.expedience());
        for action in FULL_SEARCH_ACTIONS {
            let Ok(worse) = use_action_combo(&settings, worse, action) else {
                continue;
            };
            let same = use_action_combo(&settings, better, action).map(|state| (state, action));
            let (better, used) = same.unwrap_or_else(|_| {
                replaced += 1;
                let other = ActionCombo::Single(match action {
                    ActionCombo::Single(Action::PrudentTouch) => Action::BasicTouch,
                    ActionCombo::Single(Action::PrudentSynthesis) => Action::CarefulSynthesis,
                    _ => panic!("{action:?} {better:?} {worse:?}"),
                });
                (use_action_combo(&settings, better, other).unwrap(), other)
            });
            assert!(used.slow_steps() <= action.slow_steps() && used.steps() == action.steps());
            checked[usize::from(rule == WasteNotRule::Equal)] += 1;
            if worse.progress >= sim.max_progress {
                finished += 1;
                assert!(better.progress >= sim.max_progress && better.quality >= worse.quality);
            } else if !worse.is_final(&sim) {
                assert!(!better.is_final(&sim));
                assert!(
                    dominates(better, worse, rule),
                    "{action:?} {better:?} {worse:?}"
                );
            }
        }
    }
    assert!(checked.iter().all(|&count| count > 0));
    assert!(replaced > 0 && finished > 0 && expedience > 0);
}

#[test]
fn prune_returns_an_error_if_it_gets_no_memory() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let label = Label {
        state: SimulationState::new(&sim),
        slow_steps: 0,
        action: None,
        parent: 0,
    };
    let mut pending = Pending::new(&MemoryBudget::unlimited());
    for _ in 0..2 {
        assert!(pending.push(label).is_ok());
    }
    pending.drop_index();
    let pruned = pending.prune(WasteNotRule::MoreIsBetter);
    assert_eq!(pruned, Err(OutOfMemory));
}

/// Another order of the same actions can leave more turns.
#[test]
fn prune_removes_a_label_with_shorter_timers() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let label = |cp, great_strides, veneration| {
        let mut state = SimulationState::new(&sim);
        state.cp = cp;
        state.effects = (state.effects)
            .with_great_strides(great_strides)
            .with_veneration(veneration);
        Label {
            state,
            slow_steps: 0,
            action: None,
            parent: 0,
        }
    };
    let kept = |labels: [Label; 2]| pruned(labels.to_vec(), WasteNotRule::MoreIsBetter).len();
    assert_eq!(kept([label(10, 3, 1), label(10, 2, 1)]), 1);
    assert_eq!(kept([label(10, 3, 1), label(10, 3, 2)]), 2);
    assert_eq!(kept([label(10, 3, 1), label(11, 2, 1)]), 2);

    // `remove_shorter_timers` needs the most memory for each label when its hash table has just
    // doubled. No other label dominates one of these, because those with more CP have less quality.
    for count in [29, 57, 113, 225, 449] {
        let mut labels: Vec<_> = (0..count).map(|cp| label(cp, 3, 1)).collect();
        for label in &mut labels {
            label.state.quality = count - label.state.cp;
        }
        let mut shorter = labels[0];
        shorter.state.effects.set_great_strides(2);
        labels[1] = shorter;
        let kept = pruned(labels, WasteNotRule::MoreIsBetter);
        assert_eq!(kept.len(), usize::from(count) - 1);
    }
}

#[test]
fn prune_removes_exactly_the_dominated_labels() {
    let mut rng = StdRng::seed_from_u64(0);
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let (mut other_cp, mut shorter, mut chains) = (0, 0, 0);
    for round in 0..2_000 {
        let rule = [WasteNotRule::MoreIsBetter, WasteNotRule::Equal][round % 2];
        let mut labels: Vec<Label> = Vec::new();
        for parent in 0..100 {
            let mut state = SimulationState::new(&sim);
            state.cp = rng.random_range(1..3);
            state.durability = rng.random_range(1..4);
            state.effects = (state.effects)
                .with_inner_quiet(rng.random_range(0..2))
                .with_manipulation(rng.random_range(0..3))
                .with_waste_not(rng.random_range(0..3))
                .with_innovation(rng.random_range(0..2))
                .with_great_strides(rng.random_range(0..2))
                .with_quick_innovation_available(rng.random());
            let slow_steps = rng.random_range(0..2);
            if (labels.iter()).all(|x| (x.state, x.slow_steps) != (state, slow_steps)) {
                labels.push(Label {
                    state,
                    slow_steps,
                    action: None,
                    parent,
                });
            }
        }
        let undominated = |labels: &[Label], compared: &dyn Fn(&Label, &Label) -> bool| {
            let dominated = |x: &Label| {
                let others = labels.iter().filter(|y| y.parent != x.parent);
                others
                    .filter(|y| compared(y, x) && y.dominates(x, rule))
                    .count()
            };
            let (kept, removed): (Vec<_>, Vec<_>) = labels.iter().partition(|x| dominated(x) == 0);
            let twice = removed.iter().filter(|x| dominated(x) > 1).count();
            (kept, removed.len(), twice)
        };
        let (expected, removed, _) = undominated(&labels, &|y, x| {
            y.state.effects == x.state.effects && y.state.durability == x.state.durability
        });
        other_cp += removed;
        let (expected, removed, twice) = undominated(&expected, &|y, x| y.term() == x.term());
        shorter += removed;
        chains += twice;
        let parents = |labels: &[Label]| {
            let mut parents: Vec<_> = labels.iter().map(|label| label.parent).collect();
            parents.sort_unstable();
            parents
        };
        assert_eq!(parents(&pruned(labels, rule)), parents(&expected));
    }
    assert!(other_cp > 0 && shorter > 0 && chains > 0);
}

#[test]
fn prune_keeps_a_label_with_more_unreliable_quality() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let labels = [(20, 0), (10, 5)].map(|(cp, unreliable_quality)| {
        let mut state = SimulationState::new(&sim);
        state.cp = cp;
        state.quality = 10;
        state.unreliable_quality = unreliable_quality;
        Label {
            state,
            slow_steps: 0,
            action: None,
            parent: 0,
        }
    });
    assert_eq!(pruned(labels.to_vec(), WasteNotRule::MoreIsBetter).len(), 2);
}
