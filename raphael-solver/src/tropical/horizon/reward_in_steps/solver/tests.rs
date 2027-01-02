use super::*;
use crate::tropical::{
    CheckedSettings, CraftSettings,
    bound_table::FrozenBound,
    horizon::{
        pareto_front::Label,
        reward_in_exact_steps,
        reward_in_steps::{
            prices::tests::solution,
            remaining_steps::Child,
            template_graph::{
                UNRELIABLE_LEVELS,
                tests::{graph, pairs},
            },
        },
    },
    shared_action::SharedAction,
    state_block::StateBlock,
    tests::settings,
};
use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
};
use dp_tables::Outcomes;
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{Action, ActionMask};
use rustc_hash::FxHashMap;

impl RewardInSteps {
    pub(in crate::tropical::horizon) fn without_contour(
        settings: HorizonSettings,
        requirement: Requirement,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, NoAnswer> {
        Self::build(
            settings,
            requirement,
            reward_in_exact_steps,
            |_| false,
            &MemoryBudget::unlimited(),
            stop,
            stats,
        )
    }
}

fn build(g: &TemplateGraph, price: Prices, end: u8) -> PriceTable {
    let mut table = PriceTable::new(g, price).unwrap();
    let mut stats = Statistics::default();
    table.extend(end, &AtomicFlag::new(), &mut stats).unwrap();
    table
}

fn craft_root(g: &TemplateGraph) -> Root {
    let sim = &g.model.settings.simulator_settings;
    let (demand, reward) = g.model.terms.root(sim);
    Root {
        state: SimulationState::new(sim),
        places: g.find(Effects::initial(sim), AFTER_NORMAL).unwrap(),
        demand,
        target: reward * UNIT,
    }
}

/// The values of length `k` for every node and every demand.
fn values(g: &TemplateGraph, table: &PriceTable, k: u8) -> Vec<i32> {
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

fn length_count(g: &TemplateGraph, table: &PriceTable) -> usize {
    table.table.filled_cells() / g.for_prices(table.price).cells_per_budget()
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
        let bound =
            RewardInSteps::without_contour(checked, Requirement::Progress, &stop, &mut stats)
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
    let g = graph(settings(&[Action::BasicSynthesis]), Requirement::Progress);
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let price = |cp| Prices {
        cp,
        ..Prices::default()
    };
    let mut price_tables = PriceTables::new(g, PricePlan::new(203).unwrap()).unwrap();
    for cp in 0..6 {
        price_tables.add(price(cp)).unwrap();
    }
    // Six tables of 33 layers fit in 203 layers. Six of 34 do not.
    for (end, oldest) in [(30, 0), (32, 0), (33, 1), (39, 1), (40, 2)] {
        price_tables
            .extend_to(end, &stop, &mut stats, |_| true)
            .unwrap();
        assert!(price_tables.tables.iter().map(|t| t.price.cp).eq(oldest..6));
        for table in &price_tables.tables {
            assert_eq!(
                length_count(&price_tables.graph, table),
                usize::from(end) + 1
            );
        }
    }
}

// `next_layer` must keep every length that the layer reads, and `prepare` must fill the others
// again.
#[test]
fn freed_lengths_do_not_change_the_bound() {
    let mut rng = StdRng::seed_from_u64(0);
    let stop = AtomicFlag::new();
    for (requirement, adversarial) in [
        (Requirement::Progress, false),
        (Requirement::Quality, false),
        (Requirement::Quality, true),
    ] {
        let mut s = settings(&[]);
        s.simulator_settings.allowed_actions = ActionMask::all();
        s.simulator_settings.max_progress = 1000;
        s.simulator_settings.max_quality = 1000;
        s.simulator_settings.adversarial = adversarial;
        let sim = s.simulator_settings;
        let checked = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut freed =
            RewardInSteps::without_contour(checked, requirement, &stop, &mut stats).unwrap();
        let mut full =
            RewardInSteps::without_contour(checked, requirement, &stop, &mut stats).unwrap();
        let (mut live, mut total) = (0, 0);
        for horizon in (14..=16).filter_map(NonZeroU8::new) {
            let mut expected = full.prepare(horizon, &stop, &mut stats).unwrap();
            let mut layers = freed.prepare(horizon, &stop, &mut stats).unwrap();
            let mut left = horizon.get();
            let [price_tables, all] = [&layers.bound.price_tables, &expected.bound.price_tables];
            for (table, expected) in price_tables.tables.iter().zip(&all.tables) {
                for k in 0..left {
                    let expected = values(&all.graph, expected, k);
                    assert_eq!(values(&price_tables.graph, table, k), expected);
                }
            }
            while let Some(expected) = expected.next_layer(0) {
                let layer = layers.next_layer(usize::MAX).unwrap();
                let price_tables = &layer.bound.price_tables;
                for table in &price_tables.tables {
                    assert_eq!(length_count(&price_tables.graph, table), left.into());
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
    let mut bound =
        RewardInSteps::without_contour(checked, Requirement::Quality, &stop, &mut stats).unwrap();
    let tables = [0, 100].map(|cp| {
        let price = Prices {
            cp,
            ..Prices::default()
        };
        build(&bound.price_tables.graph, price, 8)
    });
    bound.price_tables.tables = tables.into();
    let mut layers = bound
        .prepare(9.try_into().unwrap(), &stop, &mut stats)
        .unwrap();
    for _ in 0..3 {
        layers.next_layer(0).unwrap();
    }
    // Six steps are left after this layer, so it reads the lengths up to 6.
    for sizes in [&[7, 7][..], &[7]] {
        assert_eq!(layers.free_least_useful(), Some(()));
        let price_tables = &layers.bound.price_tables;
        let counts = price_tables.tables.iter();
        let counts = counts.map(|table| length_count(&price_tables.graph, table));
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
    for (s, requirement, exact) in [
        (all, Requirement::Progress, true),
        (all, Requirement::Quality, true),
        (adversarial, Requirement::Quality, true),
        (adversarial, Requirement::Progress, true),
        (prudent, Requirement::Progress, false),
    ] {
        let priced = Prices {
            cp: 100,
            durability: 0,
            wait: 50,
            heart_and_soul: 70,
        };
        for price in [Prices::default(), priced] {
            let g = graph(s, requirement);
            let root = craft_root(&g);
            let shared = build(&g, price, 6);
            let mut without = graph(s, requirement);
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
    // Basic Touch, a credited wait and Groundwork.
    let path = Term::new(100, [-36, -6, 1, 0]);
    let alternatives = path * optional_perfection();
    assert!(
        alternatives
            .into_iter()
            .eq([path, Term::new(100, [-36, -2, 0, 0])])
    );
    let settings = settings(&[Action::BasicSynthesis, Action::TrainedPerfection]);
    let g = graph(settings, Requirement::Progress);
    let mut state = SimulationState::new(&settings.simulator_settings);
    state.effects.set_manipulation(3);
    for wait in [5, 12, 20] {
        let price = Prices {
            cp: 1,
            durability: 3,
            wait,
            ..Prices::default()
        };
        let best = alternatives.eval(price.coordinates(), UNIT);
        assert_eq!(best.0, UNIT * 100 - 36 - 18 + wait.max(12));
        assert_eq!(best, price.value(path) * price.perfection(state.effects));

        let table = PriceTable::new(&g, price).unwrap();
        // Two remaining steps allow only one more Manipulation tick.
        let expected = i32::from(state.cp) + 3 * (i32::from(state.durability / 5) + 2);
        for (available, active, bonus) in [
            (true, false, (12 - wait).max(0)),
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
    let g = graph(settings, Requirement::Progress);
    let price = Prices {
        durability: 3,
        heart_and_soul: 7,
        ..Prices::default()
    };
    let table = PriceTable::new(&g, price).unwrap();
    let mut state = SimulationState::new(&settings.simulator_settings);
    state.durability = 0;
    // A state may overdraw its durability by one unit.
    for (manipulation, heart_and_soul, k, expected) in [
        (0, false, 6, 3),
        (3, false, 6, 3 * (1 + 3)),
        (3, false, 3, 3 * (1 + 2)),
        (0, true, 6, 3 + 7),
    ] {
        state.effects.set_manipulation(manipulation);
        state.effects.set_heart_and_soul_available(heart_and_soul);
        assert_eq!(table.credit(state.into(), state.effects, k).0, expected);
    }
}

/// Compute every value again from the changes of each move.
fn scalar_check(table: &PriceTable, g: &TemplateGraph) {
    let width = craft_root(g).demand as usize + 1;
    let ids: FxHashMap<Template, usize> =
        (g.graph.nodes().map(|(&node, _)| node)).zip(0..).collect();
    let lengths: Vec<_> = (0..=6).map(|k| values(g, table, k)).collect();
    let x = table.price;
    for (k, demand) in (0..=6_usize).flat_map(|k| (0..width).map(move |demand| (k, demand))) {
        let after = |(child, edge): (&Template, &Edge)| {
            let steps = usize::from(edge.steps);
            let rest = k.checked_sub(steps)?;
            let demand = demand.saturating_sub(edge.toward_demand.into());
            let value = if rest == 0 {
                (demand == 0 && edge.can_end).then_some(0)?
            } else {
                match lengths[rest][ids[child] * width + demand] {
                    NO_WALK => return None,
                    value => value,
                }
            };
            let changes = edge.changes(&g.changes).iter().map(|change| {
                UNIT * change.reward
                    + x.cp * i32::from(change.cp)
                    + x.durability * i32::from(change.durability)
                    + x.wait * i32::from(change.waits)
                    + x.heart_and_soul * i32::from(change.heart_and_soul)
            });
            Some(value + changes.max().unwrap() - UNIT * edge.less_value())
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
fn tables_match_the_changes_one_at_a_time_and_attaining_walks() {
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
        let g = graph(s, Requirement::Progress);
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

// For each reachable prefix and exact suffix length, maximize raw quality by
// enumeration. Every tested price must cover this value by itself.
struct Check<'a> {
    settings: SolverSettings,
    g: &'a TemplateGraph,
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
        let [first, second] = UNRELIABLE_LEVELS.cases(state.unreliable_quality);
        if let Some(quality) = best
            && self.g.find(state.effects, first.0).is_some()
        {
            let model = &self.g.model;
            let demand = model.progress_needed(state.effects) - i32::from(state.progress);
            // In the transposed table this exact suffix certifies that
            // the progress demand can be met at any smaller quality target.
            let q = if model.terms.requirement == Requirement::Quality {
                self.settings.max_quality().min(quality)
            } else {
                quality
            };
            for (unreliable_level, more) in [first, second] {
                let places = self.g.find(state.effects, unreliable_level).unwrap();
                let missing = (i32::from(q) - i32::from(state.quality) - more).max(0);
                let (demand, reward) = model.terms.project(demand.max(0), missing);
                for table in self.tables {
                    assert!(
                        table.upper(state, k, places, demand) >= reward * UNIT,
                        "{k} {state:?} {quality} {unreliable_level} {:?}",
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
        for (requirement, adversarial) in [Requirement::Progress, Requirement::Quality]
            .into_iter()
            .flat_map(|requirement| [false, true].map(|a| (requirement, a)))
        {
            s.simulator_settings.adversarial = adversarial;
            let g = graph(s, requirement);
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
fn upper_agrees_with_every_table_when_heart_and_soul_has_a_price() {
    let mut rng = StdRng::seed_from_u64(0);
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::all();
    s.simulator_settings.max_progress = 2000;
    s.simulator_settings.max_quality = 2000;
    for (requirement, adversarial) in [
        (Requirement::Progress, false),
        (Requirement::Quality, false),
        (Requirement::Progress, true),
        (Requirement::Quality, true),
    ] {
        s.simulator_settings.adversarial = adversarial;
        let sim = s.simulator_settings;
        let checked = CheckedSettings::new(s).unwrap();
        let g = graph(s, requirement);
        let domain = PriceDomain::new(&sim).unwrap();
        let tables = [[0, 60, 20, 90], [5, 0, 10, 0], [1, 5, 10, 50]].map(|x| {
            let price = domain.prices(solution(x, 1)).unwrap();
            build(&g, price, 8)
        });
        let mut price_tables = PriceTables::new(g, PricePlan::new(203).unwrap()).unwrap();
        price_tables.tables = tables.into();
        let mut bound = RewardInSteps {
            price_tables,
            spent_work: CellUpdates::default(),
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
                                "{requirement:?} {adversarial} {:?}",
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
    for requirement in [Requirement::Progress, Requirement::Quality].repeat(3) {
        let (s, actions) = crate::tropical::horizon::tests::random_craft(&mut rng, 8);
        let sim = &s.simulator_settings;
        let steps = actions.iter().map(|a| a.steps()).sum::<u8>();
        let steps = NonZeroU8::new(steps).unwrap();
        let settings = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut bound =
            RewardInSteps::without_contour(settings, requirement, &stop, &mut stats).unwrap();
        assert!(bound.candidate_lengths.contains(&steps.get()));
        // Also check the tables that this adds.
        let check = bound.check_length(steps, CellUpdates(u64::MAX), &stop, &mut stats);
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
    for requirement in [Requirement::Progress, Requirement::Quality].repeat(3) {
        let (s, actions) = crate::tropical::horizon::tests::random_craft(&mut rng, 12);
        let total = actions.iter().map(|a| a.steps()).sum::<u8>();
        let settings = HorizonSettings::new(CraftSettings::new(s).unwrap());
        let mut stats = Statistics::default();
        let mut bound =
            RewardInSteps::without_contour(settings, requirement, &stop, &mut stats).unwrap();
        for steps in *bound.candidate_lengths.start()..=total {
            bound
                .price_tables
                .extend_all_to(steps, &stop, &mut stats)
                .unwrap();
            let upper = |bound: &RewardInSteps| {
                let price_tables = &bound.price_tables;
                let tables = price_tables.tables.iter();
                tables
                    .map(|table| price_tables.root.upper(table, steps))
                    .min()
            };
            let (before, count) = (upper(&bound), bound.price_tables.tables.len());
            let work = bound.price_tables.table_work(steps);
            let length = NonZeroU8::new(steps).unwrap();
            for tables in [0, 20] {
                let limit = CellUpdates(bound.spent_work.0 + tables * work.0 + work.0 - 1);
                let check = bound
                    .check_length(length, limit, &stop, &mut stats)
                    .unwrap();
                assert!(bound.spent_work <= limit);
                assert!(bound.price_tables.tables.len() <= count.max(LARGE_SEARCH_PRICES));
                assert!(steps < total || check == Verdict::Unknown, "{actions:?}");
                if tables == 0 {
                    assert_eq!(
                        (upper(&bound), bound.price_tables.tables.len()),
                        (before, count)
                    );
                } else {
                    assert_eq!(
                        check == Verdict::Impossible,
                        bound.price_tables.excludes(steps)
                    );
                }
            }
            assert!(upper(&bound) <= before);
            lowered += usize::from(upper(&bound) < before);
        }
        // `build` excluded this length. Keep only a table that does not exclude it.
        let shorter = NonZeroU8::new(bound.candidate_lengths.start() - 1).unwrap();
        let price = Prices::default();
        bound.price_tables.tables = vec![build(&bound.price_tables.graph, price, shorter.get())];
        if !bound.price_tables.excludes(shorter.get()) {
            let check = bound.check_length(shorter, CellUpdates(u64::MAX), &stop, &mut stats);
            assert!(check == Ok(Verdict::Impossible));
            excluded += 1;
        }
    }
    assert!(lowered > 5 && excluded > 2, "{lowered} {excluded}");
}
