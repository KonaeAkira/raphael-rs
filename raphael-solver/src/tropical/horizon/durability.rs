//! A second projection with exact durability, buff timers and step count.
//! Dropping quality removes constraints. For any nonnegative price p a
//! legal suffix earns at most p*CP + max(sum(progress - p*CP_spent)).
//! A clipped refund only decreases the CP available on a real path.
use super::{
    length_table::{LengthTable, Shape},
    *,
};
use raphael_sim::{Effects, SpecialQualityState, TricksOfTheTrade};
use rustc_hash::FxHashMap;
use wide::i32x4;

type Key = (u16, Effects);
fn key(s: SimulationState) -> Key {
    // `Graph::compile` allows quality in every state, so `Forbidden` would only duplicate rows.
    let effects = s
        .effects
        .strip_quality_effects()
        .with_special_quality_state(SpecialQualityState::Normal);
    (s.durability, effects)
}

#[derive(Clone, Copy, PartialOrd, Ord, PartialEq, Eq)]
struct Edge {
    steps: usize,
    /// `None` if the action ends the craft.
    child: Option<NodeId>,
    gain: u16,
    cp: i32,
}

pub(super) struct Table {
    target: u16,
    index: FxHashMap<Key, NodeId>,
    values: LengthTable<i32x4>,
    price: i32x4,
}

struct Graph {
    index: FxHashMap<Key, NodeId>,
    rows: Vec<Vec<Edge>>,
}
impl Graph {
    fn compile(settings: CheckedSettings, stop: &AtomicFlag) -> Result<Self, BoundError> {
        const CP: u16 = 2000;
        let sim = &settings.simulator_settings;
        let mut todo = vec![key(SimulationState::new(sim))];
        let mut index = FxHashMap::default();
        index.insert(todo[0], NodeId(0));
        let mut rows = vec![];
        let mut settings = *settings;
        settings.simulator_settings.max_progress = u16::MAX;
        // The simulator limits CP to `max_cp`, so leave room for the CP that Tricks restores.
        settings.simulator_settings.max_cp = CP + TricksOfTheTrade::CP_RESTORE;
        while rows.len() < todo.len() {
            if stop.is_set() {
                return Err(BoundError::Interrupted);
            }
            if todo.len() > NODE_LIMIT {
                return Err(BoundError::Unavailable);
            }
            let (durability, effects) = todo[rows.len()];
            // Remove only guards on dropped fields. Both free touches
            // have the same timing but complementary Expedience guards.
            let mut s = SimulationState {
                cp: CP,
                durability,
                progress: 0,
                quality: 0,
                unreliable_quality: 0,
                effects: effects
                    .with_inner_quiet(10)
                    .with_quick_innovation_available(true),
            };
            let mut edges = vec![];
            for via in FULL_SEARCH_ACTIONS {
                s.effects
                    .set_expedience(via == ActionCombo::Single(Action::DaringTouch));
                let Ok(after) = use_action_combo(&settings, s, via) else {
                    continue;
                };
                let child = if after.durability == 0 || after.progress == u16::MAX {
                    None
                } else {
                    Some(*index.entry(key(after)).or_insert_with(|| {
                        todo.push(key(after));
                        NodeId(todo.len() - 1)
                    }))
                };
                edges.push(Edge {
                    steps: usize::from(via.steps()),
                    child,
                    gain: after.progress,
                    cp: i32::from(CP) - i32::from(after.cp),
                });
            }
            edges.sort_unstable();
            edges.dedup();
            rows.push(edges);
        }
        Ok(Self { index, rows })
    }
}

