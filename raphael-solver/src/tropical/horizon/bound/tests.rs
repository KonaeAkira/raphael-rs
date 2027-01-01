use super::*;
use crate::SolverSettings;
use crate::actions::use_action_combo;
use crate::tropical::horizon::reward_in_exact_steps;
use crate::tropical::{
    CraftSettings, horizon::Label, shared_action::SharedAction, state_block::StateBlock,
    tests::settings,
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use rustc_hash::FxHashMap;

pub(super) fn graph(s: SolverSettings, axis: Axis) -> PriceGraph {
    let s = CheckedSettings::new(s).unwrap();
    let memory = MemoryBudget::unlimited();
    PriceGraph::new(s, axis, reward_in_exact_steps, &memory, &AtomicFlag::new()).unwrap()
}

/// The number of moves with two outcomes.
pub(super) fn pairs(g: &PriceGraph) -> usize {
    let moves = g.graph.nodes().flat_map(|(_, moves)| moves);
    moves
        .filter(|outcomes| matches!(outcomes, Outcomes::Worst(_)))
        .count()
}

impl Bound {
    pub(in crate::tropical::horizon) fn without_contour(
        settings: HorizonSettings,
        axis: Axis,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        Self::build(
            settings,
            axis,
            reward_in_exact_steps,
            |_| false,
            &MemoryBudget::unlimited(),
            stop,
            stats,
        )
    }
}

/// A table for all lengths up to `end`.
fn build(g: &PriceGraph, price: Prices, end: u8) -> PriceTable {
    let mut table = PriceTable::new(g, price).unwrap();
    let mut stats = Statistics::default();
    table.extend(end, &AtomicFlag::new(), &mut stats).unwrap();
    table
}

fn craft_root(g: &PriceGraph) -> Root {
    let sim = &g.model.settings.simulator_settings;
    let (demand, reward) = g.model.terms.root(sim);
    Root {
        state: SimulationState::new(sim),
        places: g.find(Effects::initial(sim), NO_LOSS).unwrap(),
        demand,
        target: reward * UNIT,
    }
}

/// The values of length `k` for every node and every demand.
fn values(g: &PriceGraph, table: &PriceTable, k: u8) -> Vec<i32> {
    let demands = 0..=craft_root(g).demand;
    let nodes = g.graph.nodes().map(|(node, _)| {
        let node = g.graph.find(node).unwrap();
        let place = g.for_prices(table.price).place(node).unwrap();
        let bounds = table.table.table().row(place, k.into());
        demands
            .clone()
            .map(move |demand| bounds.bound(demand, NO_WALK))
    });
    nodes.flatten().collect()
}

/// The number of lengths that the table has.
fn length_count(g: &PriceGraph, table: &PriceTable) -> usize {
    table.table.filled_cells() / g.for_prices(table.price).cells_per_budget()
}

#[test]
fn a_wait_covers_repairs_and_active_great_strides() {
    let mut s = settings(&[Action::GreatStrides, Action::MasterMend]);
    // Enough for Master's Mend to restore durability to more than a node starts with.
    s.simulator_settings.max_durability = 1000;
    let g = graph(s, Axis::Progress);
    // The start, a node without effects and a node with Great Strides. Each has a wait.
    let mut moves: Vec<_> = g.graph.nodes().map(|(_, moves)| moves.count()).collect();
    moves.sort_unstable();
    assert_eq!(moves, [1, 2, 2]);
}

#[test]
fn each_row_reads_its_own_ways() {
    use Action::{BasicSynthesis, CarefulSynthesis, MuscleMemory};
    use view::Way as _;

    // On the quality axis the three syntheses share an edge. Only the first row
    // can use Muscle Memory. Its CP cost distinguishes it from Careful Synthesis.
    let s = settings(&[BasicSynthesis, MuscleMemory, CarefulSynthesis]);
    let g = graph(s, Axis::Quality);
    let rows = g.graph.nodes().map(|(_, moves)| {
        let mut edges = moves.map(|outcomes| {
            let Outcomes::Single((_, edge)) = outcomes else {
                panic!("each synthesis has one outcome");
            };
            edge.ways(&g.ways)
        });
        assert_eq!(edges.next().unwrap(), [Way::WAIT]);
        let synthesis = edges.next().unwrap();
        assert!(edges.next().is_none());
        synthesis.iter().map(|way| way.cp).collect::<Vec<_>>()
    });
    assert_eq!(rows.collect::<Vec<_>>(), [vec![0, -6, -7], vec![0, -7]]);
}

#[test]
fn find_ignores_effects_that_the_graph_leaves_out() {
    let g = graph(settings(&[Action::GreatStrides]), Axis::Progress);
    let find = |effects| {
        let places = g.find(effects, NO_LOSS);
        places.map(
            |Places {
                 exact,
                 free_durability,
             }| format!("{exact:?} {free_durability:?}"),
        )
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
        assert!(plan.price_limit(last) >= (prices - 1).max(1));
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
        let bound = Bound::without_contour(checked, Axis::Progress, &stop, &mut stats).unwrap();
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
    let g = graph(settings(&[Action::BasicSynthesis]), Axis::Progress);
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let price = |cp| Prices {
        cp,
        ..Prices::default()
    };
    let mut prices = PriceTables::new(g, PricePlan::new(203).unwrap()).unwrap();
    for cp in 0..6 {
        prices.add(price(cp)).unwrap();
    }
    // Six tables of 33 layers fit in 203 layers. Six of 34 do not.
    for (end, oldest) in [(30, 0), (32, 0), (33, 1), (39, 1), (40, 2)] {
        prices.extend_to(end, &stop, &mut stats, |_| true).unwrap();
        assert!(prices.tables.iter().map(|t| t.price.cp).eq(oldest..6));
        for table in &prices.tables {
            assert_eq!(length_count(&prices.graph, table), usize::from(end) + 1);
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
        let mut freed = Bound::without_contour(checked, axis, &stop, &mut stats).unwrap();
        let mut full = Bound::without_contour(checked, axis, &stop, &mut stats).unwrap();
        let (mut live, mut total) = (0, 0);
        for horizon in (14..=16).filter_map(NonZeroU8::new) {
            let mut expected = full.prepare(horizon, &stop, &mut stats).unwrap();
            let mut layers = freed.prepare(horizon, &stop, &mut stats).unwrap();
            let mut left = horizon.get();
            let [prices, all] = [&layers.bound.prices, &expected.bound.prices];
            for (table, expected) in prices.tables.iter().zip(&all.tables) {
                for k in 0..left {
                    let expected = values(&all.graph, expected, k);
                    assert_eq!(values(&prices.graph, table, k), expected);
                }
            }
            while let Some(expected) = expected.next_layer(0) {
                let layer = layers.next_layer(usize::MAX).unwrap();
                let prices = &layer.bound.prices;
                for table in &prices.tables {
                    assert_eq!(length_count(&prices.graph, table), left.into());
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
                    let (Some(Child::Unfinished(child)), Some(Child::Unfinished(expected))) =
                        (layer.after(steps), expected.after(steps))
                    else {
                        continue;
                    };
                    let allowed = child.allows(state);
                    assert_eq!(allowed, expected.allows(state));
                    live += usize::from(allowed);
                    total += 1;
                }
            }
            assert!(layers.next_layer(usize::MAX).is_none());
        }
        assert!(live > total / 20 && live < total, "{live} of {total}");
    }
}

#[test]
fn unread_lengths_are_freed_before_a_table() {
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::all();
    let checked = HorizonSettings::new(CraftSettings::new(s).unwrap());
    let (stop, mut stats) = (AtomicFlag::new(), Statistics::default());
    let mut bound = Bound::without_contour(checked, Axis::Quality, &stop, &mut stats).unwrap();
    let tables = [0, 100].map(|cp| {
        let price = Prices {
            cp,
            ..Prices::default()
        };
        build(&bound.prices.graph, price, 8)
    });
    bound.prices.tables = tables.into();
    let mut layers = bound
        .prepare(9.try_into().unwrap(), &stop, &mut stats)
        .unwrap();
    for _ in 0..3 {
        layers.next_layer(0).unwrap();
    }
    // Six steps are left after this layer, so it reads the lengths up to 6.
    for sizes in [&[7, 7][..], &[7]] {
        assert_eq!(layers.free_least_useful(), Some(()));
        let prices = &layers.bound.prices;
        let counts = prices.tables.iter();
        let counts = counts.map(|table| length_count(&prices.graph, table));
        assert!(counts.eq(sizes.iter().copied()));
    }
    assert_eq!(layers.free_least_useful(), None);
}

#[test]
fn tables_of_every_length_fit_in_the_plan() {
    for layers in 31..=800 {
        let plan = PricePlan::new(layers).unwrap();
        for end in 0..=plan.extended_horizon(plan.price_limit(30)) {
            assert!(
                plan.price_limit(end) * (usize::from(end) + 1) <= layers,
                "{layers} {end}"
            );
        }
    }
}

#[test]
fn rows_without_waste_not_bound_the_others_when_durability_is_free() {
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
    for (s, axis, exact) in [
        (all, Axis::Progress, true),
        (all, Axis::Quality, true),
        (adversarial, Axis::Quality, true),
        (adversarial, Axis::Progress, true),
        (prudent, Axis::Progress, false),
    ] {
        let priced = Prices {
            cp: 100,
            dur: 0,
            tick: 50,
            heart: 70,
        };
        for price in [Prices::default(), priced] {
            let g = graph(s, axis);
            let root = craft_root(&g);
            let shared = build(&g, price, 6);
            let mut without = graph(s, axis);
            without.free_durability = without.exact.stand_in(|node| *node).unwrap();
            let full = build(&without, price, 6);
            let mut equal = true;
            for k in 0..=6 {
                let [shared, full] =
                    [(&g, &shared), (&without, &full)].map(|(g, table)| values(g, table, k));
                for (a, b) in shared.iter().zip(&full) {
                    assert!(a >= b, "{k}");
                    equal &= a == b;
                }
            }
            assert_eq!(equal, exact);
            for (k, demand) in (1..=6).flat_map(|k| (0..=root.demand).map(move |d| (k, d))) {
                let a = shared.witness(&g, Root { demand, ..root }, k);
                let full_root = Root {
                    demand,
                    ..craft_root(&without)
                };
                assert_eq!(a, full.witness(&without, full_root, k), "{k} {demand}");
            }
        }
    }
}

#[test]
fn perfection_prices_both_witnesses_in_order_even_at_a_tie() {
    // Basic Touch, a credited tick and Groundwork.
    let path = Term::new(100, [-36, -6, 1, 0]);
    let alternatives = path * optional_perfection();
    assert!(
        alternatives
            .into_iter()
            .eq([path, Term::new(100, [-36, -2, 0, 0])])
    );
    let settings = settings(&[Action::BasicSynthesis, Action::TrainedPerfection]);
    let g = graph(settings, Axis::Progress);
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

        let table = PriceTable::new(&g, price).unwrap();
        // Two remaining steps allow only one more Manipulation tick.
        let expected = i32::from(state.cp) + 3 * (i32::from(state.durability / 5) + 2);
        for (available, active, bonus) in [
            (true, false, (12 - tick).max(0)),
            (false, true, 12),
            (false, false, 0),
        ] {
            let mut state = state;
            state.effects.set_trained_perfection_available(available);
            state.effects.set_trained_perfection_active(active);
            let credit = table.credit(state.into(), state.effects, 2);
            assert_eq!(credit.0, expected + bonus);
        }
    }
}

#[test]
fn credit_counts_only_effects_that_the_state_has() {
    let settings = settings(&[Action::BasicSynthesis]);
    let g = graph(settings, Axis::Progress);
    let price = Prices {
        dur: 3,
        heart: 7,
        ..Prices::default()
    };
    let table = PriceTable::new(&g, price).unwrap();
    let mut state = SimulationState::new(&settings.simulator_settings);
    state.durability = 0;
    // A state may overdraw its durability by one unit.
    for (manipulation, heart, k, expected) in [
        (0, false, 6, 3),
        (3, false, 6, 3 * (1 + 3)),
        (3, false, 3, 3 * (1 + 2)),
        (0, true, 6, 3 + 7),
    ] {
        state.effects.set_manipulation(manipulation);
        state.effects.set_heart_and_soul_available(heart);
        assert_eq!(table.credit(state.into(), state.effects, k).0, expected);
    }
}

/// Compute every value again from the ways of each move.
fn scalar_check(table: &PriceTable, g: &PriceGraph) {
    let width = craft_root(g).demand as usize + 1;
    let ids: FxHashMap<State, usize> = (g.graph.nodes().map(|(&node, _)| node)).zip(0..).collect();
    let lengths: Vec<_> = (0..=6).map(|k| values(g, table, k)).collect();
    let x = table.price;
    for (k, demand) in (0..=6_usize).flat_map(|k| (0..width).map(move |demand| (k, demand))) {
        let after = |(child, edge): (&State, &Edge)| {
            let steps = usize::from(edge.steps);
            let rest = k.checked_sub(steps)?;
            let demand = demand.saturating_sub(edge.toward_target.into());
            let value = if rest == 0 {
                (demand == 0 && edge.can_end).then_some(0)?
            } else {
                match lengths[rest][ids[child] * width + demand] {
                    NO_WALK => return None,
                    value => value,
                }
            };
            let ways = edge.ways(&g.ways).iter().map(|way| {
                UNIT * way.reward
                    + x.cp * i32::from(way.cp)
                    + x.dur * i32::from(way.units)
                    + x.tick * i32::from(way.ticks)
                    + x.heart * i32::from(way.heart_and_soul)
            });
            Some(value + ways.max().unwrap() - UNIT * edge.less_value())
        };
        for (node, moves) in g.graph.nodes() {
            let best = moves.filter_map(|outcomes| match outcomes {
                Outcomes::Single(outcome) => after(outcome),
                Outcomes::Worst([a, b]) => Some(after(a)?.min(after(b)?)),
            });
            let value = lengths[k][ids[node] * width + demand];
            assert_eq!(
                best.max().unwrap_or(NO_WALK),
                value,
                "{k} {node:?} {demand}"
            );
        }
    }
}

#[test]
fn tables_match_the_ways_one_at_a_time_and_attaining_walks() {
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
        let g = graph(s, Axis::Progress);
        assert_eq!(pairs(&g) > 0, adversarial);
        let x = PriceDomain::new(&s.simulator_settings)
            .unwrap()
            .prices(solution([cp, 4000, 0, 0], UNIT))
            .unwrap();
        let table = build(&g, x, 6);
        scalar_check(&table, &g);
        let mut stats = Statistics::default();
        let mut delayed = PriceTable::new(&g, x).unwrap();
        let mut used = 0;
        for k in [1, 1, 4, 2, 6] {
            used = used.max(k + 1);
            delayed.extend(k, &AtomicFlag::new(), &mut stats).unwrap();
            assert_eq!(length_count(&g, &delayed), used.into());
            for k in 0..used {
                assert_eq!(values(&g, &delayed, k), values(&g, &table, k));
            }
            assert_eq!(stats.bound_values, delayed.table.filled_cells());
        }
        let root = craft_root(&g);
        for (k, demand) in (1..=6).flat_map(|k| (0..=root.demand).map(move |d| (k, d))) {
            let root = Root { demand, ..root };
            let cut = table.witness(&g, root, k);
            assert_eq!(cut.is_some(), root.upper(&table, k) != NO_WALK);
        }
    }
}

fn solution(prices: [i64; 4], denominator: i32) -> Solution<4> {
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
    let domain = PriceDomain::new(&s.simulator_settings).unwrap();
    let largest = i64::from(LARGEST_CREDIT) / 15_000;
    assert!(domain.prices(solution([largest, 0, 0, 0], UNIT)).is_some());
    assert!(
        domain
            .prices(solution([largest + 1, 0, 0, 0], UNIT))
            .is_none()
    );
}

#[test]
fn kink_between_opposite_marginal_costs() {
    let s = settings(&[]);
    let domain = PriceDomain::new(&s.simulator_settings).unwrap();
    let lower = domain
        .lower(&[Term::new(100, [-2, 0, 0, 0]), Term::new(80, [1, 0, 0, 0])])
        .unwrap();
    assert_eq!(3 * lower.level, 260 * lower.denominator);
    assert_eq!(domain.prices(lower).unwrap().cp, (20 * UNIT + 1) / 3);
}

#[test]
fn kink_between_reuse_and_the_unused_credit() {
    let s = settings(&[Action::HeartAndSoul]);
    let domain = PriceDomain::new(&s.simulator_settings).unwrap();
    // One walk uses Heart and Soul three times, and one never does.
    let lower = domain
        .lower(&[Term::new(100, [0, 0, 0, -2]), Term::new(40, [0, 0, 0, 1])])
        .unwrap();
    assert_eq!(lower.level, 60 * lower.denominator);
    assert_eq!(domain.prices(lower).unwrap().heart, 20 * UNIT);
}

#[test]
fn a_graph_with_too_many_columns_is_declined() {
    let mut s = settings(&[Action::BasicSynthesis, Action::TrainedEye]);
    s.simulator_settings.max_quality = u16::MAX;
    for (base_quality, declined) in [(6, true), (7, false)] {
        s.simulator_settings.base_quality = base_quality;
        let s = CheckedSettings::new(s).unwrap();
        let memory = MemoryBudget::unlimited();
        let stop = AtomicFlag::new();
        let g = PriceGraph::new(s, Axis::Quality, reward_in_exact_steps, &memory, &stop);
        assert_eq!(g.is_err(), declined, "{base_quality}");
    }
}

#[test]
fn a_touch_has_the_outcomes_of_both_conditions() {
    let mut s = settings(&[Action::BasicTouch, Action::Innovation, Action::GreatStrides]);
    s.simulator_settings.adversarial = true;
    let g = graph(s, Axis::Progress);
    s.simulator_settings.adversarial = false;
    let mut checked = 0;
    for (node, moves) in g.graph.nodes() {
        if node.loss != NO_LOSS {
            continue;
        }
        let touches = moves.filter_map(|outcomes| match outcomes {
            Outcomes::Single(_) => None,
            Outcomes::Worst(pair) => Some(pair.map(|(_, edge)| {
                let [way] = edge.ways(&g.ways) else {
                    panic!("only Basic Touch can be Poor");
                };
                way.reward - edge.less_value()
            })),
        });
        let touches: Vec<_> = touches.collect();
        if node.buffs.adversarial_guard_active() {
            assert!(touches.is_empty());
            continue;
        }
        let state = SimulationState {
            effects: node.buffs,
            ..SimulationState::new(&s.simulator_settings)
        };
        let outcomes = [Condition::Normal, Condition::Poor].map(|condition| {
            let after = state.use_action(Action::BasicTouch, condition, &s.simulator_settings);
            i32::from(after.unwrap().quality)
        });
        assert_eq!(touches, [outcomes]);
        checked += 1;
    }
    assert!(checked > 10);
}

// For each reachable prefix and exact suffix length, maximize raw quality by
// enumeration. Every tested price must cover this value by itself.
struct Check<'a> {
    settings: SolverSettings,
    g: &'a PriceGraph,
    tables: &'a [PriceTable],
    verified: usize,
}
impl Check<'_> {
    fn best(&mut self, state: SimulationState, k: u8) -> Option<u16> {
        if state.is_final(&self.settings.simulator_settings) {
            return (k == 0 && state.progress >= self.settings.max_progress())
                .then_some(state.quality);
        }
        let mut best = None;
        for a in FULL_SEARCH_ACTIONS {
            let steps = a.steps();
            if steps <= k
                && let Ok(child) = use_action_combo(&self.settings, state, a)
            {
                best = best.max(self.best(child, k - steps));
            }
        }
        let [first, second] = LOSSES.cases(state.unreliable_quality);
        if let Some(quality) = best
            && self.g.find(state.effects, first.0).is_some()
        {
            let model = &self.g.model;
            let demand = model.progress_needed(state.effects) - i32::from(state.progress);
            // In the transposed table this exact suffix certifies that
            // the progress demand can be met at any smaller quality target.
            let q = if model.terms.axis == Axis::Quality {
                self.settings.max_quality().min(quality)
            } else {
                quality
            };
            for (loss, more) in [first, second] {
                let places = self.g.find(state.effects, loss).unwrap();
                let missing = (i32::from(q) - i32::from(state.quality) - more).max(0);
                let (demand, reward) = model.terms.project(demand.max(0), missing);
                for table in self.tables {
                    assert!(
                        table.upper(state, k, places, demand) >= reward * UNIT,
                        "{k} {state:?} {quality} {loss} {:?}",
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
        for (axis, adversarial) in [Axis::Progress, Axis::Quality]
            .into_iter()
            .flat_map(|axis| [false, true].map(|a| (axis, a)))
        {
            s.simulator_settings.adversarial = adversarial;
            let g = graph(s, axis);
            let domain = PriceDomain::new(&s.simulator_settings).unwrap();
            let prices = [
                [0, 0, 0, 0],
                [0, 70, 0, 0],
                [9, 110, 5, 0],
                [30, 160, 0, 300],
                [1, 5, 500, 5000],
                [0, 0, 0, 5000],
            ];
            let tables = prices.map(|x| build(&g, domain.prices(solution(x, 1)).unwrap(), 5));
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
            let terms = Terms::new(&sim, axis);
            for amount in 0..=2 * u32::from(u16::MAX) {
                let expected = (amount * 20).div_ceil(3 * u32::from(base)) as i32;
                let (demand, reward) = match axis {
                    Axis::Progress => terms.project(amount as i32, 5),
                    Axis::Quality => terms.project(5, amount as i32),
                };
                assert_eq!((demand, reward), (expected, 5));
            }
        }
    }
}

#[test]
fn upper_agrees_with_every_table_when_heart_and_soul_has_a_price() {
    let mut rng = StdRng::seed_from_u64(0);
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::all();
    s.simulator_settings.max_progress = 2000;
    s.simulator_settings.max_quality = 2000;
    for (axis, adversarial) in [
        (Axis::Progress, false),
        (Axis::Quality, false),
        (Axis::Progress, true),
        (Axis::Quality, true),
    ] {
        s.simulator_settings.adversarial = adversarial;
        let sim = s.simulator_settings;
        let checked = CheckedSettings::new(s).unwrap();
        let g = graph(s, axis);
        let domain = PriceDomain::new(&sim).unwrap();
        let tables = [[0, 60, 20, 90], [5, 0, 10, 0], [1, 5, 10, 50]].map(|x| {
            let price = domain.prices(solution(x, 1)).unwrap();
            build(&g, price, 8)
        });
        let mut prices = PriceTables::new(g, PricePlan::new(203).unwrap()).unwrap();
        prices.tables = tables.into();
        let mut bound = Bound {
            prices,
            chosen_work: Updates::default(),
            stopped_early: false,
            candidate_lengths: 1..=9,
        };
        let stop = AtomicFlag::new();
        let mut stats = Statistics::default();
        let mut layers = bound
            .prepare(12.try_into().unwrap(), &stop, &mut stats)
            .unwrap();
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
                        unreliable_quality: if adversarial && rng.random() {
                            rng.random_range(0..500)
                        } else {
                            0
                        },
                        ..state
                    },
                    slow_steps: 0,
                    parent: 0,
                    action: None,
                });
                let actions: Vec<_> =
                    SharedAction::all(&checked, state.effects, run.len(), layer).collect();
                for shared in &actions {
                    if shared.frozen().is_none() {
                        continue;
                    }
                    let Some(Child::Unfinished(after)) = layer.after(shared.steps()) else {
                        unreachable!()
                    };
                    let mut blocks = Vec::new();
                    StateBlock::fill(&mut blocks, &run, |v| v.state, &actions);
                    let change = shared.change().unwrap();
                    let states = blocks[0].after(change, sim.max_cp.into());
                    let upper = shared.frozen().unwrap().upper(states);
                    for (label, upper) in run.iter().zip(upper.to_array()) {
                        if let Ok(child) = use_action_combo(&s, label.state, shared.action())
                            && !child.is_final(&sim)
                        {
                            let allowed = after.allows(child);
                            assert_eq!(
                                upper >= 0,
                                allowed,
                                "{axis:?} {adversarial} {:?}",
                                shared.action()
                            );
                            live += usize::from(allowed);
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
fn the_bound_allows_every_prefix_of_a_real_macro() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(0);
    for axis in [Axis::Progress, Axis::Quality].repeat(3) {
        let (s, actions) = crate::tropical::horizon::tests::random_craft(&mut rng, 8);
        let sim = &s.simulator_settings;
        let steps = actions.iter().map(|a| a.steps()).sum::<u8>();
        let steps = NonZeroU8::new(steps).unwrap();
        let settings = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut bound = Bound::without_contour(settings, axis, &stop, &mut stats).unwrap();
        assert!(bound.candidate_lengths.contains(&steps.get()));
        // Also check the tables that this adds.
        let check = bound.choose_prices(steps, Updates(u64::MAX), &stop, &mut stats);
        assert!(check == Ok(Verdict::Unknown));
        let mut layers = bound.prepare(steps, &stop, &mut stats).ok().unwrap();
        let mut layer = layers.next_layer(0).unwrap();
        let mut state = SimulationState::new(sim);
        for action in &actions[..actions.len() - 1] {
            state = use_action_combo(&s, state, *action).unwrap();
            let Some(Child::Unfinished(child)) = layer.after(action.steps().try_into().unwrap())
            else {
                unreachable!()
            };
            assert!(child.allows(state), "{actions:?} {action:?}");
            for _ in 0..action.steps() {
                layer = layers.next_layer(0).unwrap();
            }
        }
    }
}

#[test]
fn chosen_prices_lower_the_bound_of_the_root_and_do_not_exclude_a_real_macro() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(0);
    let (mut lowered, mut excluded) = (0, 0);
    for axis in [Axis::Progress, Axis::Quality].repeat(3) {
        let (s, actions) = crate::tropical::horizon::tests::random_craft(&mut rng, 12);
        let total = actions.iter().map(|a| a.steps()).sum::<u8>();
        let settings = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut bound = Bound::without_contour(settings, axis, &stop, &mut stats).unwrap();
        for steps in *bound.candidate_lengths.start()..=total {
            bound
                .prices
                .extend_all_to(steps, &stop, &mut stats)
                .unwrap();
            let upper = |bound: &Bound| {
                let prices = &bound.prices;
                let tables = prices.tables.iter();
                tables.map(|table| prices.root.upper(table, steps)).min()
            };
            let (before, count) = (upper(&bound), bound.prices.tables.len());
            let work = bound.prices.table_work(steps);
            let length = NonZeroU8::new(steps).unwrap();
            for tables in [0, 20] {
                let limit = Updates(bound.chosen_work.0 + tables * work.0 + work.0 - 1);
                let check = bound
                    .choose_prices(length, limit, &stop, &mut stats)
                    .unwrap();
                assert!(bound.chosen_work <= limit);
                assert!(bound.prices.tables.len() <= count.max(LARGE_SEARCH_PRICES));
                assert!(steps < total || check == Verdict::Unknown, "{actions:?}");
                if tables == 0 {
                    assert_eq!((upper(&bound), bound.prices.tables.len()), (before, count));
                } else {
                    assert_eq!(check == Verdict::Excluded, bound.prices.excludes(steps));
                }
            }
            assert!(upper(&bound) <= before);
            lowered += usize::from(upper(&bound) < before);
        }
        // `build` excluded this length. Keep only a table that does not exclude it.
        let shorter = NonZeroU8::new(bound.candidate_lengths.start() - 1).unwrap();
        let price = Prices::default();
        bound.prices.tables = vec![build(&bound.prices.graph, price, shorter.get())];
        if !bound.prices.excludes(shorter.get()) {
            let check = bound.choose_prices(shorter, Updates(u64::MAX), &stop, &mut stats);
            assert!(check == Ok(Verdict::Excluded));
            excluded += 1;
        }
    }
    assert!(lowered > 5 && excluded > 2, "{lowered} {excluded}");
}

#[test]
fn durability_units_round_up() {
    for durability in 0..=i32::from(u16::MAX) {
        let expected = (durability as u32).div_ceil(5) as i32;
        let units = durability_units(durability);
        assert!(units == expected || (durability >= 43_688 && units == expected + 1));
    }
}
