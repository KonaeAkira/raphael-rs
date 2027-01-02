use super::*;
use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    tropical::{
        horizon::{
            reward_in_steps::{
                Requirement,
                template_graph::{self, tests::graph},
            },
            tests::random_craft,
        },
        tests::settings,
    },
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};

const ACTIONS: [Action; 16] = [
    Action::BasicTouch,
    Action::PreparatoryTouch,
    Action::DelicateSynthesis,
    Action::Groundwork,
    Action::PrudentTouch,
    Action::WasteNot,
    Action::WasteNot2,
    Action::Veneration,
    Action::Innovation,
    Action::GreatStrides,
    Action::RapidSynthesis,
    Action::StellarSteadyHand,
    Action::HeartAndSoul,
    Action::TricksOfTheTrade,
    Action::QuickInnovation,
    Action::TrainedPerfection,
];

fn random_settings(rng: &mut StdRng) -> SolverSettings {
    let mut actions: Vec<_> = ACTIONS.choose_multiple(rng, 6).copied().collect();
    actions.extend([Action::BasicSynthesis, Action::MasterMend]);
    let mut s = settings(&actions);
    let sim = &mut s.simulator_settings;
    sim.max_cp = rng.random_range(20..=150);
    sim.max_durability = 5 * rng.random_range(2..=8);
    sim.max_progress = rng.random_range(50..=600);
    sim.max_quality = 60_000;
    sim.adversarial = rng.random();
    if actions.contains(&Action::StellarSteadyHand) {
        sim.stellar_steady_hand_charges = rng.random_range(1..=2);
    }
    s
}

/// Whether `BuffClasses` excludes the progress and the quality of `s`.
fn excluded(s: SolverSettings, requirement: Requirement) -> bool {
    let g = graph(s, requirement);
    let check = BuffClasses::new(&g).prove_max_quality_unreachable(&AtomicFlag::new());
    assert_ne!(check, MaxQualityCheck::Interrupted);
    check == MaxQualityCheck::Impossible(Impossible(()))
}

/// The best quality of the macros with at most `steps` steps.
fn best_quality(s: &SolverSettings, state: SimulationState, steps: u8) -> Option<u16> {
    if state.is_final(&s.simulator_settings) {
        return (state.progress >= s.max_progress()).then_some(state.quality);
    }
    FULL_SEARCH_ACTIONS
        .into_iter()
        .filter(|action| action.steps() <= steps)
        .filter_map(|action| {
            let after = use_action_combo(s, state, action).ok()?;
            best_quality(s, after, steps - action.steps())
        })
        .max()
}

#[test]
fn no_quality_of_a_legal_macro_is_excluded() {
    let mut rng = StdRng::seed_from_u64(0);
    let (mut checked, mut out_of_reach) = (0, 0);
    for _ in 0..120 {
        let mut s = random_settings(&mut rng);
        let Some(quality) = best_quality(&s, SimulationState::new(&s.simulator_settings), 6) else {
            continue;
        };
        for requirement in [Requirement::Progress, Requirement::Quality] {
            s.simulator_settings.max_quality = quality;
            assert!(!excluded(s, requirement), "{requirement:?} {s:?}");
            checked += 1;
            s.simulator_settings.max_quality = u16::MAX;
            out_of_reach += usize::from(excluded(s, requirement));
        }
    }
    assert!(
        checked > 120 && out_of_reach > checked / 2,
        "{out_of_reach} of {checked}"
    );
}

#[test]
fn no_quality_of_a_random_macro_is_excluded() {
    let mut rng = StdRng::seed_from_u64(3);
    let mut higher = 0;
    for i in 0..60 {
        let (mut s, actions) = random_craft(&mut rng, 6 + i % 10);
        let sim = &mut s.simulator_settings;
        sim.backload_progress = false;
        if i % 3 == 0 {
            // Only macros without a touch after the first progress are legal.
            sim.backload_progress = true;
            (sim.max_progress, sim.max_quality) = (u16::MAX, u16::MAX);
            let start = SimulationState::new(sim);
            let last = actions.iter().fold(start, |state, &action| {
                use_action_combo(&s, state, action).unwrap_or(state)
            });
            if last.progress == 0 {
                continue;
            }
            let sim = &mut s.simulator_settings;
            (sim.max_progress, sim.max_quality) = (last.progress, last.quality);
        }
        for requirement in [Requirement::Progress, Requirement::Quality] {
            assert!(
                !excluded(s, requirement),
                "{requirement:?} {s:?} {actions:?}"
            );
            let mut higher_max_quality = s;
            higher_max_quality.simulator_settings.max_quality = 4 * s.max_quality().max(1000);
            higher += usize::from(excluded(higher_max_quality, requirement));
        }
    }
    assert!(higher > 60, "{higher}");
}

