use super::*;
use crate::SolverSettings;
use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use crate::tropical::{CraftSettings, horizon::Label, tests::settings};
use crate::tropical::{shared_action::SharedAction, state_block::StateBlock};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};

pub(super) fn graph(s: SolverSettings, axis: Axis, heart: Heart) -> Graph {
    let s = CheckedSettings::new(s).unwrap();
    let mut g = Graph::compile(s, axis, &AtomicFlag::new()).unwrap();
    if heart == Heart::Exact && g.split_shape().is_some() {
        g.split_heart();
    }
    g
}

#[test]
fn a_tick_covers_repairs_and_active_great_strides() {
    let mut s = settings(&[Action::GreatStrides, Action::MasterMend]);
    // Enough for Master's Mend to restore durability to more than a node starts with.
    s.simulator_settings.max_durability = 1000;
    let g = graph(s, Axis::Progress, Heart::Priced);
    // The start, a node without effects and a node with Great Strides.
    let moves: Vec<_> = g.edges.iter().map(|row| row.single.len()).collect();
    assert_eq!(moves, [1, 1, 0]);
}

#[test]
fn find_ignores_effects_that_neither_bound_distinguishes() {
    let g = graph(
        settings(&[Action::GreatStrides]),
        Axis::Progress,
        Heart::Priced,
    );
    let find = |effects| {
        g.nodes.find(Node {
            effects,
            after_poor: false,
        })
    };
    let e = Effects::new()
        .with_special_quality_state(SpecialQualityState::Normal)
        .with_great_strides(3);
    assert!(find(e).is_some());
    for other in [
        e.with_manipulation(8),
        e.with_trained_perfection_active(true),
        e.with_trained_perfection_available(true),
        e.with_muscle_memory(5),
        e.with_great_strides(1),
    ] {
        assert_eq!(find(other), find(e), "{other:?}");
    }
}

#[test]
fn price_plan_accounts_for_length_zero_and_keeps_the_last_price() {
    assert!(PricePlan::new(30).is_none());
    for (layers, prices, last) in [
        (31, 1, 30),
        (50, 1, 49),
        (62, 2, 60),
        (93, 3, 45),
        (203, 6, 39),
    ] {
        let plan = PricePlan::new(layers).unwrap();
        assert_eq!(plan.price_limit(30), prices);
        assert_eq!(plan.extended_horizon(prices), last);
        assert!(plan.price_limit(usize::from(last)) >= (prices - 1).max(1));
    }
}

#[test]
fn continue_after_every_initial_length_is_excluded() {
    use Action::*;
    let mut s = settings(&[BasicSynthesis, BasicTouch, ImmaculateMend]);
    let sim = &mut s.simulator_settings;
    sim.max_cp = 1000;
    sim.max_durability = 100;
    sim.base_progress = 100;
    sim.max_quality = 50;
    let stop = AtomicFlag::new();
    for progress in [120, 3600] {
        s.simulator_settings.max_progress = progress;
        let checked = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let bound = Bound::build(checked, Axis::Progress, &stop, &mut stats)
            .unwrap()
            .unwrap();
        if progress == 120 {
            assert_eq!(*bound.candidate_lengths.start(), 2);
        } else {
            // Thirty Basic Syntheses leave no step for quality.
            assert!(*bound.candidate_lengths.start() > DEFAULT_HORIZON);
            assert!(!bound.candidate_lengths.is_empty());
        }
    }
}

#[test]
fn drop_the_oldest_price_only_when_a_length_needs_its_memory() {
    let g = graph(
        settings(&[Action::BasicSynthesis]),
        Axis::Progress,
        Heart::Priced,
    );
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let price = |cp| Prices {
        cp,
        ..Prices::default()
    };
    let mut prices = PriceTables {
        plan: PricePlan::new(203).unwrap(),
        tables: (0..6)
            .map(|cp| PriceTable::new(&g, 30, price(cp), &mut stats).unwrap())
            .collect(),
        g,
    };
    // Six tables of 33 layers fit in 203 layers. Six of 34 do not.
    for (end, oldest) in [(30, 0), (32, 0), (33, 1), (39, 1), (40, 2)] {
        prices.extend_to(end, &stop, &mut stats, |_| true).unwrap();
        assert!(prices.tables.iter().map(|t| t.price.cp).eq(oldest..6));
        for table in &prices.tables {
            assert_eq!(table.values.count(), end + 1);
        }
    }
}

