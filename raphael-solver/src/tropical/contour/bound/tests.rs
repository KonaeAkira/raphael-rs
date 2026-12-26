use super::*;
use crate::tropical::tests::settings;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::cell::RefCell;

#[test]
fn read_cell_distinguishes_missing_lanes_from_zero() {
    let strip = Strip::unaligned(3, 0);
    let cell = |demand| Lookup {
        row: ActiveRow {
            id: RowId(0),
            limit: 0,
        },
        demand,
        earned: 0,
    };
    assert_eq!(
        read_cell(&[], 0, strip, cell(2), Scale { target: 13 }),
        Some(13)
    );
    assert_eq!(
        read_cell(&[], 0, strip, cell(3), Scale { target: 13 }),
        None
    );
    let one = Strip::unaligned(3, 1);
    assert_eq!(
        read_cell(&[Code(65522)], 0, one, cell(3), Scale { target: 13 }),
        Some(0)
    );
}

#[test]
fn read_cell_reports_a_craft_that_cannot_finish_and_keeps_raw_quality() {
    let strip = Strip::unaligned(0, 1);
    let cell = |earned| Lookup {
        row: ActiveRow {
            id: RowId(0),
            limit: 0,
        },
        demand: 0,
        earned,
    };
    for target in [0, 1000, u16::MAX] {
        let read = |code, earned| read_cell(&[code], 0, strip, cell(earned), Scale { target });
        assert_eq!(read(Code::CANNOT_FINISH, 0), None);
        assert_eq!(read(Code::CANNOT_FINISH, u32::from(target)), None);
        assert_eq!(read(Code::TARGET, 65535), Some(65535 + u32::from(target)));
    }
}

#[test]
fn read_cell_subtracts_the_strip_origin_before_adding_the_row_offset() {
    let values = [0, 0, 0, 65534, 65535].map(Code);
    let lo = usize::MAX - 1;
    let strip = Strip::unaligned(lo, 2);
    let cell = |demand| Lookup {
        row: ActiveRow {
            id: RowId(1),
            limit: 0,
        },
        demand,
        earned: 4,
    };
    assert_eq!(
        read_cell(&values, 1, strip, cell(lo), Scale { target: 5 }),
        Some(8)
    );
    assert_eq!(
        read_cell(&values, 1, strip, cell(usize::MAX), Scale { target: 5 }),
        Some(9)
    );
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
    assert_eq!(
        active,
        [
            (NodeId(0), 10),
            (NodeId(3), 9),
            (NodeId(2), 5),
            (NodeId(4), 5)
        ]
    );
}

#[test]
fn packing_keeps_rows_on_both_sides_of_the_u16_boundary_distinct() {
    let last = usize::from(u16::MAX);
    let nodes: Vec<_> = (0..=last + 1).map(|i| (NodeId(i), 0)).collect();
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
    let id = |vertices: &[Vertex], i: usize| vertices[i].row.map(|row| row.id);
    let vertices = schedule.vertices(&nodes[..=last]).unwrap();
    assert_eq!(id(&vertices, last), Some(RowId(u32::from(u16::MAX))));
    assert_eq!(id(&vertices, last + 1), None);
    let vertices = schedule.vertices(&nodes).unwrap();
    assert_eq!(id(&vertices, 0), Some(RowId(0)));
    assert_eq!(id(&vertices, last + 1).map(usize::from), Some(last + 1));
}

#[test]
fn packed_updates_match_a_cell_at_a_time_across_strip_boundaries() {
    // Include states that cannot finish and sums that saturate.
    let row = [
        5, 12, 65500, 65535, 6, 8, 7, 99, 8, 65534, 9, 6, 5, 70, 7, 6,
    ];
    for finishable in [0, 3, 8, 12, 16] {
        let mut src = row;
        src[finishable..].fill(0);
        // At the first target, the lowest code is 5, which is also the smallest one in `row`.
        for target in [u16::MAX - 5, u16::MAX] {
            check_packed_updates(src, target);
        }
    }
}

