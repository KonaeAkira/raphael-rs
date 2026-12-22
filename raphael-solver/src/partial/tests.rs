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
        assert_eq!(query.screen(&mut stats).unwrap().ceiling().upper(), target);
        let allocated = stats.values;
        assert!(allocated > 0);
        let actions = query.all_lengths(&mut stats).unwrap();
        assert_eq!(actions, [Action::BasicTouch, Action::BasicSynthesis]);
        // The all-length pass also needs the table. It should already be present.
        assert_eq!(stats.values, allocated);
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
    let screen = query.screen(&mut stats).unwrap();
    let root = SimulationState::new(&settings.simulator_settings);
    assert_eq!(screen.upper(root), 100);
    assert!(screen.allows(root));
    assert_eq!(query.all_lengths(&mut stats).unwrap().len(), 3);
}

fn synthesis_only() -> SolverSettings {
    let mut s = input(100);
    s.simulator_settings.allowed_actions = ActionMask::none().add(Action::BasicSynthesis);
    s.allow_non_max_quality_solutions = true;
    s
}

fn at_cap<'a>(query: &'a Query<'a>, span: NonZeroU16, stats: &mut Statistics) -> Pass<'a> {
    let sweep = Sweep::new(query.settings(), span);
    Pass {
        engine: query.engine(stats).unwrap(),
        sweep,
        interval: Interval::Root(query.settings().max_quality()),
        incumbent: None,
    }
}

#[test]
fn one_crossing_set_covers_only_the_next_interval() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let query = Query::new(synthesis_only(), &stop, &|_| {})
        .unwrap()
        .without_table();
    let first = at_cap(&query, NonZeroU16::new(5).unwrap(), &mut stats);
    let next = first
        .advance(&query, &mut stats)
        .unwrap()
        .continue_value()
        .unwrap();
    assert!(matches!(&next.interval, Interval::Resume(x) if x.floor == 95));
    let restart = next
        .advance(&query, &mut stats)
        .unwrap()
        .continue_value()
        .unwrap();
    assert!(matches!(&restart.interval, Interval::Root(90)));
    let winner = restart.finish(&query, &mut stats).unwrap().unwrap();
    assert_eq!(winner.actions, [Action::BasicSynthesis]);
}

#[test]
fn a_rejected_root_cannot_supply_crossings() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let query = Query::new(synthesis_only(), &stop, &|_| {}).unwrap();
    assert_eq!(query.screen(&mut stats).unwrap().ceiling().upper(), 0);
    let first = at_cap(&query, NonZeroU16::new(100).unwrap(), &mut stats);
    let restart = first
        .advance(&query, &mut stats)
        .unwrap()
        .continue_value()
        .unwrap();
    assert!(matches!(&restart.interval, Interval::Root(0)));
    let winner = restart.finish(&query, &mut stats).unwrap().unwrap();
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
        let mut real = SimulationState::new(sim);
        let mut seconds = 0;
        for a in actions {
            real = use_action_combo(&settings, real, ActionCombo::Single(a)).unwrap();
            seconds += u16::from(a.time_cost());
        }
        assert!(!real.is_final(sim));
        let mut word = actions.to_vec();
        word.push(BasicSynthesis);
        let replay = SimulationState::from_macro(sim, &word).unwrap();
        assert!(replay.quality >= sim.max_quality && replay.progress >= sim.max_progress);
        let upper = sim.max_quality;
        Label {
            real,
            seconds,
            via: ActionCombo::Single(actions[2]),
            parent: 0,
            upper,
        }
    };
    let x = prefix([Reflect, Observe, ByregotsBlessing]);
    let y = prefix([GreatStrides, BasicTouch, ByregotsBlessing]);
    assert_eq!(x.key(), y.key());
    assert!(x.real.quality > y.real.quality && x.seconds > y.seconds);
    let stop = AtomicFlag::new();
    let query = Query::new(settings, &stop, &|_| {}).unwrap();
    let ceiling = query.screen(&mut Statistics::default()).unwrap().ceiling();
    assert_eq!((x.real.quality, x.seconds), (468, 9));
    assert_eq!((y.real.quality, y.seconds), (332, 8));
    let mut labels = vec![x, y];
    compact(&mut labels, ceiling);
    assert!(labels.iter().any(|e| e.seconds == y.seconds));
}

#[test]
fn interrupted_queries_never_report_an_infeasible_threshold() {
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let cancel = |_| stop.set();
    let query = Query::new(input(100), &stop, &cancel).unwrap();
    assert_eq!(
        query.all_lengths(&mut stats),
        Err(SolverException::Interrupted)
    );
}
