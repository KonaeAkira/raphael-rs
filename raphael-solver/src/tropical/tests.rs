use super::*;
use crate::MacroSolver;
use raphael_sim::{ActionMask, Settings, SimulationState};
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
    let mut solver = MacroSolver::new(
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
    assert_eq!(
        current.get(),
        solver.runtime_stats().search_queue_stats.processed_nodes
    );
    assert!(current.get() > 0);
    stop.set();
    assert_eq!(solver.solve(), Err(SolverException::Interrupted));
    assert_eq!(answers.borrow().len(), 1);
    stop.clear();
    let mut solver = MacroSolver::new(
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
    let query = Query::new(s, &stop, &|_| {}).unwrap();
    let mut stats = Statistics::default();
    assert!(matches!(
        HorizonSolver::solve(&query, &mut stats),
        Ok(horizon::Outcome::Handoff)
    ));
    assert!(query.cached_quality_bound().is_none());
    let winner = ContourSolver::solve(&query, &mut stats).unwrap();
    assert!(query.cached_quality_bound().is_some());
    let answers = RefCell::new(Vec::new());
    let mut solver = MacroSolver::new(
        s,
        Box::new(|a| answers.borrow_mut().push(a.to_vec())),
        Box::new(|_| {}),
        stop.clone(),
    );
    let actions = solver.solve().unwrap();
    assert_eq!(answers.borrow().as_slice(), &[winner.actions]);
    assert_eq!(
        solver.runtime_stats().step_lb_stats.values,
        stats.bound_values
    );
    let end = SimulationState::from_macro(&s.simulator_settings, &actions).unwrap();
    assert!(end.progress >= s.max_progress() && end.quality == 0);
    assert_eq!(actions.len(), 1);
    s.allow_non_max_quality_solutions = false;
    let mut solver = MacroSolver::new(
        s,
        Box::new(|_| panic!("no solution callback")),
        Box::new(|_| {}),
        stop,
    );
    assert_eq!(solver.solve(), Err(SolverException::NoSolution));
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
    let query = Query::new(s, &stop, &|_| {}).unwrap();
    let mut stats = Statistics::default();
    assert!(matches!(
        HorizonSolver::solve(&query, &mut stats),
        Ok(horizon::Outcome::Handoff)
    ));
    assert!(query.cached_quality_bound().is_some());
    let built = stats.bound_values;

    let mut fresh = Statistics::default();
    let fresh_query = Query::new(s, &stop, &|_| {}).unwrap();
    let cold = ContourSolver::solve(&fresh_query, &mut fresh).unwrap();
    assert!(fresh.bound_values > 0);
    let expanded = stats.expanded_labels;
    let generated = stats.generated_labels;
    let warm = ContourSolver::solve(&query, &mut stats).unwrap();
    assert_eq!(stats.expanded_labels, expanded + fresh.expanded_labels);
    assert_eq!(stats.generated_labels, generated + fresh.generated_labels);
    assert_eq!(stats.bound_values, built);

    let mut solver = MacroSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), stop.clone());
    let dispatched = solver.solve().unwrap();
    assert_eq!(solver.runtime_stats().step_lb_stats.values, built);
    let queue = solver.runtime_stats().search_queue_stats;
    assert_eq!(queue.processed_nodes, stats.expanded_labels);
    assert_eq!(queue.inserted_nodes, stats.generated_labels);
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
    let mut s = settings(&[Action::BasicSynthesis]);
    for (adv, charges, d) in [(true, 0, 40), (false, 1, 40), (false, 0, 37)] {
        s.simulator_settings.adversarial = adv;
        s.simulator_settings.stellar_steady_hand_charges = charges;
        s.simulator_settings.max_durability = d;
        let mut stats = Statistics::default();
        assert!(matches!(
            TropicalSolver::new(s, &AtomicFlag::new(), &|_| {}, &mut stats),
            Err(SolverException::InternalError(_))
        ));
        assert_eq!(stats.bound_values, 0);
    }
}

#[test]
fn progress_certificate_retains_its_counters() {
    let mut s = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    s.simulator_settings.max_progress = 7000;
    let mut solver = MacroSolver::new(
        s,
        Box::new(|_| panic!("no finish")),
        Box::new(|_| {}),
        AtomicFlag::new(),
    );
    assert_eq!(solver.solve(), Err(SolverException::NoSolution));
    let stats = solver.runtime_stats();
    assert!(stats.step_lb_stats.values > 0);
    assert_eq!(stats.search_queue_stats.processed_nodes, 0);
}

#[test]
fn replay_rejects_an_inconsistent_witness() {
    let mut s = settings(&[Action::BasicSynthesis]);
    s.simulator_settings.max_progress = 100;
    let stop = AtomicFlag::new();
    let query = Query::new(s, &stop, &|_| {}).unwrap();
    let mut candidate = ContourSolver::solve(&query, &mut Statistics::default()).unwrap();
    candidate.score.duration += 1;
    assert!(matches!(
        query.replay(candidate),
        Err(SolverException::InternalError(_))
    ));
}
