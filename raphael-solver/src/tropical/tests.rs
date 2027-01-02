use super::*;
use raphael_sim::{ActionMask, Condition, Settings, SimulationState, SpecialQualityState};
use std::cell::{Cell, RefCell};

pub(super) fn settings(actions: &[Action]) -> SolverSettings {
    SolverSettings {
        simulator_settings: Settings {
            max_cp: 165,
            max_durability: 40,
            max_progress: 360,
            max_quality: 120,
            base_progress: 101,
            base_quality: 100,
            job_level: 100,
            allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        },
        allow_non_max_quality_solutions: true,
    }
}

#[test]
fn callback_and_cancellation_use_the_real_layers() {
    use Action::*;
    let s = settings(&[
        Groundwork,
        BasicSynthesis,
        BasicTouch,
        StandardTouch,
        GreatStrides,
        Innovation,
    ]);
    let stop = AtomicFlag::new();
    let current = Cell::new(0);
    let answers = RefCell::new(Vec::new());
    let mut solver = TropicalSolver::new(
        s,
        Box::new(|a| answers.borrow_mut().push(a.to_vec())),
        Box::new(|n| {
            assert!(n >= current.get());
            current.set(n);
        }),
        stop.clone(),
    );
    let result = solver.solve().unwrap();
    assert_eq!(answers.borrow().as_slice(), &[result]);
    assert_eq!(current.get(), solver.runtime_stats().expanded_labels);
    assert!(current.get() > 0);
    stop.set();
    assert_eq!(solver.solve(), Err(SolverException::Interrupted));
    assert_eq!(answers.borrow().len(), 1);
    stop.clear();
    let mut solver = TropicalSolver::new(
        s,
        Box::new(|_| panic!("no provisional solutions")),
        Box::new(|_| stop.set()),
        stop.clone(),
    );
    assert_eq!(solver.solve(), Err(SolverException::Interrupted));
}

#[test]
fn cold_handoff_allows_a_legal_partial_result_only_when_requested() {
    let mut s = settings(&[Action::BasicSynthesis]);
    s.simulator_settings.max_progress = 100;
    let stop = AtomicFlag::new();
    let mut context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut stats = Statistics::default();
    assert!(matches!(
        horizon::shortest_at_max_quality(&context, &mut stats),
        Ok(horizon::HorizonResult::Handoff)
    ));
    assert!(context.cached_quality_bound().is_none());
    let winner = contour::best_at_any_length(&mut context, &mut stats).unwrap();
    assert!(context.cached_quality_bound().is_some());
    let answers = RefCell::new(Vec::new());
    let mut solver = TropicalSolver::new(
        s,
        Box::new(|a| answers.borrow_mut().push(a.to_vec())),
        Box::new(|_| {}),
        stop.clone(),
    );
    let actions = solver.solve().unwrap();
    assert_eq!(answers.borrow().as_slice(), &[winner.actions]);
    assert_eq!(solver.runtime_stats().bound_values, stats.bound_values);
    let end = SimulationState::from_macro(&s.simulator_settings, &actions).unwrap();
    assert!(end.progress >= s.max_progress() && end.quality == 0);
    assert_eq!(actions.len(), 1);
    s.allow_non_max_quality_solutions = false;
    let mut solver = TropicalSolver::new(
        s,
        Box::new(|_| panic!("no solution callback")),
        Box::new(|_| {}),
        stop,
    );
    assert_eq!(solver.solve(), Err(SolverException::NoSolution));
}

#[test]
fn a_bound_that_ran_out_of_memory_is_built_again() {
    let s = settings(&[Action::BasicSynthesis]);
    let stop = AtomicFlag::new();
    let context = || SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut stats = Statistics::default();
    let mut too_large = context().without_table();
    let reference = contour::best_at_any_length(&mut too_large, &mut stats).unwrap();
    assert!(!too_large.cached_quality_bound().unwrap().has_table());
    let planned = context().without_memory();
    let built = context().without_memory();
    assert!(
        built
            .quality_with_cp_and_durability(&mut stats)
            .unwrap()
            .ran_out_of_memory()
    );
    for mut context in [planned, built] {
        let winner = contour::best_at_any_length(&mut context, &mut stats).unwrap();
        assert_eq!(winner.actions, reference.actions);
        assert!(context.cached_quality_bound().unwrap().has_table());
    }
}

#[test]
fn warm_handoff_reuses_the_bound_but_starts_from_the_root() {
    // Two Basic Syntheses are required, leaving durability for two touches.
    let mut s = settings(&[Action::BasicTouch, Action::BasicSynthesis]);
    s.simulator_settings.job_level = 5;
    s.simulator_settings.max_cp = 194;
    s.simulator_settings.base_progress = 9;
    s.simulator_settings.base_quality = 48;
    s.simulator_settings.max_progress = 16;
    let stop = AtomicFlag::new();
    let mut context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut stats = Statistics::default();
    assert!(matches!(
        horizon::shortest_at_max_quality(&context, &mut stats),
        Ok(horizon::HorizonResult::Handoff)
    ));
    assert!(context.cached_quality_bound().is_some());
    let built = stats.bound_values;

    let mut fresh = Statistics::default();
    let mut fresh_context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let cold = contour::best_at_any_length(&mut fresh_context, &mut fresh).unwrap();
    assert!(fresh.bound_values > 0);
    let expanded = stats.expanded_labels;
    let generated = stats.generated_labels;
    let warm = contour::best_at_any_length(&mut context, &mut stats).unwrap();
    assert_eq!(stats.expanded_labels, expanded + fresh.expanded_labels);
    assert_eq!(stats.generated_labels, generated + fresh.generated_labels);
    assert_eq!(stats.bound_values, built);

    let mut solver = TropicalSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), stop.clone());
    let dispatched = solver.solve().unwrap();
    assert_eq!(solver.runtime_stats().bound_values, built);
    let runtime = solver.runtime_stats();
    assert_eq!(runtime.expanded_labels, stats.expanded_labels);
    assert_eq!(runtime.generated_labels, stats.generated_labels);
    for actions in [cold.actions, warm.actions, dispatched] {
        let end = SimulationState::from_macro(&s.simulator_settings, &actions).unwrap();
        assert!(end.progress >= s.max_progress());
        assert_eq!(end.quality, 96);
        assert_eq!(actions.len(), 4);
        assert_eq!(actions.iter().map(|a| a.time_cost()).sum::<u8>(), 12);
    }
}

