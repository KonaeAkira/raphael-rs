use super::*;
use crate::SolverSettings;
use crate::tropical::{
    ProgressReporter,
    contour::ContourSolver,
    layer::{Layer, QueuedLayer},
};
use crate::{AtomicFlag, tropical::tests::settings};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{ActionMask, Settings};

// Enumerate the actual solver language without memoization, dominance or bounds.
type Score = (u8, u16, Reverse<u16>);
fn enumerate(
    s: SolverSettings,
    state: SimulationState,
    steps: u8,
    duration: u16,
    best: &mut Option<Score>,
) {
    if state.is_final(&s.simulator_settings) {
        let score = (steps, duration, Reverse(state.quality));
        if state.progress >= s.max_progress()
            && state.quality >= s.max_quality()
            && best.is_none_or(|x| score < x)
        {
            *best = Some(score);
        }
        return;
    }
    if steps >= 5 || best.is_some_and(|(n, _, _)| steps >= n) {
        return;
    }
    for a in FULL_SEARCH_ACTIONS {
        if steps + a.steps() <= 5
            && let Ok(child) = use_action_combo(&s, state, a)
        {
            enumerate(
                s,
                child,
                steps + a.steps(),
                duration + u16::from(a.duration()),
                best,
            );
        }
    }
}

#[test]
fn early_pruning_preserves_each_pending_frontier() {
    let s = settings(&[Action::BasicSynthesis]);
    let mut pending = Pending::new();
    // The layer of depth 3 is taken, so the next one has depth 4.
    (0..=3).for_each(|_| drop(pending.advance()));
    let mut late: [Vec<Label>; 3] = Default::default();
    let actions = [
        ActionCombo::Single(Action::BasicTouch),
        ActionCombo::StandardTouch,
        ActionCombo::AdvancedTouch,
    ];
    for ((d, action), late) in (4u16..).zip(actions).zip(&mut late) {
        let make = |cp, quality, extra| Label {
            state: SimulationState {
                cp,
                quality,
                ..SimulationState::new(&s.simulator_settings)
            },
            duration: 2 * d + extra,
            least_slow: 0,
            parent: 0,
            action: Some(action),
        };
        *late = vec![make(9, 4, 0), make(10, 4, 0), make(8, 7, d), make(10, 4, 0)];
        late.iter().for_each(|label| pending.push(*label).unwrap());
    }
    pending.prune(()).unwrap();
    for (d, mut late) in (4u16..).zip(late) {
        let QueuedLayer { depth, layer } = pending.advance();
        assert_eq!((depth, layer.count()), (d, 2));
        let mut early = layer.prune(depth, ()).unwrap().into_groups().concat();
        // A new prefix dominates both an earlier survivor and its discards.
        let mut x = late[0];
        x.state.cp = 11;
        x.state.quality = 5;
        for batch in [&mut early, &mut late] {
            batch.push(x);
            prune(batch, d);
        }
        let keys = |a: &[Label]| {
            a.iter()
                .map(|v| (v.key(), v.state.cp, v.state.quality, v.duration))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&early), keys(&late));
        assert_eq!(early.len(), 2);
    }
}

#[test]
fn exact_length_wait_and_overflow_match_unpruned_enumeration() {
    for backload in [false, true] {
        for target in [1, 100, 120, 220, 300] {
            for (adversarial, strict) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let mut s = enumeration_settings();
                s.allow_non_max_quality_solutions = !strict;
                s.simulator_settings.backload_progress = backload;
                s.simulator_settings.adversarial = adversarial;
                s.simulator_settings.max_quality = target;
                let stop = AtomicFlag::new();
                check_enumeration(&Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap());
            }
        }
    }
}

#[test]
fn a_required_quality_out_of_reach_has_no_solution() {
    // The durability allows four actions, and each touch adds at most 200 quality.
    let mut s = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (500, 40);
    (sim.base_progress, sim.base_quality) = (100, 100);
    let stop = AtomicFlag::new();
    // First only the quality is out of reach. Then the craft cannot finish, so there is no
    // solution even with a cap of zero, which every macro that finishes reaches.
    for (progress, quality, strict, solvable) in [
        (200, 1000, false, true),
        (200, 1000, true, false),
        (6000, 0, false, false),
        (6000, 0, true, false),
    ] {
        s.simulator_settings.max_progress = progress;
        s.simulator_settings.max_quality = quality;
        s.allow_non_max_quality_solutions = !strict;
        let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let mut stats = Statistics::default();
        let settings = HorizonSettings::new(query.settings());
        let axis = Axis::select(&s.simulator_settings);
        let bound = Bound::build(settings, axis, &stop, &mut stats).unwrap();
        assert!(bound.is_err(), "`Classes` excludes the cap");
        match HorizonSolver::solve(&query, &mut stats) {
            Ok(HorizonResult::Handoff) => assert!(solvable),
            Err(SolverException::NoSolution) => assert!(!solvable),
            _ => panic!("no macro reaches the cap"),
        }
    }
}

