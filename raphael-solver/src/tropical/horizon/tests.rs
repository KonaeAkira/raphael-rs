use super::*;
use crate::{
    AtomicFlag, SolverSettings,
    actions::{ActionCombo, use_action_combo},
    tropical::{ProgressReporter, contour, tests::settings},
};
use rand::{SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{Action, ActionMask, SimulationState};
use std::cmp::Reverse;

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
                check_enumeration(
                    &SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap(),
                );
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
    // solution even with a max quality of zero, which every macro that finishes reaches.
    for (progress, quality, strict, solvable) in [
        (200, 1000, false, true),
        (200, 1000, true, false),
        (6000, 0, false, false),
        (6000, 0, true, false),
    ] {
        s.simulator_settings.max_progress = progress;
        s.simulator_settings.max_quality = quality;
        s.allow_non_max_quality_solutions = !strict;
        let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let mut stats = Statistics::default();
        let settings = HorizonSettings::new(context.settings());
        let requirement = Requirement::select(&s.simulator_settings);
        let bound = RewardInSteps::without_contour(settings, requirement, &stop, &mut stats);
        for error in [
            bound.err(),
            shortest_at_max_quality(&context, &mut stats).err(),
        ] {
            match error {
                Some(NoAnswer::GaveUp(Reason::MaxQualityOutOfReach)) => assert!(solvable),
                Some(NoAnswer::Failed(SolverException::NoSolution)) => assert!(!solvable),
                other => panic!("no macro reaches max quality: {other:?}"),
            }
        }
    }
}

#[test]
fn an_exclusion_for_a_lowered_budget_is_not_an_answer() {
    // 150 uses of Basic Synthesis finish the craft, but the lowered durability allows fewer.
    // Without Groundwork, no length that Horizon tries has enough progress even for free, so
    // `RewardInSteps::build` would stop before `BuffClasses` checks max quality.
    let mut s = settings(&[Action::BasicSynthesis, Action::Groundwork]);
    s.allow_non_max_quality_solutions = false;
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (0, 2000);
    (sim.base_progress, sim.max_progress) = (100, 18_000);
    sim.max_quality = 0;
    let stop = AtomicFlag::new();
    let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = shortest_at_max_quality(&context, &mut Statistics::default());
    assert!(matches!(
        result,
        Err(NoAnswer::GaveUp(Reason::NoLengthLeft))
    ));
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

pub(in crate::tropical) fn check_enumeration(context: &SolveContext<'_>) {
    let s = context.settings();
    let sim = &s.simulator_settings;
    let mut best = None;
    enumerate(**s, SimulationState::new(sim), 0, 0, &mut best);
    let mut stats = Statistics::default();
    let solution = shortest_at_max_quality(context, &mut stats).unwrap();
    let actions = context.replay(solution).unwrap();
    let state = SimulationState::from_macro(sim, &actions).unwrap();
    assert!(state.progress >= s.max_progress());
    let duration = actions.iter().map(|a| u16::from(a.time_cost())).sum();
    assert_eq!(
        best,
        Some((actions.len() as u8, duration, Reverse(state.quality)))
    );
    assert!(stats.expanded_labels > 0 && stats.expanded_labels <= stats.generated_labels);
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
    let horizon = HorizonSettings::new(CraftSettings::new(s).unwrap());
    let mut bound =
        RewardInSteps::without_contour(horizon, Requirement::Quality, &stop, &mut stats).unwrap();
    let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let TableCost::Fill(CellUpdates(work)) = context.quality_bound_cost().unwrap() else {
        panic!("a table should fit")
    };
    let enough = work.div_ceil(UPDATES_PER_LABEL) as usize;
    assert!(enough > 1);
    let mut is_due = |bound: &mut RewardInSteps, expanded_labels| {
        let mut layers = bound
            .prepare(5.try_into().unwrap(), &stop, &mut stats)
            .unwrap();
        let layer = layers.next_layer(0).unwrap();
        let stats = Statistics {
            expanded_labels,
            ..Statistics::default()
        };
        let work = search_work(&stats).saturating_add(layer.spent_work());
        quality_bound_is_due(&context, layer.layer_size(), work).unwrap()
    };
    assert!(!is_due(&mut bound, enough - 1));
    assert!(is_due(&mut bound, enough));
    // The tables that `check_length` adds count too. The best prices for a longer length are not
    // those that `build` chose.
    let length = (bound.candidate_lengths.start() + 4).try_into().unwrap();
    bound
        .check_length(
            length,
            CellUpdates(u64::MAX),
            &stop,
            &mut Statistics::default(),
        )
        .unwrap();
    assert!(is_due(&mut bound, enough - 1));
}

/// Max quality is out of reach, and a table of Contour's bound with columns of either width shows
/// it. So the search ends as soon as it builds the table.
fn max_quality_out_of_reach() -> SolverSettings {
    let mut s = settings(&[
        Action::CarefulSynthesis,
        Action::Groundwork,
        Action::BasicTouch,
        Action::PreparatoryTouch,
        Action::Innovation,
        Action::Veneration,
    ]);
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (150, 80);
    (sim.base_progress, sim.max_progress) = (100, 900);
    (sim.base_quality, sim.max_quality) = (100, 1300);
    s
}

#[test]
fn an_expensive_length_builds_the_quality_bound_first_unless_its_columns_are_wide() {
    let s = max_quality_out_of_reach();
    let stop = AtomicFlag::new();
    let context = || SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let prepare = |context: SolveContext<'_>, expanded| {
        let mut stats = Statistics::default();
        let settings = HorizonSettings::new(context.settings());
        let requirement = Requirement::select(&s.simulator_settings);
        let mut solver = HorizonSolver {
            context: &context,
            settings,
            bound: RewardInSteps::without_contour(settings, requirement, &stop, &mut stats)
                .unwrap(),
            timing: BoundTiming::BeforeLength,
            progress_graph: None,
            progress_bound: OnceCell::new(),
        };
        let previous = LabelCounts {
            expanded,
            one_fewer: expanded / 10,
            two_fewer: expanded / 100,
        };
        assert!(!previous.stalled());
        let first = NonZeroU8::new(*solver.bound.candidate_lengths.start()).unwrap();
        let bound = solver.prepare_quality_bound(first, Some(previous), &mut stats);
        let bound = bound.unwrap();
        assert!(bound.is_none_or(|bound| !bound.root_may_reach_max_quality()));
        (
            bound.is_some(),
            solver.timing == BoundTiming::AfterEqualWork,
        )
    };
    assert_eq!(prepare(context(), 100), (false, false));
    assert_eq!(prepare(context(), 1000), (true, false));
    assert_eq!(prepare(context().with_wide_columns(), 1000), (false, true));
}