#[test]
fn unsupported_settings_decline_before_any_tables_are_written() {
    let base = settings(&[Action::BasicSynthesis]);
    type Change = fn(&mut Settings);
    let cases: [(&str, Change); 7] = [
        ("needs progress", |s| s.max_progress = 0),
        ("job level", |s| s.job_level = 0),
        ("job level", |s| s.job_level = 101),
        ("base progress", |s| s.base_progress = 0),
        ("base quality", |s| s.base_quality = 0),
        ("base quality", |s| s.base_quality = 14_317),
        ("durability", |s| s.max_durability = 0),
    ];
    for (name, change) in cases {
        let mut s = base;
        change(&mut s.simulator_settings);
        let mut solver = TropicalSolver::new(
            s,
            Box::new(|_| panic!("no solution callback")),
            Box::new(|_| {}),
            AtomicFlag::new(),
        );
        let Err(SolverException::UnsupportedSettings(message)) = solver.solve() else {
            panic!("{name}: settings were accepted");
        };
        assert!(message.contains(name), "{name}: {message}");
        assert_eq!(solver.runtime_stats().bound_values, 0, "{name}");
    }
}

// Dominance in both searches relies on this. The gaps cover values below, at and above
// the loss from Poor of each touch.
#[test]
fn greater_worst_cases_stay_greater_after_every_suffix() {
    use Action::*;
    let actions = [
        BasicTouch,
        PreparatoryTouch,
        Observe,
        GreatStrides,
        HeartAndSoul,
    ];
    let mut s = settings(&actions);
    s.simulator_settings.adversarial = true;
    s.simulator_settings.max_quality = 20_000;
    s.simulator_settings.job_level = 100;
    let sim = &s.simulator_settings;
    let states: Vec<_> = (0..200u16)
        .map(|i| {
            let mut state = SimulationState::new(sim);
            state.cp = 500;
            state.durability = 80;
            state.quality = 1000 + 10 * (i % 20);
            state.unreliable_quality = 15 * (i / 20);
            state
        })
        .collect();
    let mut crossed = 0;
    for guard in [
        SpecialQualityState::Normal,
        SpecialQualityState::AdversarialGuard,
    ] {
        for suffix in 0..actions.len().pow(4) {
            let end = |mut x: SimulationState| {
                x.effects.set_special_quality_state(guard);
                let mut rest = suffix;
                for _ in 0..4 {
                    let action = actions[rest % actions.len()];
                    x = x.use_action(action, Condition::Normal, sim).unwrap_or(x);
                    rest /= actions.len();
                }
                x.quality
            };
            let ends: Vec<_> = states.iter().map(|&x| end(x)).collect();
            for (a, &x) in states.iter().zip(&ends) {
                for (b, &y) in states.iter().zip(&ends) {
                    if a.quality >= b.quality && best_quality(*a) >= best_quality(*b) {
                        assert!(x >= y);
                    }
                    if a.quality > b.quality && best_quality(*a) > best_quality(*b) {
                        assert!(x > y);
                    }
                    crossed += usize::from(a.quality > b.quality && x < y);
                }
            }
        }
    }
    // Comparing `quality` alone would be wrong.
    assert!(crossed > 0);
}

#[test]
fn progress_certificate_retains_its_counters() {
    let mut s = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    s.simulator_settings.max_progress = 7000;
    let mut solver = TropicalSolver::new(
        s,
        Box::new(|_| panic!("no finish")),
        Box::new(|_| {}),
        AtomicFlag::new(),
    );
    assert_eq!(solver.solve(), Err(SolverException::NoSolution));
    let stats = solver.runtime_stats();
    assert!(stats.bound_values > 0);
    assert_eq!(stats.expanded_labels, 0);
}

#[test]
fn delicate_synthesis_required_to_finish() {
    let mut s = settings(&[Action::BasicSynthesis, Action::DelicateSynthesis]);
    s.simulator_settings.max_cp = 32;
    s.simulator_settings.max_durability = 10;
    s.simulator_settings.max_progress = 150;
    s.simulator_settings.max_quality = 100;
    s.simulator_settings.base_progress = 100;
    let mut solver = TropicalSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), AtomicFlag::new());
    assert_eq!(solver.solve(), Ok(vec![Action::DelicateSynthesis]));
}

#[test]
fn replay_rejects_an_inconsistent_witness() {
    let mut s = settings(&[Action::BasicSynthesis]);
    s.simulator_settings.max_progress = 100;
    let stop = AtomicFlag::new();
    let mut context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut candidate =
        contour::best_at_any_length(&mut context, &mut Statistics::default()).unwrap();
    candidate.score.duration += 1;
    assert!(matches!(
        context.replay(candidate),
        Err(SolverException::InternalError(_))
    ));
}
