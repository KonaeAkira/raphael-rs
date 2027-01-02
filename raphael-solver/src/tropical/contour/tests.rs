use super::expand::{Expansion, ScoreToBeat};
use super::*;
use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
use crate::tropical::{ProgressReporter, layer::pruned};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};

fn input(target: u16) -> SolverSettings {
    SolverSettings {
        simulator_settings: Settings {
            max_cp: 18,
            max_durability: 20,
            max_progress: 100,
            max_quality: target,
            base_progress: 100,
            base_quality: 100,
            job_level: 7,
            allowed_actions: ActionMask::none()
                .add(Action::BasicTouch)
                .add(Action::BasicSynthesis),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        },
        allow_non_max_quality_solutions: false,
    }
}

#[test]
fn consecutive_targets_have_independent_tables() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    for target in [1, 100, 1] {
        let mut context =
            SolveContext::new(input(target), &stop, ProgressReporter::new(&|_| {})).unwrap();
        assert_eq!(
            context
                .quality_with_cp_and_durability(&mut stats)
                .unwrap()
                .root_bound()
                .upper(),
            target
        );
        let allocated = stats.bound_values;
        assert!(allocated > 0);
        let actions = best_at_any_length(&mut context, &mut stats)
            .unwrap()
            .actions;
        assert_eq!(actions, [Action::BasicTouch, Action::BasicSynthesis]);
        // The all-length pass also needs the table. It should already be present.
        assert_eq!(stats.bound_values, allocated);
    }
}

#[test]
fn progress_and_quality_use_different_targets() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let mut settings = input(100);
    settings.simulator_settings.max_progress = 200;
    settings.simulator_settings.max_durability = 30;
    let mut context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let quality_bound = context.quality_with_cp_and_durability(&mut stats).unwrap();
    let root = SimulationState::new(&settings.simulator_settings);
    assert_eq!(quality_bound.upper(root), Some(100));
    assert!(quality_bound.may_reach_max_quality(root));
    assert_eq!(
        best_at_any_length(&mut context, &mut stats)
            .unwrap()
            .actions
            .len(),
        3
    );
}

pub(super) fn synthesis_only() -> SolverSettings {
    let mut s = input(100);
    s.simulator_settings.allowed_actions = ActionMask::none().add(Action::BasicSynthesis);
    s.allow_non_max_quality_solutions = true;
    s
}

#[test]
fn a_craft_that_cannot_finish_is_not_searched() {
    let stop = AtomicFlag::new();
    for target in [0, 100, u16::MAX] {
        // The durability allows two of the three actions that the craft needs. `strips` shows this
        // before the table is filled.
        let mut short = synthesis_only();
        short.simulator_settings.max_progress = 300;
        // The craft needs two actions. The last value of `from_root` allows both, but `of_whole_walk`
        // shows that too little is left for the second one.
        let mut second = crate::tropical::tests::settings(&[Action::PrudentSynthesis]);
        let sim = &mut second.simulator_settings;
        (sim.max_cp, sim.max_durability, sim.max_progress) = (36, 5, 360);
        for mut settings in [short, second] {
            let mut stats = Statistics::default();
            settings.simulator_settings.max_quality = target;
            let mut context =
                SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
            let result = best_at_any_length(&mut context, &mut stats);
            assert_eq!(result.err(), Some(SolverException::NoSolution));
            assert_eq!(stats.expanded_labels, 0);
        }
    }
}

#[test]
fn when_both_words_reach_max_quality_the_faster_one_survives() {
    use Action::*;
    let mut settings = input(300);
    settings.allow_non_max_quality_solutions = true;
    let sim = &mut settings.simulator_settings;
    sim.max_cp = 74;
    sim.max_progress = 120;
    sim.max_durability = 30;
    sim.job_level = 100;
    sim.allowed_actions = ActionMask::regular();
    let sim = &settings.simulator_settings;
    let prefix = |actions: [Action; 3]| {
        let mut state = SimulationState::new(sim);
        let mut duration = 0;
        for a in actions {
            state = use_action_combo(&settings, state, ActionCombo::Single(a)).unwrap();
            duration += u16::from(a.time_cost());
        }
        assert!(!state.is_final(sim));
        let mut word = actions.to_vec();
        word.push(BasicSynthesis);
        let replay = SimulationState::from_macro(sim, &word).unwrap();
        assert!(replay.quality >= sim.max_quality && replay.progress >= sim.max_progress);
        Label::from(LabelFields {
            state,
            duration,
            upper: sim.max_quality,
            parent: 0,
            action: Some(ActionCombo::Single(actions[2])),
        })
    };
    let x = prefix([Reflect, Observe, ByregotsBlessing]);
    let y = prefix([GreatStrides, BasicTouch, ByregotsBlessing]);
    assert_eq!(x.key(), y.key());
    assert!(x.quality > y.quality && x.duration > y.duration);
    let stop = AtomicFlag::new();
    let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let root_bound = context
        .quality_with_cp_and_durability(&mut Statistics::default())
        .unwrap()
        .root_bound();
    assert_eq!((x.quality, x.duration), (468, 9));
    assert_eq!((y.quality, y.duration), (332, 8));
    let labels = pruned(vec![x, y], root_bound);
    assert!(labels.iter().any(|e| e.duration == y.duration));
}