fn check_packed_updates(src: [u16; 16], target: u16) {
    let finish = Scale { target }.finish();
    let start: [u16; 24] = std::array::from_fn(|i| if i % 3 == 0 { 7 } else { 0 });
    // Each earlier case: `low`, the source strip, the arc and the expected cells.
    let mut others: Vec<(usize, Strip, Arc, [u16; 24])> = Vec::new();
    for (low, from) in [(0, 0), (8, 0), (8, 8), (16, 8)] {
        for gain in [0, 1, 3, 8, 11, 24] {
            for quality in [0, 1, 100] {
                let arc = Arc {
                    start: 0,
                    delay: NonZeroU16::MIN,
                    child: FillRow(0),
                    gain,
                    quality,
                };
                let mut dst = start.map(Code);
                let mut expected = start;
                for (i, cell) in expected.iter_mut().enumerate() {
                    let demand = low + i;
                    let remaining = demand.saturating_sub(usize::from(gain));
                    if remaining < from {
                        *cell = u16::MAX;
                    } else if let Some(&suffix) = src.get(remaining - from) {
                        let terminal = gain > 0 && remaining == 0;
                        let value = suffix.max(if terminal { finish.0 } else { 0 });
                        if value != 0 {
                            *cell = (*cell).max(value.saturating_add(quality));
                        }
                    }
                }
                let to = Strip::covering(low, low + dst.len() - 1);
                let source = Strip::covering(from, from + src.len() - 1);
                let row = SourceRow {
                    strip: source,
                    cells: &src.map(Code),
                };
                others.push((low, source, arc, expected));
                for (_, strip, other, cells) in others.iter().filter(|other| other.0 == low) {
                    let mut raised = start.map(Code);
                    let a = OutcomeRow::new(to, row, &arc, finish);
                    let b = OutcomeRow::new(
                        to,
                        SourceRow {
                            strip: *strip,
                            ..row
                        },
                        other,
                        finish,
                    );
                    raise_to_smaller(raised.as_chunks_mut().0, &a, &b);
                    let smaller = std::array::from_fn(|i| Code(expected[i].min(cells[i])));
                    assert_eq!(
                        raised, smaller,
                        "low={low}, from={from}, {gain} {}",
                        other.gain
                    );
                }
                relax_strip(&mut dst, to, row, &arc, finish);
                assert_eq!(
                    dst,
                    expected.map(Code),
                    "low={low}, from={from}, gain={gain}, quality={quality}"
                );
            }
        }
    }
}

#[test]
fn a_scale_covers_every_quality_up_to_its_target() {
    for target in [0, 1, 1000, u16::MAX - 1, u16::MAX] {
        let scale = Scale { target };
        // Only the largest target has no room for `CANNOT_FINISH`.
        let excess = u32::from(target == u16::MAX);
        assert_eq!(scale.quality(Code::CANNOT_FINISH), None);
        assert_eq!(scale.quality(Code::TARGET), Some(u32::from(target)));
        for quality in 0..=target {
            let bound = scale.quality(scale.finish().before(quality)).unwrap();
            assert_eq!(bound, (u32::from(quality) + excess).min(u32::from(target)));
        }
    }
}