// `next_layer` must keep every length that the layer reads, and `prepare` must fill the others
// again.
#[test]
fn freed_lengths_do_not_change_the_bound() {
    let mut rng = StdRng::seed_from_u64(0);
    let stop = AtomicFlag::new();
    for (axis, adversarial) in [
        (Axis::Progress, false),
        (Axis::Quality, false),
        (Axis::Quality, true),
    ] {
        let mut s = settings(&[]);
        s.simulator_settings.allowed_actions = ActionMask::all();
        s.simulator_settings.max_progress = 1000;
        s.simulator_settings.max_quality = 1000;
        s.simulator_settings.adversarial = adversarial;
        let sim = s.simulator_settings;
        let checked = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut freed = Bound::build(checked, axis, &stop, &mut stats)
            .unwrap()
            .unwrap();
        let mut full = Bound::build(checked, axis, &stop, &mut stats)
            .unwrap()
            .unwrap();
        let (mut live, mut total) = (0, 0);
        for horizon in 14..=16 {
            let mut expected = full.prepare(horizon, &stop, &mut stats).unwrap();
            let mut layers = freed.prepare(horizon, &stop, &mut stats).unwrap();
            let mut left = usize::from(horizon);
            let prices = &layers.bound.prices;
            for (table, expected) in prices.tables.iter().zip(&expected.bound.prices.tables) {
                for (k, id) in
                    (0..left).flat_map(|k| (0..prices.g.edges.len()).map(move |id| (k, id)))
                {
                    let node = NodeId(id);
                    assert_eq!(table.values.row(k, node), expected.values.row(k, node));
                }
            }
            while let Some(expected) = expected.next_layer(0) {
                let layer = layers.next_layer(usize::MAX).unwrap();
                for table in &layer.bound.prices.tables {
                    assert_eq!(table.values.count(), left);
                }
                left -= 1;
                for _ in 0..100 {
                    let state = SimulationState {
                        cp: rng.random_range(0..=sim.max_cp),
                        durability: rng.random_range(1..=sim.max_durability),
                        progress: rng.random_range(0..sim.max_progress),
                        quality: rng.random_range(0..sim.max_quality),
                        ..SimulationState::new(&sim)
                    };
                    let steps = rng.random_range(1..=3).try_into().unwrap();
                    let (Some(child), Some(expected)) = (layer.after(steps), expected.after(steps))
                    else {
                        continue;
                    };
                    let keep = |bound: ChildBound<'_>| {
                        let tables = &bound.bound.prices.tables;
                        let node = bound
                            .bound
                            .prices
                            .g
                            .nodes
                            .find(WorstCase::split(state).0.node(state.effects));
                        let earned = state.quality.into();
                        bound
                            .slow_left(tables, node.unwrap(), state, earned)
                            .is_some()
                    };
                    assert_eq!(keep(child), keep(expected));
                    live += usize::from(keep(child));
                    total += 1;
                }
            }
            assert!(layers.next_layer(usize::MAX).is_none());
        }
        assert!(live > total / 20 && live < total, "{live} of {total}");
    }
}

#[test]
fn tables_of_every_length_fit_in_the_plan() {
    for layers in 31..=800 {
        let plan = PricePlan::new(layers).unwrap();
        for end in 0..=usize::from(plan.extended_horizon(plan.price_limit(30))) {
            assert!(
                plan.price_limit(end) * (end + 1) <= layers,
                "{layers} {end}"
            );
        }
    }
}

#[test]
fn extending_a_price_rechecks_the_unreachable_sentinel() {
    let g = graph(
        settings(&[Action::BasicSynthesis]),
        Axis::Progress,
        Heart::Priced,
    );
    let mut stats = Statistics::default();
    let price = Prices {
        tick: 9_000_000,
        ..Prices::default()
    };
    let mut table = PriceTable::new(&g, 30, price, &mut stats).unwrap();
    let stop = AtomicFlag::new();
    table.extend(&g, 37, &stop, &mut stats).unwrap();
    assert_eq!(
        table.extend(&g, 38, &stop, &mut stats),
        Err(BoundError::Unavailable)
    );
    assert_eq!(table.values.count(), 38);
}