#[test]
fn an_exclusion_for_a_lowered_budget_is_not_an_answer() {
    // 150 uses of Basic Synthesis finish the craft, but the lowered durability allows fewer.
    // Without Groundwork, no length that Horizon tries has enough progress even for free, so
    // `Bound::build` would stop before `Classes` checks the cap.
    let mut s = settings(&[Action::BasicSynthesis, Action::Groundwork]);
    s.allow_non_max_quality_solutions = false;
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (0, 2000);
    (sim.base_progress, sim.max_progress) = (100, 18_000);
    sim.max_quality = 0;
    let stop = AtomicFlag::new();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = HorizonSolver::solve(&query, &mut Statistics::default());
    assert!(matches!(result, Ok(HorizonResult::Handoff)));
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
    enumerate(*s, SimulationState::new(sim), 0, 0, &mut best);
    let mut stats = Statistics::default();
    let HorizonResult::Solved(candidate) = HorizonSolver::solve(query, &mut stats).unwrap() else {
        panic!("Horizon should settle this small search");
    };
    let actions = query.replay(candidate).unwrap();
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
fn cp_sweep_matches_pairwise_dominance() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    for (depth, losses) in [0, 1, 8, MAX_HORIZON]
        .into_iter()
        .flat_map(|depth| [1, 13].map(|losses| (depth, losses)))
    {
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
                state.unreliable_quality = ((i * 5) % losses).saturating_sub(6) as u16;
                Label {
                    state,
                    duration: u16::from(depth) * 2 + (i % (usize::from(depth) + 1)) as u16,
                    least_slow: 0,
                    action: None,
                    parent: i as u32,
                }
            })
            .collect();
        labels.extend_from_within(..79);
        let all = labels.clone();
        prune(&mut labels, depth.into());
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
fn parts_keep_the_labels_that_one_prune_keeps() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    // The first count fits in one part. The second needs several.
    for count in [1000, 4 * PART as u32] {
        let mut layer = Layer::default();
        let mut whole = Vec::new();
        for i in 0..count {
            let mut state = SimulationState::new(&sim);
            state.progress = (i % 977) as u16;
            state.effects.set_inner_quiet((i % 11) as u8);
            state.cp = (i.wrapping_mul(2_654_435_761) >> 20) as u16;
            state.quality = (i.wrapping_mul(1_640_531_527) >> 20) as u16;
            let label = Label {
                state,
                duration: 20 + (i % 7) as u16,
                least_slow: 0,
                parent: i,
                action: None,
            };
            layer.push(label).unwrap();
            whole.push(label);
        }
        assert_eq!(layer.count(), whole.len());
        prune(&mut whole, 10);
        let parts = into_parts(layer.prune(10, ()).unwrap()).unwrap();
        assert_eq!(parts.len() == 1, count == 1000);
        assert!(parts.iter().all(|part| part.len() <= PART));
        let sorted = |labels: &[Label]| {
            let mut parents: Vec<_> = labels.iter().map(|label| label.parent).collect();
            parents.sort_unstable();
            parents
        };
        assert_eq!(sorted(&parts.concat()), sorted(&whole));
    }
}

