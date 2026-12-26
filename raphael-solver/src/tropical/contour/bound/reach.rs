//! The most progress of a walk within a budget. It limits the columns that a table needs.
//!
//! Rows that differ only in effects on quality are merged, because there are far fewer of those.
//! A merged row has the moves of all its rows, so the result can be too high but never too low.
//! Formal verification therefore does not depend on which rows are merged.
use super::{Lanes, Refusal, Rows, W, policy, strip::Strip};
use crate::tropical::skyline::{self, Skyline};
use crate::{AtomicFlag, SolverException};
use raphael_sim::{Effects, SpecialQualityState};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::num::NonZeroU16;

/// Rows with the same group are merged. Rows with another offset or phase convert CP and
/// durability to budget differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Group {
    effects: Effects,
    offset: i32,
    phase: i32,
}

impl Group {
    pub(super) fn new(effects: Effects, offset: i32, phase: i32) -> Self {
        Self {
            effects: effects
                .strip_quality_effects()
                .with_special_quality_state(SpecialQualityState::Normal),
            offset,
            phase,
        }
    }
}

/// An `Arc` without its quality.
#[derive(Clone, Copy)]
struct Move {
    child: usize,
    gain: u16,
    delay: NonZeroU16,
    start: u16,
}

impl Skyline for Move {
    type Context = ();

    fn same_run(self, other: Self) -> bool {
        self.child == other.child
    }

    fn covers(self, other: Self, (): ()) -> bool {
        self.gain >= other.gain && self.delay <= other.delay && self.start <= other.start
    }
}

#[derive(Clone, Copy)]
enum Walk {
    /// A walk that led to a state and used the budget. `start` does not apply, because each action
    /// also had the budget that is left in that state.
    ToState,
    /// A walk that begins in a state with the budget.
    FromState,
}

impl Walk {
    /// The least budget with which the walk can make this move.
    fn need(self, m: Move) -> usize {
        match self {
            Self::ToState => m.delay.get().into(),
            Self::FromState => m.delay.get().max(m.start).into(),
        }
    }
}

/// The moves of each merged row. The first row contains the root.
struct Merged(Vec<Vec<Move>>);

impl Merged {
    fn new(rows: &Rows) -> Self {
        let mut index = FxHashMap::default();
        let mut ids = vec![0; rows.filled.len()];
        for &row in &rows.by_id {
            let row = usize::from(row);
            let next = index.len();
            ids[row] = *index.entry(rows.filled[row].group).or_insert(next);
        }
        let mut merged = vec![Vec::new(); index.len()];
        for (row, &id) in rows.filled.iter().zip(&ids) {
            for arc in row.arcs.iter() {
                let child = ids[usize::from(arc.child)];
                // Skip a move that adds no progress and stays in the same row.
                if arc.gain != 0 || child != id {
                    merged[id].push(Move {
                        child,
                        gain: arc.gain,
                        delay: arc.delay,
                        start: arc.start,
                    });
                }
            }
        }
        merged.par_iter_mut().for_each(|moves| {
            moves.sort_unstable_by_key(|m| m.child);
            let kept = skyline::remove_covered(moves, ());
            moves.truncate(kept);
        });
        Self(merged)
    }

