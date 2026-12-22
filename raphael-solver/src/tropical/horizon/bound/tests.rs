use super::*;
use crate::tropical::tests::settings;

fn graph(s: SolverSettings, axis: Axis) -> Graph {
    Graph::compile(s, axis, &AtomicFlag::new()).unwrap()
}

fn scalar_check(table: &PriceTable, g: &Graph) {
    for index in 0..table.values.len() {
        let k = index / g.size();
        let id = (index % g.size()) / g.rows;
        let p = index % g.rows;
        let mut best = if k == 0 && p == 0 { 0 } else { NEG };
        if k > 1 {
            let MaxPlus(v) = table.values[(k - 1) * g.size() + g.tick[id] * g.rows + p];
            if v > NEG / 2 {
                best = v + table.price.tick;
            }
        }
        for e in &g.edges[id] {
            if k < e.steps || (k == e.steps && !e.synthesis) {
                continue;
            }
            let MaxPlus(v) = table.values
                [(k - e.steps) * g.size() + e.child * g.rows + p.saturating_sub(e.gain)];
            if v > NEG / 2 {
                let weight = UNIT * e.reward - table.price.cp * e.cp - table.price.dur * e.dur;
                best = best.max(v + weight);
            }
        }
        let MaxPlus(v) = table.values[index];
        assert_eq!(best, if v < NEG / 2 { NEG } else { v }, "{k} {id} {p}");
    }
}

#[test]
fn perfection_prices_both_witnesses_in_order_even_at_a_tie() {
    // Basic Touch, a credited tick and Groundwork.
    let path = Term::new(100, [-36, -6, 1]);
    let alternatives = path * optional_perfection();
    assert!(
        alternatives
            .into_iter()
            .eq([path, Term::new(100, [-36, -2, 0])])
    );
    let mut state =
        SimulationState::new(&settings(&[Action::TrainedPerfection]).simulator_settings);
    state.effects.set_manipulation(3);
    for tick in [5, 12, 20] {
        let price = Prices {
            cp: 1,
            dur: 3,
            tick,
        };
        let best = alternatives.eval(price.coordinates(), UNIT);
        assert_eq!(best.0, UNIT * 100 - 36 - 18 + tick.max(12));
        assert_eq!(best, price.value(path) * price.perfection(state.effects));

        // Two remaining lines allow only one more Manipulation tick.
        let budget = i32::from(state.cp) + 3 * (i32::from(state.durability / 5) + 2);
        for (available, active, bonus) in [
            (true, false, (12 - tick).max(0)),
            (false, true, 12),
            (false, false, 0),
        ] {
            let mut state = state;
            state.effects.set_trained_perfection_available(available);
            state.effects.set_trained_perfection_active(active);
            assert_eq!(price.credit(state, 2).0, budget + bonus);
        }
    }
}

#[test]
fn signed_simd_cells_match_scalar_max_plus_and_attaining_walks() {
    use Action::*;
    let s = settings(&[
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
    let root = SimulationState::new(&s.simulator_settings);
    let g = graph(s, Axis::Progress);
    for cp in [0, 100, 3200] {
        let x = PriceDomain::new(&s.simulator_settings)
            .prices([cp, 4000, 0], i64::from(UNIT))
            .unwrap();
        let table = PriceTable::build(&g, 6, x, &AtomicFlag::new()).unwrap();
        scalar_check(&table, &g);
        let mut stats = Statistics::default();
        let mut delayed = PriceTable::new(&g, 6, x, &mut stats).unwrap();
        for k in [1, 1, 4, 2, 6] {
            let used = (delayed.values.len() / g.size()).max(k + 1);
            delayed
                .extend(&g, k, &AtomicFlag::new(), &mut stats)
                .unwrap();
            assert_eq!(delayed.values, table.values[..used * g.size()]);
            assert_eq!(stats.bound_values, used * g.size());
            assert_eq!(stats.bound_states, used * g.edges.len());
        }
        for k in 1..=6 {
            for p in 0..g.rows {
                let cut = table.witness(&g, root, k, p);
                assert_eq!(cut.is_some(), table.upper(root, k, p) != NEG);
            }
        }
    }
}

#[test]
fn kink_between_opposite_marginal_costs() {
    let s = settings(&[]);
    let domain = PriceDomain::new(&s.simulator_settings);
    let (lo, den, next) = domain.lower(&[
        Cut::default(),
        Cut {
            q: 100,
            g: [-2, 0, 0],
        },
        Cut {
            q: 80,
            g: [1, 0, 0],
        },
    ]);
    assert_eq!(3 * lo, 260 * den);
    assert_eq!(next.unwrap().cp, (20 * UNIT + 1) / 3);
}

// For each reachable prefix and exact suffix length, maximize raw quality by
// enumeration. Every tested price must cover this value by itself.
struct Check<'a> {
    settings: SolverSettings,
    g: &'a Graph,
    tables: &'a [PriceTable],
    verified: usize,
}
impl Check<'_> {
    fn best(&mut self, state: SimulationState, k: usize) -> Option<u16> {
        if state.is_final(&self.settings.simulator_settings) {
            return (k == 0 && state.progress >= self.settings.max_progress())
                .then_some(state.quality);
        }
        let mut best = None;
        for a in FULL_SEARCH_ACTIONS {
            let lines = usize::from(a.steps());
            if lines <= k
                && let Ok(child) = use_action_combo(&self.settings, state, a)
            {
                best = best.max(self.best(child, k - lines));
            }
        }
        if let Some(quality) = best
            && let Some(&id) = self.g.index.get(&self.g.grid.key(state.effects))
        {
            let demand = usize::from(self.settings.max_progress() - state.progress).saturating_sub(
                if state.effects.muscle_memory() > 0 {
                    self.g.grid.mm
                } else {
                    0
                },
            );
            // In the transposed table this exact suffix certifies that
            // the progress demand can be met at any smaller quality target.
            let (columns, reward) = if self.g.grid.axis == Axis::Quality {
                let q = self.settings.max_quality().min(quality);
                self.g.grid.project(demand, q.saturating_sub(state.quality))
            } else {
                self.g.grid.project(demand, quality - state.quality)
            };
            let pos = id * self.g.rows + columns;
            let required = reward * UNIT;
            for table in self.tables {
                assert!(
                    table.upper(state, k, pos) >= required,
                    "{k} {state:?} {quality} {:?}",
                    table.price
                );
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
        for axis in [Axis::Progress, Axis::Quality] {
            let g = graph(s, axis);
            let domain = PriceDomain::new(&s.simulator_settings);
            let prices = [
                [0, 0, 0],
                [0, 70, 0],
                [9, 110, 5],
                [30, 160, 0],
                [1, 5, 500],
            ];
            let tables = prices.map(|x| {
                PriceTable::build(&g, 5, domain.prices(x, 1).unwrap(), &AtomicFlag::new()).unwrap()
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