#[test]
fn an_interrupted_check_excludes_nothing() {
    let g = graph(settings(&[Action::BasicSynthesis]), Requirement::Progress);
    let stop = AtomicFlag::new();
    stop.set();
    assert_eq!(
        BuffClasses::new(&g).prove_max_quality_unreachable(&stop),
        MaxQualityCheck::Interrupted
    );
}

#[test]
fn adversarial_mode_has_the_moves_of_normal_mode() {
    // `ACTIONS` has no touch combos. If only the first touch of a combo can be Poor, the combo has
    // one outcome and gains less than in normal mode.
    let mut rng = StdRng::seed_from_u64(2);
    let mut pairs = 0;
    for i in 0..40 {
        let mut s = random_settings(&mut rng);
        let requirement = [Requirement::Progress, Requirement::Quality][i % 2];
        let [normal, adversarial] = [false, true].map(|adversarial| {
            s.simulator_settings.adversarial = adversarial;
            let g = graph(s, requirement);
            pairs += template_graph::tests::pairs(&g);
            let keys = Partition::new(&g).keys;
            let moves = BuffClasses::new(&g).moves.into_iter().map(|moves| {
                let moves = moves.into_iter().map(|m| (keys[m.child], m.term));
                moves.collect::<Vec<_>>()
            });
            std::iter::zip(keys.clone(), moves).collect::<FxHashMap<_, _>>()
        });
        assert_eq!(normal.len(), adversarial.len());
        for (key, moves) in &normal {
            let others = &adversarial[key];
            assert_eq!(moves.len(), others.len(), "{s:?}");
            assert!(moves.iter().all(|m| others.contains(m)), "{s:?}");
        }
    }
    assert!(pairs > 1000, "{pairs}");
}

#[test]
fn fewer_moves_do_not_lower_the_value() {
    let mut rng = StdRng::seed_from_u64(1);
    let (mut finite, mut fewer) = (0, 0);
    for _ in 0..40 {
        let g = graph(random_settings(&mut rng), Requirement::Progress);
        let kept = BuffClasses::new(&g);
        let partition = Partition::new(&g);
        let moves = partition.moves().into_iter().map(Iterator::collect);
        let moves = moves.collect();
        let all = BuffClasses { graph: &g, moves };
        let count = |classes: &BuffClasses| classes.moves.iter().map(Vec::len).sum::<usize>();
        fewer += usize::from(count(&kept) < count(&all));
        for _ in 0..8 {
            // CP, durability, gain, three charges and three buffs.
            let highest = [90, 900, 60, 3000, 3000, 3000, 900, 300, 300];
            let prices = ClassPrices {
                values: highest.map(|highest| rng.random_range(0..=highest)),
                denominator: 3,
            };
            let [expected, value] = [&all, &kept].map(|c| match c.value(&prices).unwrap() {
                Value::Finite(value, walk) => {
                    assert_eq!(value, prices.value(walk).unwrap());
                    Some(value)
                }
                Value::Unbounded(walks) => {
                    assert!(!walks.is_empty());
                    for walk in walks {
                        assert!(prices.value(walk).unwrap() > 0);
                    }
                    None
                }
            });
            // An unbounded value is above every other one.
            let above = value.is_none_or(|value| expected.is_some_and(|e| value >= e));
            assert!(above, "{value:?} {expected:?}");
            finite += usize::from(value.is_some());
        }
    }
    assert!(finite > 40 && fewer > 20, "{finite} {fewer}");
}

#[test]
fn a_loop_that_breaks_even_is_bounded() {
    let g = graph(settings(&[]), Requirement::Progress);
    let gain = Move {
        child: 0,
        term: Holdings::new(10, [0; 9]) / CP.powi(7),
    };
    let classes = BuffClasses {
        graph: &g,
        moves: vec![vec![gain]],
    };
    let value = |price| {
        let prices = ClassPrices::new([price, 0, 0, 0, 0, 0, 0, 0, 0], 7);
        classes.value(&prices.unwrap()).unwrap()
    };
    assert!(matches!(value(10), Value::Finite(0, _)));
    assert!(matches!(value(9), Value::Unbounded(walks) if walks == [gain.term]));
}