#[test]
fn rows_without_waste_not_bound_the_others_when_durability_is_free() {
    let stop = AtomicFlag::new();
    let mut prudent = settings(&[]);
    prudent.simulator_settings.allowed_actions = ActionMask::none()
        .add(Action::BasicSynthesis)
        .add(Action::PrudentTouch)
        .add(Action::WasteNot);
    let mut all = settings(&[]);
    all.simulator_settings.allowed_actions = ActionMask::all();
    let mut adversarial = all;
    adversarial.simulator_settings.adversarial = true;
    // Without Basic Touch, only a state without Waste Not can use a touch.
    for (s, axis, heart, exact) in [
        (all, Axis::Progress, Heart::Exact, true),
        (all, Axis::Quality, Heart::Priced, true),
        (adversarial, Axis::Quality, Heart::Exact, true),
        (adversarial, Axis::Progress, Heart::Priced, true),
        (prudent, Axis::Progress, Heart::Priced, false),
    ] {
        let g = graph(s, axis, heart);
        let root = SimulationState::new(&s.simulator_settings);
        let priced = Prices {
            cp: 100,
            dur: 0,
            tick: 50,
            heart: 70,
            slow: 30,
        };
        for price in [Prices::default(), priced] {
            let shared = PriceTable::build(&g, 6, price, &stop).unwrap();
            let mut full = PriceTable::build(&g, 0, price, &stop).unwrap();
            full.values = LengthTable::new(g.shape(), |node| node).unwrap();
            full.values
                .add(MaxPlus(NEG), |_, _, row| row[0] = MaxPlus(0))
                .unwrap();
            full.extend(&g, 6, &stop, &mut Statistics::default())
                .unwrap();
            assert!(shared.values.size() < full.values.size());
            let mut equal = true;
            for (k, id) in (0..=6).flat_map(|k| (0..g.edges.len()).map(move |id| (k, id))) {
                let rows = [&shared, &full].map(|table| table.values.row(k, NodeId(id)));
                for (a, b) in rows[0].iter().zip(rows[1]) {
                    let [a, b] = [a, b].map(|v| v.0.max(NEG / 2));
                    assert!(a >= b, "{k} {id}");
                    equal &= a == b;
                }
            }
            assert_eq!(equal, exact);
            for (k, p) in (1..=6).flat_map(|k| (0..g.nodes.relaxation.rows).map(move |p| (k, p))) {
                let [a, b] = [&shared, &full].map(|table| table.witness(&g, root, k, p));
                assert_eq!(a, b, "{k} {p}");
            }
        }
    }
}

fn scalar_check(table: &PriceTable, g: &Graph) {
    let size = table.values.size();
    for index in 0..table.values.count() * size {
        let k = index / size;
        let id = (index % size) / g.nodes.relaxation.rows;
        let p = index % g.nodes.relaxation.rows;
        let mut best = if k == 0 && p == 0 { 0 } else { NEG };
        if k > 1 {
            let MaxPlus(v) = table.values.row(k - 1, g.tick[id])[p];
            if v > NEG / 2 {
                best = v + table.price.tick;
            }
        }
        let value = |e: &Edge| {
            if k < e.steps || (k == e.steps && !e.synthesis) {
                return NEG;
            }
            let MaxPlus(v) = table.values.row(k - e.steps, e.child)[p.saturating_sub(e.gain)];
            if v < NEG / 2 {
                return NEG;
            }
            let x = table.price;
            v + UNIT * e.reward - x.cp * e.cp - x.dur * e.dur - x.slow * e.slow
        };
        for e in &g.edges[id].single {
            best = best.max(value(e));
        }
        for [normal, poor] in &g.edges[id].either {
            best = best.max(value(normal).min(value(poor)));
        }
        let MaxPlus(v) = table.values.row(k, NodeId(id))[p];
        assert_eq!(best, if v < NEG / 2 { NEG } else { v }, "{k} {id} {p}");
    }
}