#[test]
fn the_first_tables_stop_once_they_cost_as_much_as_the_quality_bound() {
    let mut s = max_quality_out_of_reach();
    let stop = AtomicFlag::new();
    let [lenient, strict] = [true, false].map(|allow_lower_quality| {
        s.allow_non_max_quality_solutions = allow_lower_quality;
        let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let context = context.with_wide_columns();
        let mut stats = Statistics::default();
        let result = shortest_at_max_quality(&context, &mut stats);
        assert!(matches!(
            result,
            Err(NoAnswer::GaveUp(Reason::MaxQualityOutOfReach))
        ));
        stats
    });
    // All of the first tables together cost more than the quality bound, which ends the search
    // before it starts.
    assert_eq!(lenient.expanded_labels, 0);
    // If max quality is required then Contour may never need the bound.
    assert!(strict.expanded_labels > 0);
    assert!(lenient.bound_values < strict.bound_values);
}

#[test]
fn horizon_continues_if_the_quality_bound_allows_max_quality() {
    let mut s = settings(&[]);
    let sim = &mut s.simulator_settings;
    sim.allowed_actions = ActionMask::regular();
    (sim.max_cp, sim.max_durability) = (200, 80);
    (sim.base_progress, sim.max_progress) = (100, 1500);
    (sim.base_quality, sim.max_quality) = (100, 1500);
    let stop = AtomicFlag::new();
    let [lenient, strict] = [true, false].map(|allow_lower_quality| {
        s.allow_non_max_quality_solutions = allow_lower_quality;
        let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let mut stats = Statistics::default();
        let solution = shortest_at_max_quality(&context, &mut stats).unwrap();
        let bound = context.cached_quality_bound();
        assert!(bound.is_some_and(|bound| bound.has_table() && bound.root_may_reach_max_quality()));
        solution.score
    });
    assert_eq!(lenient, strict);
}

#[test]
fn a_length_stalls_if_the_growth_slows() {
    let stalled = |two, one, expanded| {
        LabelCounts {
            expanded,
            one_fewer: one,
            two_fewer: two,
        }
        .stalled()
    };
    assert!(!stalled(0, 0, 1) && !stalled(10, 30, 90) && !stalled(10, 30, 51));
    assert!(stalled(10, 30, 50) && stalled(30, 30, 30));
}

#[test]
fn the_forecast_continues_the_growth_up_to_the_number_of_actions() {
    let forecast = |one_fewer, expanded| {
        LabelCounts {
            expanded,
            one_fewer,
            two_fewer: 0,
        }
        .forecast()
    };
    assert_eq!((forecast(2, 4), forecast(0, 3)), (8, 9));
    assert_eq!(forecast(1, 100), 100 * FULL_SEARCH_ACTIONS.len() as u64);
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
    let context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = shortest_at_max_quality(&context, &mut Statistics::default());
    assert!(result.is_ok());
    assert!(context.cached_quality_bound().is_none());
}

#[test]
fn horizon_and_contour_agree_on_random_crafts() {
    let mut rng = StdRng::seed_from_u64(0);
    let stop = AtomicFlag::new();
    let mut solved = 0;
    for _ in 0..12 {
        let (s, _) = random_craft(&mut rng, 7);
        let mut stats = Statistics::default();
        let mut context = SolveContext::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let horizon = match shortest_at_max_quality(&context, &mut stats) {
            Ok(solution) => solution,
            Err(NoAnswer::GaveUp(_)) => continue,
            Err(NoAnswer::Failed(error)) => panic!("{error:?}"),
        };
        let contour = contour::best_at_any_length(&mut context, &mut stats).unwrap();
        let score = |x: &Solution| (x.score.quality, x.score.steps, x.score.duration);
        assert_eq!(score(&horizon), score(&contour), "{s:?}");
        solved += 1;
    }
    assert!(solved > 6, "{solved} solved");
}
