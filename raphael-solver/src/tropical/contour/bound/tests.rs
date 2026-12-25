use super::*;
use crate::tropical::tests::settings;
use rand::{Rng, SeedableRng, rngs::StdRng};

#[test]
fn a_faster_cycle_can_still_certify_a_progress_band() {
    let rows: Vec<_> = (0..5)
        .map(|i| {
            let (gain, delay) = if i == 0 { (0, 5) } else { (9, 10) };
            Row {
                original: NodeId(i),
                limit: 419,
                arcs: Moves {
                    single: vec![Arc {
                        child: RowId(((i + 1) % 5) as u32),
                        start: delay,
                        gain,
                        delay,
                        quality: 0,
                    }],
                    either: Vec::new(),
                },
            }
        })
        .collect();
    let bound = ProgressBound::certify(&rows, 2, &AtomicFlag::new()).unwrap();
    assert!(bound.rate * 45 >= 8 * 36);
    // At tick zero even rate 9 appears tight. At 108 it needs all 120 lanes.
    assert!(bound.band(419, 108, 112).width() < 120);
}

#[test]
fn cancellation_abandons_strip_construction() {
    let stop = AtomicFlag::new();
    stop.set();
    assert!(strips(&[], 419, 112, 2, &stop).is_err());
}

#[test]
fn progress_price_must_cover_a_cycle_before_dropping_columns() {
    let rows = [Row {
        original: NodeId(0),
        limit: 0,
        arcs: Moves {
            single: vec![Arc {
                child: RowId(0),
                start: 0,
                gain: 3,
                delay: 8,
                quality: 0,
            }],
            either: Vec::new(),
        },
    }];
    let mut credit = [0];
    // At rate 2, each trip around the loop still gains 8 * 3 - 2 * 8.
    assert!(ProgressBound::sweep(&rows, &mut credit, 2));
    assert_eq!(credit, [8]);
    assert!(ProgressBound::sweep(&rows, &mut credit, 2));
    assert_eq!(credit, [16]);
    for rate in [3, 4] {
        assert!(!ProgressBound::sweep(&rows, &mut credit, rate));
        assert_eq!(credit, [16]);
    }
}

#[test]
fn read_cell_distinguishes_missing_lanes_from_zero() {
    let strip = Strip::unaligned(3, 0);
    let cell = |demand| Lookup {
        row: RowId(0),
        demand,
        earned: 0,
    };
    assert_eq!(read_cell(&[], 0, strip, cell(2), 13), Some(13));
    assert_eq!(read_cell(&[], 0, strip, cell(3), 13), None);
    let one = Strip::unaligned(3, 1);
    assert_eq!(read_cell(&[65522], 0, one, cell(3), 13), Some(0));
}

#[test]
fn read_cell_reports_a_deficit_and_keeps_raw_quality() {
    let strip = Strip::unaligned(0, 1);
    let cell = |earned| Lookup {
        row: RowId(0),
        demand: 0,
        earned,
    };
    assert_eq!(read_cell(&[0], 0, strip, cell(0), 0), None);
    assert_eq!(
        read_cell(&[65535], 0, strip, cell(65535), 65535),
        Some(131070)
    );
}

#[test]
fn read_cell_subtracts_the_strip_origin_before_adding_the_row_offset() {
    let values = [0, 0, 0, 65534, 65535];
    let lo = usize::MAX - 1;
    let strip = Strip::unaligned(lo, 2);
    let cell = |demand| Lookup {
        row: RowId(1),
        demand,
        earned: 4,
    };
    assert_eq!(read_cell(&values, 1, strip, cell(lo), 5), Some(8));
    assert_eq!(read_cell(&values, 1, strip, cell(usize::MAX), 5), Some(9));
}