#[test]
fn perfection_prices_both_witnesses_in_order_even_at_a_tie() {
    // Basic Touch, a credited tick and Groundwork.
    let path = Term::new(100, [-36, -6, 1, 0, 0]);
    let alternatives = path * optional_perfection();
    assert!(
        alternatives
            .into_iter()
            .eq([path, Term::new(100, [-36, -2, 0, 0, -1])])
    );
    let settings = settings(&[Action::BasicSynthesis, Action::TrainedPerfection]);
    let g = graph(settings, Axis::Progress, Heart::Priced);
    let mut state = SimulationState::new(&settings.simulator_settings);
    state.effects.set_manipulation(3);
    for tick in [5, 12, 20] {
        let price = Prices {
            cp: 1,
            dur: 3,
            tick,
            ..Prices::default()
        };
        let best = alternatives.eval(price.coordinates(), UNIT);
        assert_eq!(best.0, UNIT * 100 - 36 - 18 + tick.max(12));
        assert_eq!(best, price.value(path) * price.perfection(state.effects));

        let table = PriceTable::new(&g, 2, price, &mut Statistics::default()).unwrap();
        // Two remaining steps allow only one more Manipulation tick.
        let budget = i32::from(state.cp) + 3 * (i32::from(state.durability / 5) + 2);
        for (available, active, bonus) in [
            (true, false, (12 - tick).max(0)),
            (false, true, 12),
            (false, false, 0),
        ] {
            let mut state = state;
            state.effects.set_trained_perfection_available(available);
            state.effects.set_trained_perfection_active(active);
            assert_eq!(table.credit(state, 2).0, budget + bonus);
        }
    }
}

#[test]
fn signed_simd_cells_match_scalar_max_plus_and_attaining_walks() {
    use Action::*;
    let mut s = settings(&[
        Groundwork,
        BasicSynthesis,
        BasicTouch,
        StandardTouch,
        AdvancedTouch,
        TrainedPerfection,
        Veneration,
        Innovation,
        HeartAndSoul,
        TricksOfTheTrade,
        MasterMend,
    ]);
    for (adversarial, cp) in [false, true]
        .into_iter()
        .flat_map(|a| [0, 100, 3200].map(|cp| (a, cp)))
    {
        s.simulator_settings.adversarial = adversarial;
        let root = SimulationState::new(&s.simulator_settings);
        let g = graph(s, Axis::Progress, Heart::Priced);
        assert_eq!(
            g.edges.iter().any(|row| !row.either.is_empty()),
            adversarial
        );
        let x = PriceDomain::new(&s.simulator_settings, Heart::Priced, SlowPrice::Any)
            .unwrap()
            .prices(solution([cp, 4000, 0, 0, 700], UNIT))
            .unwrap();
        let table = PriceTable::build(&g, 6, x, &AtomicFlag::new()).unwrap();
        scalar_check(&table, &g);
        let mut stats = Statistics::default();
        let mut delayed = PriceTable::new(&g, 6, x, &mut stats).unwrap();
        for k in [1, 1, 4, 2, 6] {
            let used = delayed.values.count().max(k + 1);
            delayed
                .extend(&g, k, &AtomicFlag::new(), &mut stats)
                .unwrap();
            assert_eq!(delayed.values.count(), used);
            for (k, id) in (0..used).flat_map(|k| (0..g.edges.len()).map(move |id| (k, id))) {
                assert_eq!(
                    delayed.values.row(k, NodeId(id)),
                    table.values.row(k, NodeId(id))
                );
            }
            assert_eq!(stats.bound_values, used * table.values.size());
            assert_eq!(stats.bound_states, used * g.edges.len());
        }
        for k in 1..=6 {
            for p in 0..g.nodes.relaxation.rows {
                let cut = table.witness(&g, root, k, p);
                assert_eq!(cut.is_some(), table.upper(root, k, NodeId(0), p) != NEG);
            }
        }
    }
}

fn solution(prices: [i64; 5], denominator: i32) -> Solution<5> {
    Solution {
        level: 0,
        prices,
        denominator: denominator.into(),
    }
}

#[test]
fn prices_keep_the_largest_credit() {
    let mut s = settings(&[]);
    s.simulator_settings.max_cp = 15_000;
    let domain = PriceDomain::new(&s.simulator_settings, Heart::Priced, SlowPrice::Zero).unwrap();
    let largest = i64::from(LARGEST_CREDIT) / 15_000;
    assert!(
        domain
            .prices(solution([largest, 0, 0, 0, 0], UNIT))
            .is_some()
    );
    assert!(
        domain
            .prices(solution([largest + 1, 0, 0, 0, 0], UNIT))
            .is_none()
    );
}