fn check_blocks(allowed_actions: ActionMask, max_progress: u16, adversarial: bool) {
    let stop = AtomicFlag::new();
    let mut settings = crate::tropical::tests::settings(&[]);
    let sim = &mut settings.simulator_settings;
    sim.max_cp = 120;
    sim.max_durability = 40;
    sim.max_progress = max_progress;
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
        policy::GRAPH_LIMIT,
    )
    .unwrap();
    let grid = Grid {
        cp_step: 1,
        progress_scale: policy::WIDTHS[0],
    };
    let exact = graph.try_grid(grid, 1, &stop).unwrap();
    let origins = &exact.blocks.origins;
    for (t, strip) in exact.schedule.strips.iter().enumerate() {
        for row in exact.values[origins[t]..origins[t + 1]].chunks(strip.width()) {
            // The cells that can finish come first. Formal verification of the shortcut in
            // `combine` needs this order.
            assert!(row.is_sorted_by_key(|&code| code == Code::CANNOT_FINISH));
        }
    }
    for size in [2, 3, 6] {
        let table = graph.try_grid(grid, size, &stop).unwrap();
        let blocks = &table.blocks;
        let mut expected = vec![Code::CANNOT_FINISH; table.values.len()];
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
            for row in 0..(origins[t + 1] - origins[t]) / strip.width() {
                for demand in strip.lo().saturating_sub(1)..=strip.lo() + strip.width() {
                    let cell = || Lookup {
                        row: ActiveRow {
                            id: RowId(row as u32),
                            limit: 0,
                        },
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
    check_blocks(ActionMask::regular(), 5000, false);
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
    check_blocks(mask, 2000, true);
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
            let settings = CheckedSettings::new(settings).unwrap();
            let planned = PlannedBound::new(settings, &stop).unwrap();
            let (bound, _) = planned.build(&stop, &mut Statistics::default()).unwrap();
            let bound = bound.unwrap();
            assert_eq!(bound.nodes.relaxation, expected);
            assert!(bound.table.blocks.layers.get() > 1);

            let compile =
                |specialists, node_limit| Graph::compile(settings, &stop, specialists, node_limit);
            let limit = compile(priced, policy::GRAPH_LIMIT)
                .unwrap()
                .exact_node_limit(policy::WIDTHS[0], &stop)
                .unwrap();
            assert!(compile(Specialists::Exact, policy::GRAPH_LIMIT).is_ok());
            let fits = compile(Specialists::Exact, limit).is_ok();
            assert_eq!(fits, expected == Specialists::Exact);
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
                let graph = Graph::compile(
                    CheckedSettings::new(settings).unwrap(),
                    &stop,
                    priced,
                    policy::GRAPH_LIMIT,
                )
                .unwrap();
                let table = graph.try_grid(grid, layers, &stop).unwrap();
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

fn small_plan() -> Plan {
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
    graph.plan(grid, &stop).unwrap()
}

#[test]
fn only_blocks_of_several_layers_count_recent_layers() {
    let mut single = small_plan();
    assert_eq!(single.cells(), single.blocks.stored_cells());
    single.sizes.max_recent_live_cells = usize::MAX;
    assert!(single.fitting().is_ok());

    let pairs = || small_plan().with_blocks(2.try_into().unwrap()).unwrap();
    let free = policy::TABLE_CELLS - pairs().blocks.stored_cells();
    for (max_recent_live_cells, fits) in [(free, true), (free + 1, false), (usize::MAX, false)] {
        let mut plan = pairs();
        plan.sizes.max_recent_live_cells = max_recent_live_cells;
        assert_eq!(plan.fitting().is_ok(), fits, "{max_recent_live_cells}");
    }
}

#[test]
fn tables_are_tried_from_the_tightest_until_one_is_accepted() {
    let settings = settings(&[Action::BasicSynthesis, Action::HeartAndSoul]);
    let priced = Specialists::priced(&settings.simulator_settings).unwrap();
    let tried = RefCell::new(Vec::new());
    let selection = Bound::select(
        CheckedSettings::new(settings).unwrap(),
        &AtomicFlag::new(),
        |FittingPlan(plan)| {
            let budget = plan.schedule.budget;
            let layers = plan.blocks.layers.get();
            let Grid {
                cp_step,
                progress_scale,
            } = budget.grid;
            let table = (budget.specialists, progress_scale, cp_step, layers);
            tried.borrow_mut().push(table);
            Err::<(), _>((Refusal::OutOfMemory.into(), Box::new(plan)))
        },
    )
    .unwrap();
    let mut expected = Vec::new();
    for (specialists, width) in [
        (Specialists::Exact, 300),
        (priced, 300),
        (priced, 625),
        (priced, 1250),
    ] {
        for (cp_step, layers) in [
            (1, 1),
            (2, 1),
            (1, 2),
            (1, 3),
            (1, 4),
            (1, 5),
            (1, 6),
            (2, 2),
            (2, 3),
        ] {
            expected.push((specialists, width, cp_step, layers));
        }
    }
    assert_eq!(tried.into_inner(), expected);
    assert!(selection.accepted.is_none());
    assert_eq!(selection.refusals.0, vec![Refusal::OutOfMemory; 36]);
}

#[test]
fn a_table_that_does_not_fit_in_memory_is_replaced() {
    let settings = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    let settings = CheckedSettings::new(settings).unwrap();
    let stop = AtomicFlag::new();
    let planned = || PlannedBound::new(settings, &stop).unwrap();
    let build = |planned: PlannedBound| {
        let mut stats = Statistics::default();
        let (bound, refusals) = planned.build(&stop, &mut stats).unwrap();
        assert_eq!(refusals.0, []);
        (bound.unwrap().table.values, stats.bound_values)
    };
    let mut too_large = planned();
    let (_, FittingPlan(plan)) = too_large.first.accepted.as_mut().unwrap();
    *plan.blocks.origins.last_mut().unwrap() = usize::MAX;
    assert!(build(too_large) == build(planned()));
}

#[test]
fn cancellation_stops_planning_and_filling() {
    let stop = AtomicFlag::new();
    let plan = small_plan();
    let mut values = vec![Code::CANNOT_FINISH; plan.blocks.stored_cells()];
    stop.set();
    assert_eq!(
        plan.fill_layers(&stop, &mut values),
        Err(TableError::Interrupted)
    );
    let error = Table::build(plan.fitting().ok().unwrap(), &stop).err();
    assert!(matches!(error, Some((TableError::Interrupted, _))));
    let specialist = [Action::BasicSynthesis, Action::HeartAndSoul];
    for actions in [&specialist[..1], &specialist] {
        let settings = CheckedSettings::new(settings(actions)).unwrap();
        let error = PlannedBound::new(settings, &stop).err();
        assert_eq!(error, Some(SolverException::Interrupted));
    }
}

#[test]
fn the_cells_of_recent_layers_do_not_wrap() {
    let arc = Arc {
        start: 2,
        delay: 2.try_into().unwrap(),
        child: FillRow(0),
        gain: 0,
        quality: 0,
    };
    let rows = Rows {
        filled: vec![Row {
            limit: 1,
            group: reach::Group::new(Effects::new(), 0, 0),
            arcs: Moves {
                single: vec![arc],
                either: Vec::new(),
            },
        }],
        by_id: vec![FillRow(0)],
    };
    let cells = |width| {
        let sizes = LayerSizes::new(&rows, &[Strip::unaligned(0, width); 2]).unwrap();
        assert_eq!(sizes.longest_delay.get(), 2);
        sizes.max_recent_live_cells
    };
    assert_eq!(cells(W), 3 * W);
    assert_eq!(cells(1 << (usize::BITS - 1)), usize::MAX);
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
                            .with_heart_and_soul_active(rng.random())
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
                        let heart =
                            effects.heart_and_soul_available() || effects.heart_and_soul_active();
                        let all = cp + 20 * i32::from(heart);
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
            let settings = CheckedSettings::new(s).unwrap();
            let planned = PlannedBound::new(settings, &stop).unwrap();
            let (bound, _) = planned.build(&stop, &mut Statistics::default()).unwrap();
            let bound = bound.unwrap();
            for quality in [0, target / 2, target] {
                assert_eq!(bound.upper(SimulationState { quality, ..state }), None);
            }
        }
    }
}