#[test]
fn expansion_matches_the_simulator() {
    let mut rng = StdRng::seed_from_u64(0);
    for (axis, max_progress, max_quality) in
        [(Axis::Progress, 2000, 5000), (Axis::Quality, 6000, 1500)]
    {
        let sim = Settings {
            max_cp: 400,
            max_durability: 40,
            max_progress,
            max_quality,
            base_progress: 200,
            base_quality: 200,
            job_level: 100,
            allowed_actions: ActionMask::all(),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        };
        let settings = SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: false,
        };
        let stop = AtomicFlag::new();
        let settings = HorizonSettings::new(CheckedSettings::new(settings).unwrap());
        let mut stats = Statistics::default();
        let mut bound = Bound::build(settings, axis, &stop, &mut stats)
            .unwrap()
            .unwrap();
        let mut layers = bound.prepare(11, &stop, &mut stats).unwrap();
        let (mut kept, mut finished, mut possible) = (0, 0, 0);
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
                            ..state
                        },
                        duration: 2 * (11 - u16::from(remaining)) + 3,
                        least_slow: 0,
                        parent: 0,
                        action: None,
                    }));
                }
                let checks = Checks {
                    settings,
                    bound,
                    quality_bound: None,
                    durability: None,
                };
                let mut expected = Vec::new();
                for (i, label) in labels.iter().enumerate() {
                    for action in FULL_SEARCH_ACTIONS {
                        let Some(after) = bound.after(action.steps().try_into().unwrap()) else {
                            continue;
                        };
                        let Ok(state) = use_action_combo(&settings, label.state, action) else {
                            continue;
                        };
                        let left = if after.is_end() {
                            let capped =
                                state.progress >= max_progress && state.quality >= max_quality;
                            capped.then_some(0)
                        } else if state.is_final(&sim) {
                            None
                        } else {
                            after.least_slow_left(state.into())
                        };
                        if let Some(left) = left {
                            finished += usize::from(after.is_end());
                            let duration = label.duration + u16::from(action.duration());
                            // `label` has 3 slow steps.
                            let least_slow = 3 + action.slow_steps() + left;
                            expected.push((state, duration, least_slow, i as u32, action));
                        }
                    }
                }
                let mut trace = Trace::new();
                let recorded = trace.record(&labels, Label::entry).unwrap();
                let result: Vec<_> = (checks.expand(&recorded).unwrap().iter())
                    .map(|v| {
                        (
                            v.state,
                            v.duration,
                            v.least_slow,
                            v.parent,
                            v.action.unwrap(),
                        )
                    })
                    .collect();
                assert_eq!(result, expected, "{axis:?}, {remaining} steps left");
                kept += result.len();
                possible += labels.len() * FULL_SEARCH_ACTIONS.len();
            }
        }
        assert!(finished > 50, "{finished} finished");
        assert!(
            kept > possible / 20 && kept < possible / 2,
            "{kept} of {possible}"
        );
    }
}

/// A craft that needs exactly the progress and quality of a random macro, and the macro.
pub(super) fn random_craft(rng: &mut StdRng, actions: usize) -> (SolverSettings, Vec<ActionCombo>) {
    let mut s = settings(&[]);
    let sim = &mut s.simulator_settings;
    sim.allowed_actions = ActionMask::regular();
    sim.max_cp = 300;
    sim.max_durability = 40;
    loop {
        let sim = &mut s.simulator_settings;
        (sim.max_progress, sim.max_quality) = (u16::MAX, u16::MAX);
        let mut state = SimulationState::new(sim);
        let mut taken = Vec::new();
        // Few draws are enough unless the macro has run out of CP and durability.
        for _ in 0..50 * actions {
            if taken.len() == actions {
                break;
            }
            let &action = FULL_SEARCH_ACTIONS.choose(rng).unwrap();
            let last = taken.len() + 1 == actions;
            if let Ok(child) = use_action_combo(&s, state, action)
                && (last || child.durability > 0)
                && (!last || (action.steps() == 1 && child.progress > state.progress))
            {
                taken.push(action);
                state = child;
            }
        }
        if taken.len() == actions && state.quality > 0 {
            let sim = &mut s.simulator_settings;
            (sim.max_progress, sim.max_quality) = (state.progress, state.quality);
            return (s, taken);
        }
    }
}

#[test]
fn the_quality_bound_is_due_once_the_search_has_cost_as_much() {
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::regular();
    s.simulator_settings.max_cp = 200;
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let horizon = HorizonSettings::new(CheckedSettings::new(s).unwrap());
    let mut bound = Bound::build(horizon, Axis::Quality, &stop, &mut stats)
        .unwrap()
        .unwrap();
    let mut layers = bound.prepare(5, &stop, &mut stats).unwrap();
    let layer = layers.next_layer(0).unwrap();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let work = query.quality_bound_work().unwrap().unwrap();
    let enough = work.div_ceil(UPDATES_PER_LABEL) as usize;
    assert!(enough > 1);
    let is_due = |expanded_labels| {
        let stats = Statistics {
            expanded_labels,
            ..Statistics::default()
        };
        quality_bound_is_due(&query, layer, &stats).unwrap()
    };
    assert!(!is_due(enough - 1));
    assert!(is_due(enough));
}