#[test]
fn kink_between_opposite_marginal_costs() {
    let s = settings(&[]);
    let domain = PriceDomain::new(&s.simulator_settings, Heart::Priced, SlowPrice::Zero).unwrap();
    let lower = domain
        .lower(&[
            Term::new(100, [-2, 0, 0, 0, 0]),
            Term::new(80, [1, 0, 0, 0, 0]),
        ])
        .unwrap();
    assert_eq!(3 * lower.level, 260 * lower.denominator);
    assert_eq!(domain.prices(lower).unwrap().cp, (20 * UNIT + 1) / 3);
}

#[test]
fn kink_between_reuse_and_the_unused_credit() {
    let s = settings(&[]);
    let domain = PriceDomain::new(&s.simulator_settings, Heart::Priced, SlowPrice::Zero).unwrap();
    // One walk uses Heart and Soul three times, and one never does.
    let lower = domain
        .lower(&[
            Term::new(100, [0, 0, 0, -2, 0]),
            Term::new(40, [0, 0, 0, 1, 0]),
        ])
        .unwrap();
    assert_eq!(lower.level, 60 * lower.denominator);
    assert_eq!(domain.prices(lower).unwrap().heart, 20 * UNIT);
}

#[test]
fn split_heart_needs_few_nodes_and_room_for_four_prices() {
    for (nodes, width, split) in [
        (24_000, 4, true),
        (24_002, 4, false),
        (7_520, 364, true),
        (7_520, 368, false),
    ] {
        let plan = PricePlan::for_split(Shape { nodes, width });
        assert_eq!(plan.is_some(), split, "{nodes} {width}");
    }
}

#[test]
fn split_heart_matches_a_graph_that_records_the_use() {
    let heart = ActionMask::regular().add(Action::HeartAndSoul);
    let both = heart.add(Action::QuickInnovation);
    for (case, allowed_actions, charges, adversarial, backload) in [
        ("normal", heart, 0, false, false),
        ("adversarial", heart, 0, true, false),
        ("backload", both, 0, false, true),
        ("all", both, 1, true, true),
    ] {
        for axis in [Axis::Progress, Axis::Quality] {
            let mut s = settings(&[]);
            let sim = &mut s.simulator_settings;
            sim.allowed_actions = allowed_actions;
            sim.stellar_steady_hand_charges = charges;
            sim.adversarial = adversarial;
            sim.backload_progress = backload;
            let mut grid = Grid::new(sim, axis);
            grid.heart = Heart::Exact;
            let checked = CheckedSettings::new(s).unwrap();
            let expected = Graph::build(grid, checked, usize::MAX, &AtomicFlag::new()).unwrap();
            let g = graph(s, axis, Heart::Exact);
            // `g` can have more nodes than `expected`, but no path from the start leads to them.
            let nodes = expected.nodes.by_id();
            assert_eq!(g.nodes.by_id()[0], nodes[0]);
            let ids: Vec<_> = nodes
                .iter()
                .map(|&node| {
                    g.nodes
                        .find(node)
                        .unwrap_or_else(|| panic!("{case} {axis:?} {node:?}"))
                })
                .collect();
            let same = |e: &Edge| Edge {
                child: ids[e.child.0],
                ..*e
            };
            for (id, row) in expected.edges.iter().enumerate() {
                let NodeId(other) = ids[id];
                let context = || format!("{case} {axis:?} {:?}", nodes[id]);
                assert_eq!(g.tick[other], ids[expected.tick[id].0], "{}", context());
                let row = row.map(same);
                let split = &g.edges[other];
                for e in &row.single {
                    assert!(split.single.contains(e), "missing {e:?}, {}", context());
                }
                for e in &split.single {
                    assert!(row.single.contains(e), "wrong {e:?}, {}", context());
                }
                for pair in &row.either {
                    assert!(
                        split.either.contains(pair),
                        "missing {pair:?}, {}",
                        context()
                    );
                }
                for pair in &split.either {
                    assert!(row.either.contains(pair), "wrong {pair:?}, {}", context());
                }
            }
        }
    }
}

