//! The oracle has no search combos, bounds, passes or dominance.
use super::*;
use crate::tropical::ProgressReporter;
use crate::tropical::horizon::{self, HorizonResult};
use rustc_hash::FxHashMap;
use strum::IntoEnumIterator;

pub(super) type Rank = (u16, Reverse<u16>, Reverse<u16>, u16);

impl Score {
    pub(super) fn rank(self, target: u16) -> Rank {
        (
            self.quality.min(target),
            Reverse(self.steps),
            Reverse(self.duration),
            self.quality,
        )
    }
}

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
    for allow in [false, true] {
        settings.allow_non_max_quality_solutions = allow;
        let expected = if allow { optimum } else { full };
        let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let fixed = match horizon::shortest_at_max_quality(&context, &mut stats) {
            Ok(HorizonResult::Solved(winner)) => {
                let replayed = score(&sim, &winner.actions);
                assert_eq!(replayed, winner.score.rank(sim.max_quality));
                Some(replayed)
            }
            Ok(HorizonResult::Handoff) => None,
            Err(SolverException::NoSolution) => {
                assert_eq!(expected, None, "incorrect exclusion for {settings:?}");
                None
            }
            Err(e) => panic!("{e:?}"),
        };
        assert_eq!(fixed, full, "fixed length {settings:?}");
        for use_table in [false, true] {
            let context =
                SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
            let context = if use_table {
                // The table does not support the largest budgets.
                let supported = sim.max_cp <= 10_000 && sim.max_durability <= 1000;
                match context.quality_with_cp_and_durability(&mut stats) {
                    Ok(bound) => assert!(bound.has_table() || !supported),
                    Err(SolverException::NoSolution) => {
                        assert_eq!(optimum, None, "incorrect bound for {sim:?}");
                        continue;
                    }
                    Err(e) => panic!("{e:?}"),
                }
                context
            } else {
                context.without_table()
            };
            let best = super::solve(&context, &mut stats).unwrap();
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
fn both_solvers_match_the_simulator() {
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

// Without Basic Synthesis, the optimum needs a short Groundwork whose full gain saturates.
#[test]
fn a_short_groundwork_can_complete_a_saturated_craft() {
    use Action::*;
    let actions = [BasicTouch, MuscleMemory, Groundwork];
    compare(Settings {
        job_level: 100,
        max_cp: 45,
        max_durability: 19,
        max_progress: u16::MAX,
        max_quality: 40_085,
        base_progress: 52_042,
        base_quality: 10_834,
        allowed_actions: actions
            .into_iter()
            .fold(ActionMask::none(), ActionMask::add),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    });
}

#[test]
fn saturated_gains_match_the_simulator() {
    use Action::*;
    let actions = [
        MuscleMemory,
        Veneration,
        Groundwork,
        BasicSynthesis,
        BasicTouch,
        PreparatoryTouch,
        Innovation,
        MasterMend,
    ];
    for (base_progress, base_quality) in [
        (u16::MAX, 14_316),
        (9999, 9999),
        (7300, 300),
        (300, 9999_u16),
    ] {
        for max_durability in [15, 20, 40] {
            for max_progress in [
                base_progress.saturating_mul(5),
                35_000,
                u16::MAX - 1,
                u16::MAX,
            ] {
                for (max_cp, max_quality) in [(24, 0), (80, 30_000), (110, u16::MAX)] {
                    compare(Settings {
                        job_level: 100,
                        max_cp,
                        max_durability,
                        max_progress,
                        max_quality,
                        base_progress,
                        base_quality,
                        allowed_actions: actions.iter().fold(ActionMask::none(), |m, &a| m.add(a)),
                        backload_progress: false,
                        adversarial: false,
                        stellar_steady_hand_charges: 0,
                    });
                }
            }
        }
    }
}

#[test]
fn any_cp_and_durability_match_the_simulator() {
    use Action::*;
    let mask = |actions: &[Action]| actions.iter().fold(ActionMask::none(), |m, &a| m.add(a));
    let sim = Settings {
        job_level: 100,
        max_cp: 0,
        max_durability: 25,
        max_progress: 205,
        max_quality: 700,
        base_progress: 100,
        base_quality: 100,
        allowed_actions: ActionMask::none(),
        backload_progress: false,
        adversarial: false,
        stellar_steady_hand_charges: 0,
    };
    for max_cp in [2001, 6720, 6721, u16::MAX - 10, u16::MAX] {
        compare(Settings {
            max_cp,
            allowed_actions: mask(&[
                BasicSynthesis,
                BasicTouch,
                PreparatoryTouch,
                HeartAndSoul,
                TricksOfTheTrade,
            ]),
            ..sim
        });
    }
    for max_durability in [105, 1219, 1221, 10_001, u16::MAX] {
        for max_cp in [54, 130] {
            compare(Settings {
                max_cp,
                max_durability,
                allowed_actions: mask(&[
                    BasicSynthesis,
                    Groundwork,
                    BasicTouch,
                    MasterMend,
                    ImmaculateMend,
                ]),
                ..sim
            });
        }
    }
}

#[test]
fn charges_without_the_action_change_nothing() {
    let sim = Settings {
        job_level: 13,
        max_cp: 50,
        max_durability: 30,
        max_progress: 150,
        max_quality: 250,
        base_progress: 100,
        base_quality: 100,
        allowed_actions: ActionMask::regular(),
        backload_progress: false,
        adversarial: false,
        stellar_steady_hand_charges: 3,
    };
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
        let mut context =
            SolveContext::new(s, &stop, ProgressReporter::new(&|_| {}))?.without_table();
        let winner = best_at_any_length(&mut context, st)?;
        context.replay(winner)
    };
    assert_eq!(run(s, &mut stats), Ok(vec![Action::BasicSynthesis]));
    s.allow_non_max_quality_solutions = false;
    assert_eq!(run(s, &mut stats), Err(SolverException::NoSolution));
    stop.set();
    assert_eq!(run(s, &mut stats), Err(SolverException::Interrupted));
    assert_eq!(stats.bound_values, 0);
}

#[test]
fn a_macro_too_long_for_its_duration_is_an_error() {
    // Each use of Basic Synthesis adds 1 progress.
    let mut settings =
        crate::tropical::tests::settings(&[Action::BasicSynthesis, Action::ImmaculateMend]);
    let sim = &mut settings.simulator_settings;
    (sim.max_cp, sim.max_durability) = (4 * 112, u16::MAX);
    (sim.max_progress, sim.max_quality) = (22_000, 0);
    (sim.base_progress, sim.base_quality) = (1, 1);
    let stop = AtomicFlag::new();
    let context = SolveContext::new(settings, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let mut stats = Statistics::default();
    let result = super::solve(&context, &mut stats);
    assert_eq!(
        result.err(),
        Some(SolverException::SearchQueueCapacityExceeded)
    );
}
