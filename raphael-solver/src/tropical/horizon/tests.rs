use super::*;
use crate::MacroSolver;
use raphael_sim::{ActionMask, Settings};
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

// Enumerate the actual solver language without memoization, dominance or bounds.
type Score = (u8, u16, Reverse<u16>);
fn enumerate(
    s: SolverSettings,
    state: SimulationState,
    lines: u8,
    duration: u16,
    best: &mut Option<Score>,
) {
    if state.is_final(&s.simulator_settings) {
        let score = (lines, duration, Reverse(state.quality));
        if state.progress >= s.max_progress()
            && state.quality >= s.max_quality()
            && best.is_none_or(|x| score < x)
        {
            *best = Some(score);
        }
        return;
    }
    if lines >= 5 || best.is_some_and(|(n, _, _)| lines >= n) {
        return;
    }
    for a in FULL_SEARCH_ACTIONS {
        if lines + a.steps() <= 5
            && let Ok(child) = use_action_combo(&s, state, a)
        {
            enumerate(
                s,
                child,
                lines + a.steps(),
                duration + u16::from(a.duration()),
                best,
            );
        }
    }
}

#[test]
fn early_compaction_preserves_each_pending_frontier_across_wraparound() {
    let s = settings(&[Action::BasicSynthesis]);
    let mut early: [Vec<Label>; 4] = Default::default();
    for d in 4u8..=6 {
        let make = |cp, quality, extra| Label {
            state: SimulationState {
                cp,
                quality,
                ..SimulationState::new(&s.simulator_settings)
            },
            duration: 2 * u16::from(d) + extra,
            parent: ROOT,
            action: ActionCombo::None,
        };
        early[usize::from(d) % 4] = vec![
            make(9, 4, 0),
            make(10, 4, 0),
            make(8, 7, d.into()),
            make(10, 4, 0),
        ];
    }
    let mut late = early.clone();
    compact_pending(&mut early, 3, 7);
    for d in 4u8..=6 {
        let i = usize::from(d) % 4;
        assert_eq!(early[i].len(), 2);
        // A new prefix dominates both an earlier survivor and its discards.
        let mut x = late[i][0];
        x.state.cp = 11;
        x.state.quality = 5;
        for batch in [&mut early[i], &mut late[i]] {
            batch.push(x);
            prune(batch, d);
        }
        let keys = |a: &[Label]| {
            a.iter()
                .map(|v| (v.key(), v.state.cp, v.state.quality, v.duration))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&early[i]), keys(&late[i]));
        assert_eq!(early[i].len(), 2);
    }
}

#[test]
fn exact_length_wait_and_overflow_match_unpruned_enumeration() {
    for backload in [false, true] {
        for target in [1, 100, 120, 220, 300] {
            let mut s = enumeration_settings();
            s.simulator_settings.backload_progress = backload;
            s.simulator_settings.max_quality = target;
            let stop = AtomicFlag::new();
            check_enumeration(&Query::new(s, &stop, &|_| {}).unwrap());
        }
    }
}

pub(in crate::tropical) fn enumeration_settings() -> SolverSettings {
    use Action::*;
    settings(&[
        Groundwork,
        DelicateSynthesis,
        BasicSynthesis,
        BasicTouch,
        StandardTouch,
        AdvancedTouch,
        Observe,
        GreatStrides,
        Innovation,
        TrainedPerfection,
    ])
}

pub(in crate::tropical) fn check_enumeration(query: &Query<'_>) {
    let s = query.settings();
    let sim = &s.simulator_settings;
    let mut best = None;
    enumerate(s, SimulationState::new(sim), 0, 0, &mut best);
    let mut stats = Statistics::default();
    let actions = query
        .fixed_length(&mut stats)
        .unwrap()
        .expect("small exact search");
    let state = SimulationState::from_macro(sim, &actions).unwrap();
    assert!(state.progress >= s.max_progress());
    let duration = actions.iter().map(|a| u16::from(a.time_cost())).sum();
    assert_eq!(
        best,
        Some((actions.len() as u8, duration, Reverse(state.quality)))
    );
    assert!(stats.expanded_labels > 0 && stats.expanded_labels <= stats.generated_labels);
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
    let answer = RefCell::new(vec![]);
    let mut solver = MacroSolver::new(
        s,
        Box::new(|a| *answer.borrow_mut() = a.to_vec()),
        Box::new(|n| {
            assert!(n >= current.get());
            current.set(n);
        }),
        stop.clone(),
    );
    let result = solver.solve().unwrap();
    assert_eq!(&result, &*answer.borrow());
    assert_eq!(
        current.get(),
        solver.runtime_stats().search_queue_stats.processed_nodes
    );
    assert!(current.get() > 0);
    stop.set();
    assert_eq!(solver.solve(), Err(SolverException::Interrupted));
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
fn no_full_answer_still_allows_a_legal_partial_result() {
    let mut s = settings(&[Action::BasicSynthesis]);
    s.simulator_settings.max_progress = 100;
    let mut solver = MacroSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), AtomicFlag::new());
    let actions = solver.solve().unwrap();
    let end = SimulationState::from_macro(&s.simulator_settings, &actions).unwrap();
    assert!(end.progress >= s.max_progress() && end.quality == 0);
    assert_eq!(actions.len(), 1);
    s.allow_non_max_quality_solutions = false;
    let mut solver = MacroSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), AtomicFlag::new());
    assert_eq!(solver.solve(), Err(SolverException::NoSolution));
}

#[test]
fn fallback_reuses_the_bound_but_starts_from_the_root() {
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
    assert!(query.fixed_length(&mut stats).unwrap().is_none());
    assert!(query.cached_quality_bound().is_some());
    let built = stats.bound_values;

    let mut fresh = Statistics::default();
    let cold = crate::tropical::contour::solve(s, &stop, &|_| {}, &mut fresh).unwrap();
    assert!(fresh.bound_values > 0);
    let warm = query.all_lengths(&mut stats).unwrap();
    assert_eq!(stats.bound_values, built);

    let mut solver = MacroSolver::new(s, Box::new(|_| {}), Box::new(|_| {}), stop.clone());
    let dispatched = solver.solve().unwrap();
    assert_eq!(solver.runtime_stats().step_lb_stats.values, built);
    for actions in [cold, warm, dispatched] {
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
            solve(s, &AtomicFlag::new(), &|_| {}, &mut stats),
            Err(SolverException::InternalError(_))
        ));
        assert_eq!(stats.bound_values, 0);
    }
}

#[test]
fn cp_sweep_matches_pairwise_dominance() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    for depth in [0, 1, 8, MAX_HORIZON] {
        let mut labels: Vec<_> = (0..341usize)
            .map(|i| {
                let mut state = SimulationState::new(&sim);
                state.progress = (i % 3) as u16;
                state.cp = ((i * 11) % 49) as u16;
                state.quality = if i % 67 == 0 {
                    u16::MAX
                } else {
                    ((i * 37) % 79) as u16
                };
                Label {
                    state,
                    duration: u16::from(depth) * 2 + (i % (usize::from(depth) + 1)) as u16,
                    action: ActionCombo::None,
                    parent: i as u32,
                }
            })
            .collect();
        labels.extend_from_within(..79);
        let all = labels.clone();
        prune(&mut labels, depth);
        for x in all {
            assert!(labels.iter().any(|y| x.key() == y.key() && y.covers(&x)));
        }
        for (i, x) in labels.iter().enumerate() {
            assert!(
                !labels
                    .iter()
                    .enumerate()
                    .any(|(j, y)| i != j && x.key() == y.key() && y.covers(x))
            );
        }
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