#[test]
fn exact_states_allow_one_heart_and_soul() {
    use Action::*;
    let s = settings(&[BasicSynthesis, HeartAndSoul, PreciseTouch]);
    let g = graph(s, Axis::Progress, Heart::Exact);
    let table = PriceTable::build(&g, 5, Prices::default(), &AtomicFlag::new()).unwrap();
    let start = SimulationState::new(&s.simulator_settings);
    let after = [HeartAndSoul, PreciseTouch]
        .into_iter()
        .fold(start, |state, action| {
            use_action_combo(&s, state, ActionCombo::Single(action)).unwrap()
        });
    let find = |state| {
        g.nodes
            .find(WorstCase::split(state).0.node(state.effects))
            .unwrap()
    };
    let (unused, used) = (find(start), find(after));
    let reward = |NodeId(id), k: usize| table.values.row(k, NodeId(id))[0].0;
    assert_eq!(reward(used, 5), 0);
    assert!(reward(unused, 3) > 0);
    // Resources are free here, and five steps have room for a second use.
    assert_eq!(reward(unused, 5), reward(unused, 3));
}

// For each reachable prefix, exact suffix length and number of slow steps, maximize raw
// quality by enumeration. Every tested price must cover this value by itself.
struct Check<'a> {
    settings: SolverSettings,
    g: &'a Graph,
    tables: &'a [PriceTable],
    verified: usize,
}
impl Check<'_> {
    fn best(&mut self, state: SimulationState, k: usize) -> [Option<u16>; 6] {
        let mut best = [None; 6];
        if state.is_final(&self.settings.simulator_settings) {
            best[0] =
                (k == 0 && state.progress >= self.settings.max_progress()).then_some(state.quality);
            return best;
        }
        for a in FULL_SEARCH_ACTIONS {
            let steps = usize::from(a.steps());
            if steps <= k
                && let Ok(child) = use_action_combo(&self.settings, state, a)
            {
                let slow = usize::from(a.slow_steps());
                let rest = self.best(child, k - steps);
                for (best, rest) in best[slow..].iter_mut().zip(rest) {
                    *best = (*best).max(rest);
                }
            }
        }
        let (normal, poor) = WorstCase::split(state);
        if self.g.nodes.find(normal.node(state.effects)).is_none() {
            return best;
        }
        for (slow, quality) in (0..).zip(best) {
            let Some(quality) = quality else {
                continue;
            };
            let demand = (self.settings.max_progress() - state.progress)
                .saturating_sub(self.g.nodes.muscle_memory(state.effects));
            // In the transposed table this exact suffix certifies that
            // the progress demand can be met at any smaller quality target.
            let q = if self.g.nodes.relaxation.axis == Axis::Quality {
                self.settings.max_quality().min(quality)
            } else {
                quality
            };
            for case in [Some(normal), poor].into_iter().flatten() {
                let NodeId(id) = self.g.nodes.find(case.node(state.effects)).unwrap();
                let missing = u32::from(q).saturating_sub(case.earned()) as u16;
                let (columns, reward) = self
                    .g
                    .nodes
                    .relaxation
                    .project(i32::from(demand), missing.into());
                for table in self.tables {
                    assert!(
                        table.upper(state, k, NodeId(id), columns as usize)
                            + table.price.slow * slow
                            >= reward * UNIT,
                        "{k} {slow} {state:?} {quality} {case:?} {:?}",
                        table.price
                    );
                }
            }
            self.verified += 1;
        }
        best
    }
}

#[test]
fn a_touch_has_the_outcomes_of_both_conditions() {
    let mut s = settings(&[Action::BasicTouch, Action::Innovation, Action::GreatStrides]);
    s.simulator_settings.adversarial = true;
    let g = graph(s, Axis::Progress, Heart::Priced);
    s.simulator_settings.adversarial = false;
    let mut checked = 0;
    for (&node, row) in g.nodes.by_id().iter().zip(&g.edges) {
        if node.after_poor {
            continue;
        }
        if node.effects.adversarial_guard_active() {
            assert!(row.either.is_empty());
            continue;
        }
        let state = node.state(2000, 100);
        let outcomes = [Condition::Normal, Condition::Poor].map(|condition| {
            let after = state.use_action(Action::BasicTouch, condition, &s.simulator_settings);
            i32::from(after.unwrap().quality)
        });
        assert_eq!(row.either.len(), 1);
        assert_eq!(row.either[0].map(|e| e.reward), outcomes);
        checked += 1;
    }
    assert!(checked > 10);
}

