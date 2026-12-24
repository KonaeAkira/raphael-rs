use super::*;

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
        let query = Query::new(input(target), &stop, &|_| {}).unwrap();
        assert_eq!(
            query.quality_bound(&mut stats).unwrap().ceiling().upper(),
            target
        );
        let allocated = stats.bound_values;
        assert!(allocated > 0);
        let actions = ContourSolver::solve(&query, &mut stats).unwrap().actions;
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
    let query = Query::new(settings, &stop, &|_| {}).unwrap();
    let quality_bound = query.quality_bound(&mut stats).unwrap();
    let root = SimulationState::new(&settings.simulator_settings);
    assert_eq!(quality_bound.upper(root), Some(100));
    assert!(quality_bound.may_reach_cap(root));
    assert_eq!(
        ContourSolver::solve(&query, &mut stats)
            .unwrap()
            .actions
            .len(),
        3
    );
}

fn synthesis_only() -> SolverSettings {
    let mut s = input(100);
    s.simulator_settings.allowed_actions = ActionMask::none().add(Action::BasicSynthesis);
    s.allow_non_max_quality_solutions = true;
    s
}

fn at_cap<'a>(query: &'a Query<'a>, span: NonZeroU16, stats: &mut Statistics) -> QualitySweep<'a> {
    let solver = ContourSolver::new(query, stats).unwrap();
    QualitySweep::new(solver, span, query.settings().max_quality(), None)
}

#[test]
fn one_pass_saves_crossings_for_every_lower_interval() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let query = Query::new(synthesis_only(), &stop, &|_| {})
        .unwrap()
        .without_table();
    let first = at_cap(&query, NonZeroU16::new(5).unwrap(), &mut stats);
    let next = first.advance(&mut stats).unwrap().continue_value().unwrap();
    assert_eq!(next.interval.floor, 95);
    assert!(matches!(next.interval.start, Start::Resume { .. }));
    let last = next.advance(&mut stats).unwrap().continue_value().unwrap();
    assert_eq!(last.interval.floor, 90);
    assert!(matches!(last.interval.start, Start::Resume { .. }));
    let winner = last.finish(&mut stats).unwrap().unwrap();
    assert_eq!(winner.actions, [Action::BasicSynthesis]);
}

#[test]
fn a_rejected_root_cannot_supply_crossings() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let query = Query::new(synthesis_only(), &stop, &|_| {}).unwrap();
    assert_eq!(
        query.quality_bound(&mut stats).unwrap().ceiling().upper(),
        0
    );
    let first = at_cap(&query, NonZeroU16::new(100).unwrap(), &mut stats);
    let restart = first.advance(&mut stats).unwrap().continue_value().unwrap();
    assert_eq!(restart.interval.floor, 0);
    assert!(matches!(restart.interval.start, Start::Root));
    let winner = restart.finish(&mut stats).unwrap().unwrap();
    assert_eq!(winner.actions, [Action::BasicSynthesis]);
    assert_eq!(winner.score.quality, 0);
}

#[test]
fn when_both_words_reach_the_cap_the_faster_one_survives() {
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
        let upper = sim.max_quality;
        Label {
            state,
            duration,
            action: ActionCombo::Single(actions[2]),
            parent: 0,
            upper,
        }
    };
    let x = prefix([Reflect, Observe, ByregotsBlessing]);
    let y = prefix([GreatStrides, BasicTouch, ByregotsBlessing]);
    assert_eq!(x.key(), y.key());
    assert!(x.state.quality > y.state.quality && x.duration > y.duration);
    let stop = AtomicFlag::new();
    let query = Query::new(settings, &stop, &|_| {}).unwrap();
    let ceiling = query
        .quality_bound(&mut Statistics::default())
        .unwrap()
        .ceiling();
    assert_eq!((x.state.quality, x.duration), (468, 9));
    assert_eq!((y.state.quality, y.duration), (332, 8));
    let mut labels = vec![x, y];
    compact(&mut labels, ceiling);
    assert!(labels.iter().any(|e| e.duration == y.duration));
}

#[test]
fn interrupted_queries_never_report_an_infeasible_threshold() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let cancel = |_| stop.set();
    let query = Query::new(input(100), &stop, &cancel).unwrap();
    assert!(matches!(
        ContourSolver::solve(&query, &mut stats),
        Err(SolverException::Interrupted)
    ));
}

#[test]
fn only_a_proposal_may_truncate_a_layer() {
    let mut settings = synthesis_only();
    settings.simulator_settings.max_progress = 3000;
    settings.simulator_settings.max_durability = 5;
    let stop = AtomicFlag::new();
    let query = Query::new(settings, &stop, &|_| {})
        .unwrap()
        .without_table();
    let solver = ContourSolver::new(&query, &mut Statistics::default()).unwrap();
    let breakpoints = Breakpoints::new(query.settings());
    for (mode, expected) in [
        (SearchMode::Proposal, policy::PROPOSAL),
        (SearchMode::Exhaustive(&breakpoints), policy::PROPOSAL + 1),
    ] {
        // Distinct progress prevents dominance. Every action exhausts durability,
        // so the expansion count measures exactly this single layer.
        let mut state = QualityInterval::root(0).begin(
            query.settings(),
            solver.quality_bound.ceiling(),
            None,
            None,
        );
        for progress in 1..=policy::PROPOSAL {
            state.frontier.pending.seed(Label {
                state: SimulationState {
                    progress: progress.try_into().unwrap(),
                    ..SimulationState::new(&settings.simulator_settings)
                },
                duration: 0,
                parent: usize::MAX,
                action: ActionCombo::None,
                upper: settings.max_quality(),
            });
        }
        let mut stats = Statistics::default();
        let (_, status) = state.exhaust(
            depth::Schedule {
                solver: &solver,
                mode,
                floor: 0,
            },
            &mut stats,
        );
        assert!(matches!(status, Status::Complete));
        assert_eq!(stats.expanded_labels, expected);
    }
}