#[test]
fn every_loop_is_found_once() {
    let to = |child, cp| {
        let term = CP.powi(cp);
        Some(Move { child, term })
    };
    // Classes 0 and 4 lead to the loop of 1 and 2, and class 3 is a loop of its own.
    let best = [to(1, 1), to(2, 2), to(1, 3), to(3, 4), to(2, 5), None];
    assert_eq!(find_loops(&best).unwrap(), [CP.powi(5), CP.powi(4)]);
    assert!(find_loops(&[to(1, 1), None]).unwrap().is_empty());
}

#[test]
fn numbers_that_do_not_fit_are_errors() {
    let limit = i64::from(u32::MAX);
    assert!(ClassPrices::new([limit; 9], limit + 1).is_err());
    assert!(ClassPrices::new([limit + 1; 9], limit).is_err());
    let prices = ClassPrices::new([limit; 9], limit).unwrap();
    let g = graph(settings(&[]), Requirement::Progress);
    // Class 0 leads to class 1, which leads to class 2. The value of class 0 is the first sum
    // that does not fit.
    for (coefficient, price_fits) in [(i32::MAX, true), (i32::MIN, false)] {
        let term = Holdings::new(coefficient, [0; 9]);
        assert!(prices.value(term).is_ok());
        assert_eq!(prices.value(term * CP.powi(-1)).is_ok(), price_fits);
        assert!(join(term, term).is_err());
        let to = |child| vec![Move { child, term }];
        let classes = BuffClasses {
            graph: &g,
            moves: vec![to(1), to(2), Vec::new()],
        };
        assert_eq!(classes.value(&prices).is_err(), coefficient > 0);
    }
}

#[test]
fn the_last_action_can_overdraw_durability() {
    let mut s = settings(&[Action::BasicSynthesis]);
    // The second synthesis starts with 5 durability.
    s.simulator_settings.max_durability = 15;
    let sim = &s.simulator_settings;
    let end = [Action::BasicSynthesis; 2]
        .into_iter()
        .fold(SimulationState::new(sim), |state, action| {
            state.use_action(action, Condition::Normal, sim).unwrap()
        });
    assert!(end.durability == 0 && end.progress > 0);
    s.simulator_settings.max_quality = 0;
    for (max_progress, out_of_reach) in [(end.progress, false), (end.progress + 1, true)] {
        s.simulator_settings.max_progress = max_progress;
        assert_eq!(excluded(s, Requirement::Quality), out_of_reach);
    }
}

#[test]
fn small_crafts_have_the_expected_bound() {
    use Action::*;
    // One synthesis covers the progress. The bound counts every touch at 10 Inner Quiet, which
    // doubles its quality.
    for (actions, max_cp, max_durability, quality) in [
        // The last action can overdraw 5 durability, so there is enough for one touch.
        (&[BasicSynthesis, BasicTouch][..], 90, 15, 200),
        (&[BasicSynthesis, PreciseTouch, HeartAndSoul], 90, 40, 300),
        // Two uses of Innovation cover the eight touches.
        (&[BasicSynthesis, BasicTouch, Innovation], 180, 90, 2400),
        // Quick Innovation raises only one of the two touches.
        (&[BasicSynthesis, BasicTouch, QuickInnovation], 36, 40, 500),
        (
            &[RapidSynthesis, BasicTouch, StellarSteadyHand],
            18,
            40,
            200,
        ),
        (
            &[BasicSynthesis, PreparatoryTouch, TrainedPerfection],
            40,
            10,
            400,
        ),
    ] {
        let mut s = settings(actions);
        s.simulator_settings = Settings {
            max_cp,
            max_durability,
            max_progress: 121,
            max_quality: 60_000,
            stellar_steady_hand_charges: actions.contains(&StellarSteadyHand).into(),
            ..s.simulator_settings
        };
        // The bound counts every touch as Normal, so it is the same in adversarial mode.
        for adversarial in [false, true] {
            s.simulator_settings.adversarial = adversarial;
            for (max_quality, out_of_reach) in [(quality, false), (quality + 1, true)] {
                s.simulator_settings.max_quality = max_quality;
                let result = excluded(s, Requirement::Progress);
                assert_eq!(
                    result, out_of_reach,
                    "adversarial: {adversarial}, {actions:?}"
                );
            }
        }
    }
}