#[test]
fn no_price_excludes_a_real_suffix() {
    use Action::*;
    for (d, backload, actions) in [
        (
            40,
            false,
            &[
                StellarSteadyHand,
                RapidSynthesis,
                HastyTouch,
                DaringTouch,
                BasicSynthesis,
                BasicTouch,
                Veneration,
                MuscleMemory,
                Manipulation,
                TrainedPerfection,
            ][..],
        ),
        (
            5,
            false,
            &[
                Groundwork,
                TrainedPerfection,
                MasterMend,
                Veneration,
                WasteNot,
            ][..],
        ),
        (
            40,
            false,
            &[
                Groundwork,
                MasterMend,
                ImmaculateMend,
                Manipulation,
                TrainedPerfection,
                BasicTouch,
                WasteNot,
                GreatStrides,
                BasicSynthesis,
            ][..],
        ),
        (
            30,
            false,
            &[
                Groundwork,
                DelicateSynthesis,
                MuscleMemory,
                Veneration,
                HeartAndSoul,
                TricksOfTheTrade,
                PreciseTouch,
                QuickInnovation,
                IntensiveSynthesis,
            ][..],
        ),
        // Only Heart and Soul allows any quality here.
        (40, false, &[BasicSynthesis, HeartAndSoul, PreciseTouch][..]),
        (
            40,
            true,
            &[
                BasicTouch,
                StandardTouch,
                AdvancedTouch,
                DelicateSynthesis,
                Groundwork,
                BasicSynthesis,
                MuscleMemory,
                Innovation,
            ][..],
        ),
    ] {
        let mut s = settings(actions);
        if actions.contains(&StellarSteadyHand) {
            s.simulator_settings.stellar_steady_hand_charges = 1;
        }
        s.simulator_settings.max_durability = d;
        s.simulator_settings.max_progress = if d == 5 { 181 } else { 350 };
        s.simulator_settings.backload_progress = backload;
        for ((axis, heart), adversarial) in [
            (Axis::Progress, Heart::Priced),
            (Axis::Progress, Heart::Exact),
            (Axis::Quality, Heart::Priced),
            (Axis::Quality, Heart::Exact),
        ]
        .into_iter()
        .flat_map(|case| [false, true].map(|a| (case, a)))
        {
            s.simulator_settings.adversarial = adversarial;
            let g = graph(s, axis, heart);
            let domain = PriceDomain::new(&s.simulator_settings, heart, SlowPrice::Zero).unwrap();
            let prices = [
                [0, 0, 0, 0, 0],
                [0, 70, 0, 0, 0],
                [9, 110, 5, 0, 0],
                [30, 160, 0, 300, 0],
                [1, 5, 500, 5000, 0],
                [0, 0, 0, 5000, 0],
                [0, 0, 0, 0, 90],
                [1, 160, 0, 0, 70],
                [9, 110, 5, 5000, 400],
            ];
            let tables = prices.map(|x| {
                PriceTable::build(
                    &g,
                    5,
                    domain.prices(solution(x, 1)).unwrap(),
                    &AtomicFlag::new(),
                )
                .unwrap()
            });
            let mut check = Check {
                settings: s,
                g: &g,
                tables: &tables,
                verified: 0,
            };
            for k in 1..=5 {
                check.best(SimulationState::new(&s.simulator_settings), k);
            }
            assert!(check.verified > 10);
        }
    }
}

#[test]
fn projection_matches_integer_division() {
    for axis in [Axis::Progress, Axis::Quality] {
        for base in [1, 7, 100, 333, 1999, 2000] {
            let mut sim = settings(&[Action::BasicSynthesis]).simulator_settings;
            (sim.base_progress, sim.base_quality) = (base, base);
            let grid = Grid::new(&sim, axis);
            for amount in 0..=2 * u32::from(u16::MAX) {
                let expected = (amount * 20).div_ceil(3 * u32::from(base)) as i32;
                let (demand, reward) = match axis {
                    Axis::Progress => grid.project(amount as i32, 5),
                    Axis::Quality => grid.project(5, amount as i32),
                };
                assert_eq!((demand, reward), (expected, 5));
            }
        }
    }
}