#[test]
fn a_table_with_wide_columns_is_built_later() {
    let mut s = settings(&[
        Action::CarefulSynthesis,
        Action::Groundwork,
        Action::BasicTouch,
        Action::PreparatoryTouch,
        Action::Innovation,
        Action::Veneration,
    ]);
    // The cap is out of reach, and a table with columns of either width shows it. So the search
    // ends as soon as it builds the table.
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (150, 80);
    (sim.base_progress, sim.max_progress) = (100, 900);
    (sim.base_quality, sim.max_quality) = (100, 1300);
    let stop = AtomicFlag::new();
    let query = || Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let [narrow, wide] = [query(), query().with_wide_columns()].map(|query| {
        let mut stats = Statistics::default();
        let result = HorizonSolver::solve(&query, &mut stats);
        assert!(matches!(result, Ok(HorizonResult::Handoff)));
        let bound = query.cached_quality_bound().unwrap();
        assert!(bound.has_table() && !bound.root_may_reach_cap());
        stats.expanded_labels
    });
    assert!(narrow < wide, "{narrow} {wide}");
}

#[test]
fn lengths_compare_only_with_the_same_bounds() {
    let none = OptionalBounds {
        quality: false,
        durability: false,
        slow_steps: false,
    };
    let durability = OptionalBounds {
        durability: true,
        ..none
    };
    let slow_steps = OptionalBounds {
        slow_steps: true,
        ..none
    };
    let attempts = |lengths: &[(usize, OptionalBounds)]| {
        let attempt = |&(expanded, bounds)| Attempt { expanded, bounds };
        lengths.iter().map(attempt).collect::<Vec<_>>()
    };
    assert!(!stalled(
        &attempts(&[(10, none), (30, none), (90, none)]),
        none
    ));
    assert!(stalled(
        &attempts(&[(10, none), (30, none), (50, none)]),
        none
    ));
    assert!(stalled(&attempts(&[(30, none), (30, none)]), none));
    assert!(!stalled(&attempts(&[(30, none), (30, none)]), durability));
    let other = attempts(&[(30, slow_steps), (30, durability)]);
    assert!(!stalled(&other, durability) && !stalled(&other, slow_steps));
    let between = attempts(&[(10, none), (30, durability), (50, none)]);
    assert!(!stalled(&between, none));
    let oldest = attempts(&[(10, durability), (30, none), (50, none)]);
    assert!(!stalled(&oldest, none));
}

#[test]
fn a_quality_bound_without_a_table_is_not_in_use() {
    // One Basic Synthesis and one Basic Touch finish this craft.
    let mut s = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    s.simulator_settings.max_progress = 100;
    s.simulator_settings.max_quality = 100;
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    for table in [true, false] {
        let mut query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        if !table {
            query = query.without_table();
        }
        query.quality_bound(&mut stats).unwrap();
        let settings = HorizonSettings::new(query.settings());
        let bound = Bound::build(settings, Axis::Quality, &stop, &mut stats);
        let solver = HorizonSolver {
            query: &query,
            settings,
            bound: bound.unwrap().unwrap(),
            durability: OnceCell::new(),
        };
        assert_eq!(solver.optional_bounds().quality, table);
    }
}

#[test]
fn a_solution_makes_the_quality_bound_unnecessary() {
    // More than 8 labels wait when the search finds the first solution.
    let mut s = settings(&[
        Action::BasicSynthesis,
        Action::CarefulSynthesis,
        Action::PrudentSynthesis,
        Action::BasicTouch,
        Action::PrudentTouch,
        Action::PreparatoryTouch,
        Action::Reflect,
        Action::HeartAndSoul,
        Action::IntensiveSynthesis,
    ]);
    s.simulator_settings.base_progress = 100;
    s.simulator_settings.max_progress = 240;
    s.simulator_settings.max_quality = 100;
    let stop = AtomicFlag::new();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = HorizonSolver::solve(&query, &mut Statistics::default());
    assert!(matches!(result, Ok(HorizonResult::Solved(_))));
    assert!(query.cached_quality_bound().is_none());
}

#[test]
fn horizon_and_contour_agree_on_random_crafts() {
    let mut rng = StdRng::seed_from_u64(0);
    let stop = AtomicFlag::new();
    let mut solved = 0;
    for _ in 0..12 {
        let (s, _) = random_craft(&mut rng, 7);
        let mut stats = Statistics::default();
        let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let result = HorizonSolver::solve(&query, &mut stats).unwrap();
        let HorizonResult::Solved(horizon) = result else {
            continue;
        };
        let contour = ContourSolver::solve(&query, &mut stats).unwrap();
        let score = |x: &Candidate| (x.score.quality, x.score.steps, x.score.duration);
        assert_eq!(score(&horizon), score(&contour), "{s:?}");
        solved += 1;
    }
    assert!(solved > 6, "{solved} solved");
}
