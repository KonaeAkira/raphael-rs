//! The oracle has no search combos, bounds, proposals, dominance or interval state.
use super::*;
use crate::tropical::horizon::{HorizonResult, HorizonSolver};
use rustc_hash::FxHashMap;
use strum::IntoEnumIterator;

// Best finish from `x`, counting only the steps and the wait after `x`.
fn enumerate(
    sim: &Settings,
    x: SimulationState,
    seen: &mut FxHashMap<SimulationState, Option<Rank>>,
) -> Option<Rank> {
    if x.is_final(sim) {
        return (x.progress >= sim.max_progress).then_some((
            x.quality.min(sim.max_quality),
            Reverse(0),
            Reverse(0),
            x.quality,
        ));
    }
    if let Some(&known) = seen.get(&x) {
        return known;
    }
    let best = Action::iter()
        .filter_map(|a| {
            let y = x.use_action(a, Condition::Normal, sim).ok()?;
            let (capped, Reverse(steps), Reverse(wait), quality) = enumerate(sim, y, seen)?;
            let wait = wait + u16::from(a.time_cost());
            Some((capped, Reverse(steps + 1), Reverse(wait), quality))
        })
        .max();
    seen.insert(x, best);
    best
}

fn score(sim: &Settings, actions: &[Action]) -> Rank {
    let x = SimulationState::from_macro(sim, actions).unwrap();
    assert!(x.progress >= sim.max_progress);
    (
        x.quality.min(sim.max_quality),
        Reverse(actions.len().try_into().unwrap()),
        Reverse(actions.iter().map(|a| u16::from(a.time_cost())).sum()),
        x.quality,
    )
}

fn compare(sim: Settings) {
    let optimum = enumerate(&sim, SimulationState::new(&sim), &mut FxHashMap::default());
    let full = optimum.filter(|s| s.0 == sim.max_quality);
    let stop = AtomicFlag::new();
    let mut settings = SolverSettings {
        simulator_settings: sim,
        allow_non_max_quality_solutions: true,
    };
    let mut stats = Statistics::default();
    let query = Query::new(settings, &stop, &|_| {}).unwrap();
    let answer = HorizonSolver::solve(&query, &mut stats);
    let fixed = match answer {
        Ok(HorizonResult::Solved(winner)) => {
            let replayed = score(&sim, &winner.actions);
            assert_eq!(replayed, winner.score.rank(sim.max_quality));
            Some(replayed)
        }
        Ok(HorizonResult::Handoff) => None,
        Err(SolverException::NoSolution) => {
            assert_eq!(optimum, None, "incorrect progress exclusion for {sim:?}");
            None
        }
        Err(e) => panic!("{e:?}"),
    };
    assert_eq!(fixed, full, "fixed length {sim:?}");
    for allow in [false, true] {
        settings.allow_non_max_quality_solutions = allow;
        let expected = if allow { optimum } else { full };
        for use_table in [false, true] {
            let query = Query::new(settings, &stop, &|_| {}).unwrap();
            let query = if use_table {
                assert!(query.quality_bound(&mut stats).unwrap().has_table());
                query
            } else {
                query.without_table()
            };
            let best = ContourSolver::new(&query, &mut stats)
                .unwrap()
                .exhaustive(None)
                .finish(&mut stats)
                .unwrap();
            let answer = best.map(|w| {
                let replayed = score(&sim, &w.actions);
                assert_eq!(replayed, w.score.rank(sim.max_quality));
                replayed
            });
            assert_eq!(
                answer, expected,
                "all lengths {settings:?}, grid={}",
                use_table
            );
        }
    }
}

#[test]
fn both_passes_match_the_simulator_without_a_proposal() {
    // At level 13 the only repair is Master's Mend. Even unrestricted
    // enumeration of all legal actions is small at these CP budgets.
    for (cp, d) in [(0, 5), (18, 20), (43, 20), (95, 10)] {
        for (p, q) in [
            (1, 0),
            (1, 1),
            (100, 100),
            (101, 1),
            (150, 250),
            (201, 0),
            (201, 1),
        ] {
            for (backload_progress, adversarial) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                compare(Settings {
                    job_level: 13,
                    max_cp: cp,
                    max_durability: d,
                    max_progress: p,
                    max_quality: q,
                    base_progress: 100,
                    base_quality: 100,
                    allowed_actions: ActionMask::regular(),
                    backload_progress,
                    adversarial,
                    stellar_steady_hand_charges: 0,
                });
            }
        }
    }
}