    /// Compute the most progress of a walk from each row with each budget.
    fn fill(
        &self,
        walk: Walk,
        table: &mut Values,
        stop: &AtomicFlag,
    ) -> Result<(), SolverException> {
        table.reset();
        for t in (0..table.stride - W).step_by(W) {
            if stop.is_set() {
                return Err(SolverException::Interrupted);
            }
            // A move with a delay below `W` reads this block. Every delay is positive, so each
            // round completes at least one more budget, and the last round changes nothing.
            loop {
                let mut changed = false;
                // Most moves lead to a later row, so going backwards needs fewer rounds.
                for (i, moves) in self.0.iter().enumerate().rev() {
                    let at = table.position(i, t);
                    let old = table.block(at);
                    let new = moves.iter().fold(old, |best, &m| {
                        let need = walk.need(m);
                        if need >= t + W {
                            return best;
                        }
                        let from = table.position(m.child, t) - usize::from(m.delay.get());
                        let mut after = table.block(from).saturating_add(Lanes::splat(m.gain));
                        if need > t {
                            let mut valid = after.to_array();
                            valid[..need - t].fill(0);
                            after = Lanes::new(valid);
                        }
                        best.max(after)
                    });
                    if new != old {
                        table.values[at..at + W].copy_from_slice(&new.to_array());
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// A value for each budget of each merged row. Each row begins with an unused block, so that a
/// read from up to `W - 1` places before budget 0 stays inside the row.
///
/// Keeping `stride` with the values makes formal verification easier, because every position
/// depends on it.
struct Values {
    stride: usize,
    len: usize,
    values: Vec<u16>,
}

impl Values {
    fn new(rows: usize, h: usize) -> Result<Self, Refusal> {
        let stride = (h + 1).next_multiple_of(W) + W;
        let len = (rows.checked_mul(stride))
            .filter(|&len| len <= policy::TABLE_CELLS)
            .ok_or(Refusal::TableTooLarge)?;
        let mut values = Vec::new();
        (values.try_reserve_exact(len)).map_err(|_| Refusal::OutOfMemory)?;
        Ok(Self {
            stride,
            len,
            values,
        })
    }

    fn reset(&mut self) {
        self.values.clear();
        self.values.resize(self.len, 0);
    }

    fn position(&self, row: usize, t: usize) -> usize {
        row * self.stride + W + t
    }

    fn block(&self, at: usize) -> Lanes {
        let block = self.values[at..].first_chunk();
        Lanes::new(*block.expect("a position is at least `W` before the end"))
    }

    /// The values of each row from budget 0.
    fn rows(&self) -> impl Iterator<Item = &[u16]> {
        self.values.chunks_exact(self.stride).map(|row| &row[W..])
    }
}

/// An upper limit on progress. `u16::MAX` means that there is no limit.
///
/// The type makes formal verification easier, because only `within` interprets the number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Most(u16);

impl Most {
    /// The part of `target` that the limit allows.
    fn within(self, target: usize) -> usize {
        match self.0 {
            u16::MAX => target,
            value => target.min(value.into()),
        }
    }
}

/// The most progress with each budget up to the budget of the root.
struct Reach {
    from_root: Vec<Most>,
    from_any: Vec<Most>,
    /// The most progress of a macro. The last value of `from_root` can be higher, because
    /// `Walk::ToState` ignores `Arc::start`.
    of_macro: Most,
}

impl Reach {
    fn new(rows: &Rows, stop: &AtomicFlag) -> Result<Result<Self, Refusal>, SolverException> {
        let h = rows.filled[usize::from(rows.by_id[0])].limit as usize;
        let merged = Merged::new(rows);
        let mut table = match Values::new(merged.0.len(), h) {
            Ok(table) => table,
            Err(reason) => return Ok(Err(reason)),
        };
        merged.fill(Walk::ToState, &mut table, stop)?;
        let start = table.position(0, 0);
        let from_root = (table.values[start..=start + h].iter())
            .map(|&value| Most(value))
            .collect();
        merged.fill(Walk::FromState, &mut table, stop)?;
        let of_macro = Most(table.values[start + h]);
        let mut from_any = vec![0; h + 1];
        for row in table.rows() {
            for (most, &value) in from_any.iter_mut().zip(row) {
                *most = value.max(*most);
            }
        }
        Ok(Ok(Self {
            from_root,
            from_any: from_any.into_iter().map(Most).collect(),
            of_macro,
        }))
    }

    /// The columns of the layer with budget `t`. A state in this layer still needs at least
    /// `target` minus the most progress made before it. It cannot finish if it needs more than
    /// the most progress that is still possible.
    fn strip(&self, t: usize, target: usize) -> Strip {
        let made = self.from_root[self.from_root.len() - 1 - t];
        Strip::covering(
            target - made.within(target),
            self.from_any[t].within(target),
        )
    }
}

/// The columns of each layer up to the budget of the root. The first column never decreases from
/// one layer to the next.
///
/// Return `NoSolution` if `Reach` shows that no macro makes the progress of `target`. The limits of
/// `Reach` can be too high, so the table can still show this for other crafts.
pub(super) fn strips(
    rows: &Rows,
    target: usize,
    stop: &AtomicFlag,
) -> Result<Result<Vec<Strip>, Refusal>, SolverException> {
    let reach = match Reach::new(rows, stop)? {
        Ok(reach) => reach,
        Err(reason) => return Ok(Err(reason)),
    };
    if reach.of_macro.within(target) < target {
        return Err(SolverException::NoSolution);
    }
    let strips: Vec<_> = (0..reach.from_any.len())
        .map(|t| reach.strip(t, target))
        .collect();
    // `relax_strip` subtracts the first column of an earlier layer from that of a later one.
    debug_assert!(strips.is_sorted_by_key(|strip| strip.lo()));
    Ok(Ok(strips))
}

#[cfg(test)]
mod tests {
    use super::super::{Arc, Code, FillRow, Graph, Grid, Layout, Row, Specialists, Table};
    use super::*;
    use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS};
    use crate::tropical::{CheckedSettings, graph::Moves, tests::settings};
    use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
    use raphael_sim::{Action, Combo};
    use std::num::NonZeroUsize;

    fn group(offset: i32) -> Group {
        Group::new(Effects::new(), offset, 0)
    }

    fn row(limit: u32, single: Vec<Arc>) -> Row {
        Row {
            limit,
            group: group(0),
            arcs: Moves {
                single,
                either: Vec::new(),
            },
        }
    }

    fn arc(child: u32, gain: u16, delay: u16, start: u16) -> Arc {
        Arc {
            child: FillRow(child),
            gain,
            delay: delay.try_into().unwrap(),
            start,
            quality: 0,
        }
    }

    /// Rows for which `FillRow` and `RowId` are the same order.
    fn rows(filled: Vec<Row>) -> Rows {
        let by_id = (0..filled.len() as u32).map(FillRow).collect();
        Rows { filled, by_id }
    }

    fn reach(rows: &Rows) -> Reach {
        Reach::new(rows, &AtomicFlag::new()).unwrap().unwrap()
    }

    /// One budget and one row at a time.
    fn reference(rows: &[Row], walk: Walk) -> Vec<Vec<u16>> {
        let h = rows[0].limit as usize;
        let mut most = vec![vec![0u16; rows.len()]; h + 1];
        for t in 0..=h {
            for (i, row) in rows.iter().enumerate() {
                for arc in row.arcs.iter() {
                    let delay = arc.delay.get();
                    let need = match walk {
                        Walk::ToState => delay,
                        Walk::FromState => delay.max(arc.start),
                    };
                    if usize::from(need) <= t {
                        let after = most[t - usize::from(delay)][usize::from(arc.child)];
                        most[t][i] = most[t][i].max(after.saturating_add(arc.gain));
                    }
                }
            }
        }
        most
    }

    #[test]
    fn the_limit_is_exact_and_merging_rows_only_raises_it() {
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..200 {
            let n = rng.random_range(1..=12);
            let h = rng.random_range(0..=70);
            let mut random_arc = || {
                let (child, gain) = (rng.random_range(0..n), rng.random_range(0..=9));
                let (delay, start) = (rng.random_range(1..=20), rng.random_range(0..=30));
                arc(child, gain, delay, start)
            };
            let filled = (0..n)
                .map(|i| Row {
                    limit: h,
                    group: group(i as i32),
                    arcs: Moves {
                        single: vec![random_arc(), random_arc()],
                        either: vec![[random_arc(), random_arc()]],
                    },
                })
                .collect();
            let mut rows = rows(filled);
            let from_root = reference(&rows.filled, Walk::ToState);
            let from_root: Vec<_> = from_root.iter().map(|row| Most(row[0])).collect();
            let from_any = reference(&rows.filled, Walk::FromState);
            let of_macro = Most(from_any[h as usize][0]);
            let from_any: Vec<_> = (from_any.iter())
                .map(|row| Most(*row.iter().max().unwrap()))
                .collect();

            let exact = reach(&rows);
            assert_eq!(exact.from_root, from_root);
            assert_eq!(exact.from_any, from_any);
            assert_eq!(exact.of_macro, of_macro);

            for row in &mut rows.filled {
                row.group = group(rng.random_range(0..3));
            }
            let merged = reach(&rows);
            assert!(merged.from_root.iter().zip(from_root).all(|(&a, b)| a >= b));
            assert!(merged.from_any.iter().zip(from_any).all(|(&a, b)| a >= b));
            assert!(merged.of_macro >= of_macro);
        }
    }

    // The limit is compared before `strip` rounds it to `W` columns, which would hide small
    // mistakes.
    #[test]
    fn no_column_beyond_the_limit_can_finish() {
        let actions = FULL_SEARCH_ACTIONS.map(|combo| match combo {
            ActionCombo::Single(action) => action,
            _ => Action::CarefulSynthesis,
        });
        let stop = AtomicFlag::new();
        let mut rng = StdRng::seed_from_u64(2);
        let mut tables = 0;
        for _ in 0..40 {
            let mut chosen: Vec<_> = actions.choose_multiple(&mut rng, 10).copied().collect();
            chosen.push(Action::BasicSynthesis);
            let mut settings = settings(&chosen);
            let sim = &mut settings.simulator_settings;
            sim.max_cp = rng.random_range(10..=80);
            sim.max_durability = 5 * rng.random_range(2..=8);
            sim.max_progress = rng.random_range(100..=1500);
            sim.adversarial = rng.random();
            let settings = CheckedSettings::new(settings).unwrap();
            let graph = Graph::compile(settings, &stop, Specialists::Exact, policy::GRAPH_LIMIT)
                .unwrap()
                .unwrap();
            let grid = Grid {
                cp_step: rng.random_range(1..=2),
                progress_scale: policy::WIDTHS[0],
            };
            let mut plan = match graph.plan(grid, &stop) {
                Err(SolverException::NoSolution) => continue,
                plan => plan.unwrap().unwrap(),
            };
            tables += 1;
            let limit = reach(&plan.rows).from_any;

            let target = plan
                .schedule
                .budget
                .demand(i32::from(settings.max_progress()));
            let every_column = Strip::covering(0, target as usize);
            plan.schedule.strips.fill(every_column);
            plan.layout =
                Layout::plan(&plan.rows, &plan.schedule.strips, NonZeroUsize::MIN).unwrap();
            let plan = plan.fitting().ok().unwrap();
            let table = Table::build(plan, &stop).unwrap().ok().unwrap();
            for (layer, &limit) in table.blocks.origins.windows(2).zip(&limit) {
                for row in table.values[layer[0]..layer[1]].chunks(every_column.width()) {
                    let last = row.iter().rposition(|&code| code != Code::CANNOT_FINISH);
                    assert!(last.is_none_or(|column| column <= limit.within(every_column.width())));
                }
            }
        }
        assert!(tables > 0);
    }

    #[test]
    fn a_strip_covers_the_columns_between_the_two_limits() {
        let reach = Reach {
            from_root: [0, 8, 24, 40].map(Most).to_vec(),
            from_any: [0, 40, 48, 72].map(Most).to_vec(),
            of_macro: Most(72),
        };
        let strips = [0, 1, 2, 3].map(|t| {
            let strip = reach.strip(t, 50);
            strip.lo()..strip.lo() + strip.width()
        });
        // The demands are 10, 26 to 40, 42 to 48 and 50.
        assert_eq!(strips, [8..16, 24..48, 40..56, 48..56]);
    }

    #[test]
    fn a_group_ignores_only_effects_on_quality() {
        let effects = Effects::new();
        let same = |other| Group::new(effects, 0, 0) == Group::new(other, 0, 0);
        assert!(same(effects.with_inner_quiet(5)));
        assert!(same(effects.with_innovation(3)));
        assert!(same(effects.with_great_strides(2)));
        assert!(!same(effects.with_veneration(3)));
        assert!(!same(effects.with_waste_not(3)));
        assert!(!same(effects.with_heart_and_soul_active(true)));
        assert!(!same(effects.with_combo(Combo::SynthesisBegin)));
    }

    #[test]
    fn an_action_before_a_state_can_need_more_budget_than_the_walk_used() {
        let reach = reach(&rows(vec![row(10, vec![arc(0, 50, 2, 10)])]));
        assert_eq!(reach.from_root[..5], [0, 0, 50, 50, 100].map(Most));
        assert_eq!(reach.from_any[9..], [0, 50].map(Most));
        assert_eq!(reach.of_macro, Most(50));
        // One action uses 2 of the 10 units and lowers the demand from 70 to 20.
        assert!(reach.strip(8, 70).contains(20));
    }

    #[test]
    fn a_craft_without_enough_budget_has_no_solution() {
        // Five actions fit in the budget.
        let rows = rows(vec![row(10, vec![arc(0, 50, 2, 2)])]);
        let stop = AtomicFlag::new();
        assert!(matches!(strips(&rows, 250, &stop), Ok(Ok(_))));
        let result = strips(&rows, 251, &stop);
        assert!(matches!(result, Err(SolverException::NoSolution)));
    }

    #[test]
    fn a_saturated_limit_keeps_every_column() {
        let strip = reach(&rows(vec![row(4, vec![arc(0, 40_000, 1, 1)])])).strip(2, 70_000);
        assert!(strip.contains(0) && strip.contains(70_000));
    }

    #[test]
    fn cancellation_abandons_strip_construction() {
        let stop = AtomicFlag::new();
        stop.set();
        let result = strips(&rows(vec![row(419, Vec::new())]), 112, &stop);
        assert!(matches!(result, Err(SolverException::Interrupted)));
    }
}