#[test]
fn shifted_budget_covers_refunds_and_zero_balance() {
    for step in [1, 2] {
        let b = Budget {
            num: 17,
            den: 2,
            grid: Grid {
                cp_step: step,
                progress_scale: 300,
            },
            base: 100,
            extra: 0,
            refund: 1,
            specialists: Specialists::Exact,
        };
        let m = step * b.den;
        for i in 0..m {
            for j in 0..m {
                for cp in [-20, 0, 7, 18, 25] {
                    for d in 0..=4 {
                        let raw = cp * b.den + d * b.num;
                        for c in raw.max(0)..=raw.max(0) + m {
                            let next = (c + i) / m - b.cost(cp, d, i - j);
                            assert!(next >= (c - raw + j) / m);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn active_rows_reorder_nodes_and_keep_discovery_order_at_ties() {
    let active = BudgetSchedule::active(&[10, -1, 5, 9, 5]);
    assert_eq!(active, [NodeId(0), NodeId(3), NodeId(2), NodeId(4)]);
}

#[test]
fn packing_keeps_rows_on_both_sides_of_the_u16_boundary_distinct() {
    let last = usize::from(u16::MAX);
    let nodes: Vec<_> = (0..=last + 1).map(NodeId).collect();
    let sim = crate::tropical::tests::settings(&[]).simulator_settings;
    let grid = Grid {
        cp_step: 1,
        progress_scale: policy::WIDTHS[0],
    };
    let schedule = BudgetSchedule {
        budget: Budget::new(&sim, grid, Specialists::Exact),
        phase: vec![0; nodes.len()],
        offset: vec![0; nodes.len()],
        root_budget: 0,
    };
    let vertices = schedule.vertices(&nodes[..=last]).unwrap();
    assert_eq!(vertices[last].row, Some(RowId(u32::from(u16::MAX))));
    assert_eq!(vertices[last + 1].row, None);
    let vertices = schedule.vertices(&nodes).unwrap();
    assert_eq!(vertices[0].row, Some(RowId(0)));
    assert_eq!(vertices[last + 1].row.map(usize::from), Some(last + 1));
}

#[test]
fn packed_updates_match_a_cell_at_a_time_across_strip_boundaries() {
    // Include zero padding, values just below the bias and sums that saturate.
    let bias = u16::MAX - 100;
    let src = [0, 1, 12, 65500, 65535, 0, 3, 8, 3, 99, 8, 0, 65534, 9, 0, 5];
    for (low, from) in [(0, 0), (8, 0), (8, 8), (16, 8)] {
        for gain in [0, 1, 3, 8, 11, 24] {
            for quality in [0, 1, 100] {
                let arc = Arc {
                    start: 0,
                    delay: 1,
                    child: RowId(0),
                    gain,
                    quality,
                };
                let mut dst = [7; 24];
                let mut expected = dst;
                for (i, cell) in expected.iter_mut().enumerate() {
                    let demand = low + i;
                    let remaining = demand.saturating_sub(usize::from(gain));
                    if remaining < from {
                        *cell = u16::MAX;
                    } else if let Some(&suffix) = src.get(remaining - from) {
                        let terminal = gain > 0 && remaining == 0;
                        let value = suffix.max(if terminal { bias } else { 0 });
                        *cell = (*cell).max(value.saturating_add(quality));
                    }
                }
                let to = Strip::covering(low, low + dst.len() - 1);
                let source = Strip::covering(from, from + src.len() - 1);
                relax_strip(&mut dst, to, &src, source, &arc, bias);
                assert_eq!(
                    dst, expected,
                    "low={low}, from={from}, gain={gain}, quality={quality}"
                );
            }
        }
    }
}

fn check_blocks(allowed_actions: ActionMask, adversarial: bool) {
    let stop = AtomicFlag::new();
    let mut settings = crate::tropical::tests::settings(&[]);
    let sim = &mut settings.simulator_settings;
    sim.max_cp = 120;
    sim.max_durability = 40;
    sim.max_progress = 5000;
    sim.max_quality = 6000;
    sim.base_progress = 250;
    sim.base_quality = 250;
    sim.job_level = 100;
    sim.allowed_actions = allowed_actions;
    sim.adversarial = adversarial;
    let graph = Graph::compile(
        CheckedSettings::new(settings).unwrap(),
        &stop,
        Specialists::Exact,
    )
    .unwrap()
    .unwrap();
    let grid = Grid {
        cp_step: 1,
        progress_scale: policy::WIDTHS[0],
    };
    let exact = graph.try_grid(grid, 1, &stop).unwrap();
    let origins = &exact.schedule.layout.blocks.origins;
    for size in [2, 3, 6] {
        let table = graph.try_grid(grid, size, &stop).unwrap();
        let blocks = &table.schedule.layout.blocks;
        let mut expected = vec![0; table.values.len()];
        for (t, strip) in exact.schedule.strips.iter().enumerate() {
            let b = blocks.index(t);
            let block = blocks.strips[b];
            for (i, &value) in exact.values[origins[t]..origins[t + 1]].iter().enumerate() {
                let demand = strip.lo() + i % strip.width();
                let slot =
                    blocks.origins[b] + i / strip.width() * block.width() + demand - block.lo();
                expected[slot] = value.max(expected[slot]);
            }
        }
        assert!(table.values == expected, "{size} layers");
        // Read every cell, and one past each end of its strip.
        let mut outside = 0;
        for (t, strip) in exact.schedule.strips.iter().enumerate() {
            let block = blocks.strips[blocks.index(t)];
            outside += usize::from(block.lo() < strip.lo());
            for row in 0..exact.schedule.layout.live[t] {
                for demand in strip.lo().saturating_sub(1)..=strip.lo() + strip.width() {
                    let cell = || Lookup {
                        row: RowId(row as u32),
                        demand,
                        earned: 0,
                    };
                    let value = exact.read(t, cell());
                    assert!(table.read(t, cell()) >= value, "{size} {t} {row} {demand}");
                }
            }
        }
        assert!(outside > 0);
    }
}

#[test]
fn a_block_stores_the_maximum_of_its_layers() {
    check_blocks(ActionMask::regular(), false);
}

// The longest delay here belongs to Preparatory Touch when Poor can hit it. The combo
// of Basic Touch and Standard Touch replaces it everywhere else.
#[test]
fn blocks_keep_the_layers_that_only_a_pair_reads() {
    use Action::*;
    let actions = [
        BasicSynthesis,
        BasicTouch,
        StandardTouch,
        PreparatoryTouch,
        WasteNot,
    ];
    let mask = actions.iter().fold(ActionMask::none(), |m, &a| m.add(a));
    check_blocks(mask, true);
}

mod priced_examples {
    use super::*;
    use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
    use rustc_hash::FxHashMap;

    #[test]
    fn price_specialists_only_when_the_exact_table_does_not_fit() {
        let stop = AtomicFlag::new();
        let mut settings = crate::tropical::tests::settings(&[]);
        let sim = &mut settings.simulator_settings;
        sim.max_cp = 600;
        sim.max_quality = 20000;
        sim.base_progress = 250;
        sim.base_quality = 250;
        sim.allowed_actions = ActionMask::regular().add(Action::HeartAndSoul);
        let priced = Specialists::priced(sim).unwrap();
        sim.stellar_steady_hand_charges = 3;
        for (max_progress, expected) in [(2500, Specialists::Exact), (16000, priced)] {
            settings.simulator_settings.max_progress = max_progress;
            let bound = Bound::construct(
                CheckedSettings::new(settings).unwrap(),
                &stop,
                &mut Statistics::default(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(bound.graph.relaxation, expected);
            assert!(bound.table.schedule.layout.blocks.layers.get() > 1);
        }
    }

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
        ] {
            let grid = Grid {
                cp_step,
                progress_scale,
            };
            for layers in [1, 3, 6] {
                let graph = Graph::compile(CheckedSettings::new(settings).unwrap(), &stop, priced)
                    .unwrap()
                    .unwrap();
                let table = graph.try_grid(grid, layers, &stop).unwrap();
                let table = graph.finish(table, &mut Statistics::default());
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

#[test]
fn a_layout_whose_size_overflows_does_not_fit() {
    let layout = |slot| Layout {
        states: 0,
        live: Vec::new(),
        window: vec![slot; 2],
        blocks: Blocks {
            layers: 2.try_into().unwrap(),
            strips: Vec::new(),
            origins: vec![0],
        },
    };
    assert!(layout(1).fitting().is_some());
    // Two slots of this size add up to 0 if the sum wraps.
    assert!(layout(1 << (usize::BITS - 1)).fitting().is_none());
}

#[test]
fn budget_and_demand_match_integer_division() {
    let mut rng = StdRng::seed_from_u64(0);
    let mut sim = settings(&[]).simulator_settings;
    for actions in [
        ActionMask::all(),
        ActionMask::all().remove(Action::ImmaculateMend),
        ActionMask::all().remove(Action::Manipulation),
        ActionMask::none().add(Action::MasterMend),
        ActionMask::none(),
    ] {
        sim.allowed_actions = actions;
        for max_durability in [1, 10, 37, 100] {
            sim.max_durability = max_durability;
            for (cp_step, progress_scale) in policy::QUANTA
                .into_iter()
                .flat_map(|q| policy::WIDTHS.map(|w| (q, w)))
            {
                sim.base_progress = rng.random_range(1..=9999);
                let grid = Grid {
                    cp_step,
                    progress_scale,
                };
                let specialists = Specialists::priced(&sim).unwrap_or(Specialists::Exact);
                for specialists in [Specialists::Exact, specialists] {
                    let budget = Budget::new(&sim, grid, specialists);
                    for _ in 0..1000 {
                        let effects = Effects::new()
                            .with_inner_quiet(rng.random_range(0..=10))
                            .with_manipulation(rng.random_range(0..=8))
                            .with_trained_perfection_available(rng.random())
                            .with_heart_and_soul_available(rng.random())
                            .with_quick_innovation_available(rng.random());
                        let state = SimulationState {
                            cp: rng.random_range(0..=2000),
                            durability: rng.random_range(0..=max_durability),
                            effects,
                            ..SimulationState::new(&sim)
                        };
                        let phase = budget.phase(effects);
                        let perfection = 4 * i32::from(effects.trained_perfection_available());
                        let units = i32::from(state.durability.div_ceil(5) + 1)
                            + i32::from(effects.manipulation())
                            + perfection;
                        let cp = i32::from(state.cp);
                        let all = cp + 20 * i32::from(effects.heart_and_soul_available());
                        let expected = budget.cost(
                            cp + specialists.credit(effects),
                            units,
                            all * budget.extra / budget.refund + phase,
                        );
                        assert_eq!(budget.state(state, phase), expected, "{state:?}");
                    }
                    let column = u32::from(sim.base_progress) * progress_scale as u32;
                    for progress in 0..=u16::MAX {
                        let expected = (u32::from(progress) * 1000).div_ceil(column);
                        assert_eq!(budget.demand(i32::from(progress)), expected as i32);
                    }
                }
            }
        }
    }
}