// `Bound::build` only gives Heart and Soul a price for large crafts.
#[test]
fn upper_agrees_with_the_table_when_heart_and_soul_has_a_price() {
    let mut rng = StdRng::seed_from_u64(0);
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::all();
    s.simulator_settings.max_progress = 2000;
    s.simulator_settings.max_quality = 2000;
    let sim = s.simulator_settings;
    let checked = CheckedSettings::new(s).unwrap();
    for axis in [Axis::Progress, Axis::Quality] {
        let g = graph(s, axis, Heart::Priced);
        let price = PriceDomain::new(&sim, Heart::Priced, SlowPrice::Zero)
            .unwrap()
            .prices(solution([1, 5, 10, 50, 0], 1))
            .unwrap();
        let mut bound = Bound {
            prices: PriceTables {
                tables: vec![PriceTable::build(&g, 8, price, &AtomicFlag::new()).unwrap()],
                plan: PricePlan::new(203).unwrap(),
                g,
            },
            candidate_lengths: 1..=9,
        };
        let stop = AtomicFlag::new();
        let mut stats = Statistics::default();
        let mut layers = bound.prepare(12, &stop, &mut stats).unwrap();
        let (mut live, mut total) = (0, 0);
        // The last three layers have no room for every action.
        for _ in 0..12 - 3 {
            let layer = layers.next_layer(0).unwrap();
            for _ in 0..25 {
                let mut state = SimulationState::new(&sim);
                for _ in 0..rng.random_range(0..12) {
                    let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
                    if let Ok(child) = use_action_combo(&s, state, action)
                        && !child.is_final(&sim)
                    {
                        state = child;
                    }
                }
                let run = [(); StateBlock::LEN].map(|()| Label {
                    state: SimulationState {
                        cp: rng.random_range(0..=sim.max_cp),
                        durability: rng.random_range(1..=sim.max_durability),
                        progress: rng.random_range(0..sim.max_progress),
                        quality: rng.random_range(0..sim.max_quality),
                        ..state
                    },
                    duration: 0,
                    least_slow: 0,
                    parent: 0,
                    action: None,
                });
                let actions: Vec<_> =
                    SharedAction::all(&checked, state.effects, run.len(), layer).collect();
                for shared in &actions {
                    if shared.frozen().is_none() {
                        continue;
                    }
                    let after = layer.after(shared.steps()).unwrap();
                    let mut blocks = Vec::new();
                    StateBlock::fill(&mut blocks, &run, |v| v.state, &actions);
                    let change = shared.change().unwrap();
                    let states = blocks[0].after(change, sim.max_cp.into());
                    let upper = shared.frozen().unwrap().upper(states);
                    for (label, upper) in run.iter().zip(upper.to_array()) {
                        if let Ok(child) = use_action_combo(&s, label.state, shared.action())
                            && !child.is_final(&sim)
                        {
                            let expected = after.least_slow_left(child.into()).is_some();
                            assert_eq!(upper >= 0, expected, "{axis:?} {:?}", shared.action());
                            live += usize::from(expected);
                            total += 1;
                        }
                    }
                }
            }
        }
        assert!(
            live > total / 20 && live < total * 19 / 20,
            "{live} of {total}"
        );
    }
}

#[test]
fn least_slow_steps_never_exclude_a_real_macro() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(0);
    let (mut priced, mut tight) = (0, 0);
    for axis in [Axis::Progress, Axis::Quality].repeat(3) {
        let (s, actions) = crate::tropical::horizon::tests::random_craft(&mut rng, 8);
        let sim = &s.simulator_settings;
        let steps = actions.iter().map(|a| a.steps()).sum();
        let slow: u8 = actions.iter().map(|a| a.slow_steps()).sum();
        let settings = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut bound = Bound::build(settings, axis, &stop, &mut stats)
            .unwrap()
            .unwrap();
        let limit = bound
            .limit_slow_steps(steps, &stop, &mut stats)
            .ok()
            .unwrap();
        assert!(matches!(limit, SlowLimit::AtMost(_)), "{actions:?}");
        priced += usize::from(bound.prices_slow_steps());
        let mut layers = bound.prepare(steps, &stop, &mut stats).ok().unwrap();
        let mut layer = layers.next_layer(0).unwrap();
        let mut state = SimulationState::new(sim);
        let mut used = 0;
        for action in &actions[..actions.len() - 1] {
            state = use_action_combo(&s, state, *action).unwrap();
            used += action.slow_steps();
            let child = layer.after(action.steps().try_into().unwrap()).unwrap();
            let left = child.least_slow_left(state.into());
            assert!(
                left.is_some_and(|left| used + left <= slow),
                "{actions:?} {left:?}"
            );
            tight += usize::from(left > Some(1));
            for _ in 0..action.steps() {
                layer = layers.next_layer(0).unwrap();
            }
        }
    }
    assert!(priced > 2 && tight > 5, "{priced} {tight}");
}