#[test]
fn interrupted_queries_never_report_an_infeasible_threshold() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let cancel = |_| stop.set();
    let mut context = SolveContext::new(input(100), &stop, ProgressReporter::new(&cancel)).unwrap();
    assert!(matches!(
        best_at_any_length(&mut context, &mut stats),
        Err(SolverException::Interrupted)
    ));
}

#[test]
fn expansion_matches_the_simulator() {
    check_expansion(false);
    check_expansion(true);
}

fn check_expansion(adversarial: bool) {
    let mut rng = StdRng::seed_from_u64(0);
    let sim = Settings {
        max_cp: 200,
        max_durability: 38,
        max_progress: 2000,
        max_quality: 6000,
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
        allow_non_max_quality_solutions: true,
    };
    let stop = AtomicFlag::new();
    let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut stats = Statistics::default();
    let breakpoints = Breakpoints::new(*context.settings());
    let quality_bound = context.quality_with_cp_and_durability(&mut stats).unwrap();
    assert!(quality_bound.has_table());
    let (mut kept, mut finished, mut possible) = (0, 0, 0);
    for _ in 0..300 {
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
            labels.extend((0..rng.random_range(1..40)).map(|_| {
                let state = SimulationState {
                    cp: rng.random_range(0..=sim.max_cp),
                    durability: rng.random_range(1..=sim.max_durability),
                    progress: rng.random_range(0..sim.max_progress),
                    quality: rng.random_range(0..=sim.max_quality * 5 / 4),
                    unreliable_quality: if adversarial && rng.random() {
                        rng.random_range(0..500)
                    } else {
                        0
                    },
                    ..state
                };
                let upper = rng.random_range(0..=sim.max_quality);
                Label::from(LabelFields {
                    state,
                    duration: 0,
                    upper,
                    parent: 0,
                    action: None,
                })
            }));
        }
        let quality = rng.random_range(0..=sim.max_quality);
        // Many states have the same upper bound as the target.
        let quality = *[quality, sim.max_quality].choose(&mut rng).unwrap();
        let (depth, best_steps) = (10, rng.random_range(10..14));
        let best = Solution {
            score: Score {
                quality,
                steps: best_steps,
                duration: 0,
            },
            actions: Vec::new(),
        };
        let score_to_beat = ScoreToBeat::new(Some(&best), 0, sim.max_quality);
        let expansion = Expansion::new(
            *context.settings(),
            &breakpoints,
            quality_bound,
            depth,
            score_to_beat,
        );
        let mut expected = Vec::new();
        for (parent, label) in labels.iter().enumerate() {
            for action in FULL_SEARCH_ACTIONS {
                let Ok(mut state) = use_action_combo(&settings, label.state(), action) else {
                    continue;
                };
                let finishes = state.progress >= sim.max_progress;
                let upper = if finishes {
                    state.quality.min(sim.max_quality)
                } else if let Some(upper) = quality_bound.upper(state)
                    && !state.is_final(&sim)
                {
                    label.upper.min(upper as u16)
                } else {
                    continue;
                };
                let repeats = upper == quality && depth + u16::from(action.steps()) >= best_steps;
                if upper >= quality && (finishes || !repeats) {
                    if !finishes {
                        state.progress = breakpoints.round_down(state);
                    }
                    finished += usize::from(finishes);
                    expected.push((state, parent as u32, action, upper));
                }
            }
        }
        let mut trace = Trace::new(&MemoryBudget::unlimited());
        let recorded = trace.record(&labels, Label::entry).unwrap();
        let result = expansion.block(std::slice::from_ref(&recorded)).unwrap();
        let result: Vec<_> = (result.concat().iter())
            .map(|v| (v.state(), v.parent, v.action.unwrap(), v.upper))
            .collect();
        assert_eq!(result, expected);
        kept += result.len();
        possible += labels.len() * FULL_SEARCH_ACTIONS.len();
    }
    assert!(finished > 100, "{finished} finished");
    assert!(
        kept > possible / 20 && kept < possible / 2,
        "{kept} of {possible}"
    );
}

#[test]
fn equal_labels_keep_the_lower_upper_bound() {
    let state = SimulationState::new(&input(100).simulator_settings);
    let label = |upper, parent| {
        Label::from(LabelFields {
            state,
            duration: 0,
            upper,
            parent,
            action: None,
        })
    };
    for labels in [
        vec![label(9, 0), label(5, 1)],
        vec![label(5, 0), label(9, 1)],
        vec![label(5, 1), label(9, 0)],
    ] {
        let labels = pruned(labels, RootBound::without_table(10));
        assert_eq!(labels.iter().map(|x| x.upper).collect::<Vec<_>>(), [5]);
    }
}