// In the absence of a useful length envelope, evaluate the same graph
// without a step limit. A progress shortfall excludes a completion at
// *every* quality. Only a completed table supplies an upper bound.
pub(super) fn progress_upper_bound(
    settings: CraftSettings,
    stop: &AtomicFlag,
    stats: &mut Statistics,
) -> Result<u16, BoundError> {
    use wide::u16x8;
    const W: usize = 8;
    let sim = &settings.simulator_settings;
    let Graph { rows, index } = Graph::compile(*settings, stop)?;
    let n = rows.len();
    let mut credit = vec![0; n];
    for ((_, effects), &NodeId(id)) in &index {
        credit[id] =
            i32::from(TricksOfTheTrade::CP_RESTORE) * i32::from(effects.heart_and_soul_available());
    }
    let limit = i32::from(sim.max_cp) + credit[0];
    let mut parents = vec![vec![]; n];
    let mut degree = vec![0; n];
    let mut graph = Vec::with_capacity(n);
    for (i, row) in rows.into_iter().enumerate() {
        let mut arcs = Vec::with_capacity(row.len());
        for e in row {
            if e.gain == 0 && e.child.is_none_or(|child| child == NodeId(i)) {
                continue;
            }
            // A refund of at most twenty CP consumes the corresponding
            // credit. Ignoring clipping can only increase available CP.
            let need = credit[i] + e.cp.max(0);
            let cost = (e.child).map_or(need, |NodeId(child)| e.cp + credit[i] - credit[child]);
            if cost < 0 {
                return Err(BoundError::Unavailable);
            }
            if need.max(cost) <= limit {
                arcs.push((need.max(cost) as usize, cost as usize, e.child, e.gain));
            }
        }
        arcs.sort_unstable();
        arcs.dedup();
        for &(_, cost, child, _) in &arcs {
            if cost < W
                && let Some(NodeId(child)) = child
            {
                parents[child].push(i);
                degree[i] += 1;
            }
        }
        graph.push(arcs);
    }
    // A debit of W or more only reads earlier blocks. Reject the
    // projection if the remaining dependencies cannot be ordered.
    let mut order: Vec<_> = (0..n).filter(|&i| degree[i] == 0).collect();
    for t in 0..n {
        let child = *order.get(t).ok_or(BoundError::Unavailable)?;
        for &i in &parents[child] {
            degree[i] -= 1;
            if degree[i] == 0 {
                order.push(i);
            }
        }
    }
    let limit = limit as usize;
    let stride = (limit + 1).next_multiple_of(W) + W;
    let len = n.checked_mul(stride).ok_or(BoundError::Unavailable)?;
    if len > MAXIMUM_TABLE_BYTES / size_of::<u16>() {
        return Err(BoundError::Unavailable);
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| BoundError::Unavailable)?;
    values.resize(len, 0u16);
    stats.bound_states += n;
    stats.bound_values += len;
    for t in (0..=limit).step_by(W) {
        if stop.is_set() {
            return Err(BoundError::Interrupted);
        }
        for &i in &order {
            let mut best = u16x8::splat(0);
            for &(need, cost, child, gain) in &graph[i] {
                if need >= t + W {
                    break;
                }
                let mut v = u16x8::splat(gain);
                if let Some(NodeId(child)) = child {
                    let p = child * stride + W + t - cost;
                    let gains = values[p..].first_chunk::<W>();
                    v = v
                        .saturating_add(u16x8::new(*gains.expect("a row ends with a spare block")));
                }
                if need > t {
                    let mut valid = v.to_array();
                    valid[..need - t].fill(0);
                    v = u16x8::new(valid);
                }
                best = best.max(v);
            }
            let p = i * stride + W + t;
            values[p..p + W].copy_from_slice(&best.to_array());
        }
        if values[W + limit.min(t + W - 1)] >= sim.max_progress {
            // The exact bound cannot exclude the target, so the trivial bound is enough.
            return Ok(u16::MAX);
        }
    }
    Ok(values[W + limit])
}

