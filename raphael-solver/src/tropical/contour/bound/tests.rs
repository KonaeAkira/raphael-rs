use super::{
    model::{Grid, Specialists},
    plan::Plan,
    schedule::Graph,
    *,
};
use crate::tropical::{CheckedSettings, tests::settings};

mod priced_examples {
    use super::*;
    use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
    use rustc_hash::FxHashMap;

    fn best_quality(
        sim: &crate::SolverSettings,
        state: SimulationState,
        best: &mut FxHashMap<SimulationState, Option<u16>>,
    ) -> Option<u16> {
        if let Some(&known) = best.get(&state) {
            return known;
        }
        let settings = &sim.simulator_settings;
        if state.is_final(settings) {
            return (state.progress >= settings.max_progress)
                .then_some(state.quality.min(settings.max_quality));
        }
        let answer = FULL_SEARCH_ACTIONS
            .iter()
            .filter_map(|&a| use_action_combo(sim, state, a).ok())
            .filter_map(|child| best_quality(sim, child, best))
            .max();
        best.insert(state, answer);
        answer
    }

    fn check_suffixes(settings: crate::SolverSettings) {
        let sim = &settings.simulator_settings;
        let mut best = FxHashMap::default();
        assert!(best_quality(&settings, SimulationState::new(sim), &mut best).is_some());
        let stop = AtomicFlag::new();
        let priced = Specialists::priced(sim).unwrap();
        for (cp_step, progress_scale) in [
            (1, policy::WIDTHS[0]),
            (2, policy::WIDTHS[1]),
            (2, policy::WIDTHS[2]),
            (2, 2 * policy::WIDTHS[2]),
        ] {
            let grid = Grid {
                cp_step,
                progress_scale,
            };
            for layers in [1, 3, 6] {
                let graph = Graph::compile(
                    CheckedSettings::new(settings).unwrap(),
                    &stop,
                    priced,
                    policy::GRAPH_LIMIT,
                )
                .unwrap();
                let table = Table::try_grid(&graph, grid, layers, &stop).unwrap();
                let table = Bound::new(graph.nodes, table, &mut Statistics::default());
                for (&s, &score) in &best {
                    if let Some(q) = score {
                        assert!(
                            table.upper(s) >= Some(u32::from(q)),
                            "{s:?} {sim:?} {progress_scale} {layers} {q}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn specialist_credit_preserves_legal_suffixes() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[
            BasicSynthesis,
            BasicTouch,
            RapidSynthesis,
            StellarSteadyHand,
            HastyTouch,
            DaringTouch,
            Veneration,
            Innovation,
            Manipulation,
            PrudentTouch,
            ByregotsBlessing,
        ]);
        let sim = &mut settings.simulator_settings;
        sim.base_quality = 101;
        sim.max_quality = 2000;
        let basic = sim.allowed_actions;
        let with_heart = basic
            .add(HeartAndSoul)
            .add(IntensiveSynthesis)
            .add(PreciseTouch)
            .add(TricksOfTheTrade);

        for backload_progress in [false, true] {
            for allowed_actions in [
                with_heart,
                basic.add(QuickInnovation),
                with_heart.add(QuickInnovation),
            ] {
                for (max_cp, max_durability, max_progress, base_progress) in
                    [(18, 25, 505, 101), (32, 30, 611, 113)]
                {
                    for stellar_steady_hand_charges in [1, 2, 3, 4] {
                        check_suffixes(crate::SolverSettings {
                            simulator_settings: Settings {
                                max_cp,
                                max_durability,
                                max_progress,
                                base_progress,
                                allowed_actions,
                                stellar_steady_hand_charges,
                                backload_progress,
                                ..settings.simulator_settings
                            },
                            ..settings
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn adversarial_bounds_cover_every_reachable_state() {
        use Action::*;
        for (max_cp, max_durability, max_progress, actions) in [
            (
                64,
                40,
                205,
                &[
                    BasicSynthesis,
                    BasicTouch,
                    StandardTouch,
                    AdvancedTouch,
                    Observe,
                    QuickInnovation,
                ][..],
            ),
            (
                90,
                30,
                505,
                &[
                    BasicSynthesis,
                    Groundwork,
                    PreparatoryTouch,
                    PreciseTouch,
                    TricksOfTheTrade,
                    HeartAndSoul,
                    GreatStrides,
                    ByregotsBlessing,
                    WasteNot,
                ],
            ),
        ] {
            let mut settings = crate::tropical::tests::settings(actions);
            let sim = &mut settings.simulator_settings;
            sim.adversarial = true;
            sim.max_cp = max_cp;
            sim.max_durability = max_durability;
            sim.max_progress = max_progress;
            sim.base_progress = 101;
            sim.base_quality = 101;
            sim.max_quality = 4000;
            check_suffixes(settings);
        }
    }
}

pub(super) fn small_plan() -> Plan {
    let mut settings = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    settings.simulator_settings.max_progress = 100;
    let stop = AtomicFlag::new();
    let graph = Graph::compile(
        CheckedSettings::new(settings).unwrap(),
        &stop,
        Specialists::Exact,
        policy::GRAPH_LIMIT,
    )
    .unwrap();
    let grid = Grid {
        cp_step: 1,
        progress_scale: policy::WIDTHS[0],
    };
    Plan::for_graph(&graph, grid, &stop).unwrap()
}

#[test]
fn cancellation_stops_planning() {
    let stop = AtomicFlag::new();
    stop.set();
    let specialist = [Action::BasicSynthesis, Action::HeartAndSoul];
    for actions in [&specialist[..1], &specialist] {
        let settings = CraftSettings::new(settings(actions)).unwrap();
        let error = PlannedBound::new(settings, &stop).err();
        assert_eq!(error, Some(SolverException::Interrupted));
    }
}

#[test]
fn a_state_that_cannot_finish_has_no_bound_at_any_target() {
    use Action::*;
    let stop = AtomicFlag::new();
    for target in [1000, u16::MAX - 1, u16::MAX] {
        for adversarial in [false, true] {
            let mut s = settings(&[BasicTouch, PreparatoryTouch, Innovation, BasicSynthesis]);
            let sim = &mut s.simulator_settings;
            // The craft needs five actions, and each takes 10 durability. The table lets CP pay
            // for durability, so the CP must be too low for that.
            (sim.max_progress, sim.max_cp, sim.max_durability) = (600, 90, 50);
            (sim.max_quality, sim.base_quality) = (target, 1446);
            sim.adversarial = adversarial;
            let state = SimulationState {
                durability: 40,
                ..SimulationState::new(sim)
            };
            let settings = CraftSettings::new(s).unwrap();
            let planned = PlannedBound::new(settings, &stop).unwrap();
            let (bound, _) = planned.build(&stop, &mut Statistics::default()).unwrap();
            let bound = bound.table().unwrap();
            for quality in [0, target / 2, target] {
                assert_eq!(bound.upper(SimulationState { quality, ..state }), None);
            }
        }
    }
}

#[test]
fn scalar_and_frozen_lookups_agree_on_both_sides_of_the_limit() {
    use Action::*;
    let mut settings = settings(&[BasicSynthesis, BasicTouch, Innovation, WasteNot, MasterMend]);
    // No macro reaches this quality, so a lookup returns it only if it reads no cell.
    let target = 10_000;
    settings.simulator_settings.max_quality = target;
    let sim = settings.simulator_settings;
    let stop = AtomicFlag::new();
    let progress: [u16; StateBlock::LEN] = std::array::from_fn(|i| 45 * i as u16);
    let quality: [u16; StateBlock::LEN] = std::array::from_fn(|i| 7 * i as u16);
    for cp_step in policy::QUANTA {
        let grid = Grid {
            cp_step,
            progress_scale: policy::WIDTHS[0],
        };
        let graph = Graph::compile(
            CheckedSettings::new(settings).unwrap(),
            &stop,
            Specialists::Exact,
            policy::GRAPH_LIMIT,
        )
        .unwrap();
        let table = Table::try_grid(&graph, grid, 1, &stop).unwrap();
        let bound = Bound::new(graph.nodes, table, &mut Statistics::default());
        let schedule = bound.table.schedule();
        // `Table::check` can notice a wrong phase only in a table with a phase that is not 0.
        let has_phase = |place: &Place| place.potential.phase != 0;
        assert_eq!(
            schedule.places.iter().flatten().any(has_phase),
            cp_step == 2
        );
        let (mut without_row, mut within, mut above) = (0, 0, 0);
        for &node in bound.nodes.by_id() {
            let state = |cp, i: usize| SimulationState {
                effects: node.effects,
                cp,
                progress: progress[i],
                quality: quality[i],
                ..SimulationState::new(&sim)
            };
            let Some(place) = bound.locate(node) else {
                assert!(bound.freeze(node.effects).is_none());
                assert_eq!(bound.upper(state(sim.max_cp, 0)), Some(target.into()));
                without_row += 1;
                continue;
            };
            let frozen = bound.freeze(node.effects).unwrap();
            for cp in 0..=sim.max_cp {
                let upper = frozen.upper(StatesAfter {
                    cp: i32x8::splat(cp.into()),
                    durability: i32x8::splat(sim.max_durability.into()),
                    progress: i32x8::new(progress.map(i32::from)),
                    quality: i32x8::new(quality.map(i32::from)),
                });
                let expected: [i32; StateBlock::LEN] =
                    std::array::from_fn(|i| bound.upper(state(cp, i)).map_or(-1, |v| v as i32));
                assert_eq!(upper.to_array(), expected, "{node:?} {cp}");
                let layer = schedule.budget.state(state(cp, 0), place.potential) as usize;
                if layer > place.row.limit() {
                    assert_eq!(expected, [i32::from(target); StateBlock::LEN]);
                    above += 1;
                } else {
                    // The other states may need less progress than the first column of the layer.
                    assert!(expected[0] < i32::from(target), "{node:?} {cp}");
                    within += 1;
                }
            }
        }
        assert!(
            without_row > 0 && within > 0 && above > 0,
            "{without_row} {within} {above}"
        );
    }
}