#[test]
fn adversarial_search_matches_the_simulator() {
    use Action::*;
    let actions = [
        BasicSynthesis,
        BasicTouch,
        HastyTouch,
        PreparatoryTouch,
        Observe,
        GreatStrides,
        Innovation,
        ByregotsBlessing,
        StellarSteadyHand,
    ];
    for (max_cp, max_durability) in [(60, 30), (75, 40), (96, 40)] {
        for max_quality in [0, 450, 700, 1000, 5000] {
            for base_quality in [100, 137] {
                compare(Settings {
                    job_level: 100,
                    max_cp,
                    max_durability,
                    max_progress: 200,
                    max_quality,
                    base_progress: 100,
                    base_quality,
                    allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
                    backload_progress: false,
                    adversarial: true,
                    stellar_steady_hand_charges: 1,
                });
            }
        }
    }
}

// Groundwork loses half its progress when it costs more than the durability left, so
// rounding the durability of the search would change these results.
#[test]
fn any_durability_matches_the_simulator() {
    use Action::*;
    let actions = [
        BasicSynthesis,
        BasicTouch,
        Groundwork,
        WasteNot,
        MasterMend,
        Manipulation,
        ImmaculateMend,
        TrainedPerfection,
    ];
    let mut changed = 0;
    for max_durability in [1, 4, 11, 18, 19, 23, 32, 36] {
        for max_cp in [18, 88, 130] {
            for (max_progress, max_quality) in [(180, 0), (181, 100), (360, 200), (481, 300)] {
                let sim = Settings {
                    job_level: 100,
                    max_cp,
                    max_durability,
                    max_progress,
                    max_quality,
                    base_progress: 100,
                    base_quality: 100,
                    allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
                    adversarial: false,
                    backload_progress: false,
                    stellar_steady_hand_charges: 0,
                };
                compare(sim);
                let rounded = Settings {
                    max_durability: max_durability.next_multiple_of(5),
                    ..sim
                };
                let best =
                    |sim| enumerate(&sim, SimulationState::new(&sim), &mut FxHashMap::default());
                changed += usize::from(best(sim) != best(rounded));
            }
        }
    }
    assert!(changed > 0);
}

#[test]
fn opener_and_four_charges_retain_their_raw_scores() {
    use Action::*;
    let mut sim = Settings {
        job_level: 100,
        max_cp: 250,
        max_durability: 20,
        max_progress: 2000,
        max_quality: 65534,
        base_progress: 2000,
        base_quality: 2000,
        allowed_actions: ActionMask::none()
            .add(BasicSynthesis)
            .add(TrainedEye)
            .add(QuickInnovation)
            .add(HeartAndSoul)
            .add(TricksOfTheTrade),
        backload_progress: false,
        adversarial: false,
        stellar_steady_hand_charges: 0,
    };
    for cp in [229, 230, 249, 250] {
        sim.max_cp = cp;
        compare(sim);
    }
    sim.allowed_actions = ActionMask::none()
        .add(BasicSynthesis)
        .add(StellarSteadyHand)
        .add(RapidSynthesis)
        .add(HastyTouch)
        .add(DaringTouch);
    sim.max_cp = 0;
    sim.stellar_steady_hand_charges = 4;
    sim.max_progress = 10_000;
    sim.max_quality = 2000;
    compare(sim);
    sim.max_quality += 1;
    compare(sim);
}

#[test]
fn no_table_still_decides_the_threshold_and_allows_interruption() {
    let mut s = SolverSettings {
        simulator_settings: Settings {
            max_cp: 18,
            max_durability: 10,
            max_progress: 100,
            max_quality: 100,
            base_progress: 100,
            base_quality: 100,
            job_level: 7,
            allowed_actions: ActionMask::regular(),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        },
        allow_non_max_quality_solutions: true,
    };
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let run = |s, st: &mut Statistics| {
        let query = Query::new(s, &stop, &|_| {})?.without_table();
        query.replay(ContourSolver::solve(&query, st)?)
    };
    assert_eq!(run(s, &mut stats), Ok(vec![Action::BasicSynthesis]));
    s.allow_non_max_quality_solutions = false;
    assert_eq!(run(s, &mut stats), Err(SolverException::NoSolution));
    stop.set();
    assert_eq!(run(s, &mut stats), Err(SolverException::Interrupted));
    assert_eq!(stats.bound_values, 0);
}