impl Table {
    pub(super) fn build(
        settings: HorizonSettings,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, BoundError> {
        let Graph { rows, index } = Graph::compile(*settings, stop)?;
        let sim = &settings.simulator_settings;
        // Policy only. Include free CP and prices up to one base
        // progress per eight CP. Any nonnegative vector is safe.
        let base = i32::from(sim.base_progress);
        let price = i32x4::new([0, base / 32, base / 16, base / 8]);
        let n = rows.len();
        // One vector for each node.
        let shape = Shape { nodes: n, width: 1 };
        let mut values = LengthTable::new(shape, |node| node).ok_or(BoundError::Unavailable)?;
        for k in 0..=usize::from(DEFAULT_HORIZON) {
            if stop.is_set() {
                return Err(BoundError::Interrupted);
            }
            // Permit stopping early. Real paths can finish on a
            // durability-breaking synthesis but cannot continue.
            let fill = |past: &LengthTable<_>, NodeId(i), best: &mut [i32x4]| {
                for e in &rows[i] {
                    // `continue` makes formal verification easier than `break`, because the bound
                    // is then correct for any order of the edges.
                    if e.steps > k {
                        continue;
                    }
                    let mut v = i32x4::splat(i32::from(e.gain)) - price * i32x4::splat(e.cp);
                    if let Some(child) = e.child {
                        v += past.row(k - e.steps, child)[0];
                    }
                    best[0] = best[0].max(v);
                }
            };
            values
                .add(i32x4::splat(0), fill)
                .map_err(|_| BoundError::Unavailable)?;
        }
        stats.bound_states += n;
        stats.bound_values += 4 * values.count() * values.size();
        Ok(Self {
            target: sim.max_progress,
            index,
            values,
            price,
        })
    }

    /// One upper bound for each price, or `None` if the table does not cover the state.
    fn upper(&self, s: SimulationState, k: u8) -> Option<[i32; 4]> {
        let k = usize::from(k);
        if k >= self.values.count() {
            return None;
        }
        let &node = self.index.get(&key(s))?;
        let cp = i32x4::splat(i32::from(s.cp));
        Some((self.values.row(k, node)[0] + self.price * cp).to_array())
    }

    pub(super) fn allows(&self, s: SimulationState, k: u8) -> bool {
        let missing = i32::from(self.target.saturating_sub(s.progress));
        self.upper(s, k)
            .is_none_or(|upper| upper.into_iter().all(|v| v >= missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SolverSettings;
    use crate::tropical::tests::settings;
    use Action::*;

    fn exact(settings: SolverSettings, state: SimulationState, k: u8, table: &Table) -> u16 {
        if state.is_final(&settings.simulator_settings) || k == 0 {
            return state.progress;
        }
        let mut best = state.progress;
        for via in FULL_SEARCH_ACTIONS {
            if via.steps() <= k
                && let Ok(child) = use_action_combo(&settings, state, via)
            {
                best = best.max(exact(settings, child, k - via.steps(), table));
            }
        }
        for upper in table.upper(state, k).unwrap() {
            assert!(
                upper >= i32::from(best - state.progress),
                "{state:?} {k} {best} {upper}"
            );
        }
        best
    }

    #[test]
    fn every_price_covers_exact_progress_after_any_prefix() {
        let stop = AtomicFlag::new();
        for actions in [
            &[
                BasicSynthesis,
                CarefulSynthesis,
                Veneration,
                Groundwork,
                WasteNot,
                Manipulation,
                MasterMend,
            ][..],
            &[
                BasicTouch,
                CarefulSynthesis,
                PrudentSynthesis,
                TrainedPerfection,
                TricksOfTheTrade,
                HeartAndSoul,
                IntensiveSynthesis,
                MuscleMemory,
                QuickInnovation,
            ][..],
            &[
                RapidSynthesis,
                HastyTouch,
                DaringTouch,
                StellarSteadyHand,
                Groundwork,
                DelicateSynthesis,
            ][..],
            &[
                TrainedEye,
                BasicTouch,
                BasicSynthesis,
                MuscleMemory,
                Veneration,
                Manipulation,
            ][..],
        ] {
            let mut s = settings(actions);
            if actions.contains(&StellarSteadyHand) {
                s.simulator_settings.stellar_steady_hand_charges = 1;
            }
            s.simulator_settings.max_durability = 25;
            s.simulator_settings.max_progress = 900;
            let t = Table::build(
                HorizonSettings::new(CraftSettings::new(s).unwrap()),
                &stop,
                &mut Statistics::default(),
            )
            .unwrap();
            for cp in [0, 7, 18, 86, 164, 165, 275] {
                let mut state = SimulationState::new(&s.simulator_settings);
                state.cp = cp;
                let achieved = exact(s, state, 6, &t);
                if achieved > 0 {
                    let mut probe = s;
                    probe.simulator_settings.max_cp = cp;
                    probe.simulator_settings.max_progress = achieved;
                    // The exact walk may have used a clipped refund. Lifting
                    // the clip never justifies declaring it impossible.
                    assert!(
                        progress_upper_bound(
                            CraftSettings::new(probe).unwrap(),
                            &stop,
                            &mut Statistics::default()
                        )
                        .is_ok_and(|upper| upper >= achieved)
                    );
                }
            }
        }
    }

    // Without a price on CP, the bound is exact when no action depends on what the table drops.
    #[test]
    fn a_free_price_gives_the_exact_progress_with_enough_cp() {
        let mut s = settings(&[
            BasicSynthesis,
            Veneration,
            Groundwork,
            WasteNot,
            Manipulation,
            HeartAndSoul,
            IntensiveSynthesis,
        ]);
        s.simulator_settings.max_cp = 1000;
        s.simulator_settings.max_durability = 25;
        s.simulator_settings.max_progress = u16::MAX;
        let checked = CraftSettings::new(s).unwrap();
        let stop = AtomicFlag::new();
        let table = Table::build(
            HorizonSettings::new(checked),
            &stop,
            &mut Statistics::default(),
        )
        .unwrap();
        let state = SimulationState::new(&s.simulator_settings);
        for k in 0..=7 {
            let achieved = exact(s, state, k, &table);
            assert_eq!(
                table.upper(state, k).unwrap()[0],
                i32::from(achieved),
                "{k}"
            );
        }
    }

    #[test]
    fn progress_shortfall_requires_a_global_upper_bound() {
        let mut s = settings(&[BasicSynthesis, CarefulSynthesis, BasicTouch]);
        s.simulator_settings.max_cp = 14;
        s.simulator_settings.max_durability = 20;
        s.simulator_settings.base_progress = 100;
        let stop = AtomicFlag::new();
        for (target, impossible) in [(240, false), (360, false), (361, true)] {
            s.simulator_settings.max_progress = target;
            assert_eq!(
                progress_upper_bound(
                    CraftSettings::new(s).unwrap(),
                    &stop,
                    &mut Statistics::default()
                )
                .unwrap()
                    < target,
                impossible
            );
        }
    }
}
