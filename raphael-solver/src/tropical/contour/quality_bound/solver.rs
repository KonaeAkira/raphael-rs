//! The plan of the bound, the filled bound and its value at the start of the craft.
use super::{
    select::{self, ColumnWidth, Selection, most_columns},
    state::CP_STEP,
    table::{Frozen, QualityRule, Table, TablePlan},
};
use crate::tropical::{
    CellUpdates, CraftSettings, Statistics, TABLE_BYTES, TableCost, bound_table::BoundTable,
};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use dp_tables::{BuildError, Refusal, memory::MemoryBudget};
use raphael_sim::{Effects, Settings, SimulationState};
use std::num::NonZeroU8;

pub(in crate::tropical) struct QualityBoundPlan {
    settings: CraftSettings,
    quality: QualityRule,
    memory: MemoryBudget,
    first: Selection<TablePlan>,
}

impl QualityBoundPlan {
    pub(in crate::tropical) fn new(
        settings: CraftSettings,
        quality: QualityRule,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound / Plan");
        let first = select(settings, quality, memory, stop, Ok)?;
        Ok(Self {
            settings,
            quality,
            memory: memory.clone(),
            first,
        })
    }

    fn settings(&self) -> CraftSettings {
        self.settings
    }

    pub(in crate::tropical) fn cost(&self) -> TableCost {
        match &self.first.accepted {
            Some(planned) => TableCost::Fill(CellUpdates(planned.estimate().updates)),
            None => TableCost::NoTable,
        }
    }

    /// Horizon's graph has a similar size but merges nodes that differ only in their charges, so
    /// this multiplies by them.
    pub(in crate::tropical) fn small_work(sim: &Settings, moves: usize) -> CellUpdates {
        let layers = i32::from(sim.max_cp) / CP_STEP;
        let charges = sim.stellar_steady_hand_charges.max(1);
        CellUpdates(moves as u64 * u64::from(charges) * most_columns(sim) * layers as u64)
    }

    pub(in crate::tropical) fn fill_bytes(&self) -> usize {
        let accepted = self.first.accepted.as_ref();
        accepted.map_or(0, |planned| planned.estimate().reserve_bytes)
    }

    pub(in crate::tropical) fn column_width(&self) -> Option<ColumnWidth> {
        let accepted = self.first.accepted.as_ref();
        accepted.map(|planned| planned.width)
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.first.refusals.contains(&Refusal::OutOfMemory)
    }

    fn build(
        self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Selection<Table>, SolverException> {
        let mut fill = |planned: TablePlan| {
            let cells = planned.estimate().cells;
            let table = planned.fill(stop)?;
            stats.bound_values = stats.bound_values.saturating_add(cells);
            Ok(table)
        };
        let Selection { accepted, refusals } = self.first;
        let Some(planned) = accepted else {
            return Ok(Selection {
                accepted: None,
                refusals,
            });
        };
        match fill(planned) {
            Ok(table) => Ok(Selection {
                accepted: Some(table),
                refusals,
            }),
            // There was not enough memory for this table. Fill the first one that fits.
            Err(BuildError::Refused(_)) => {
                select(self.settings, self.quality, &self.memory, stop, fill)
            }
            Err(error) => Err(exception(error)),
        }
    }
}

fn select<T>(
    settings: CraftSettings,
    quality: QualityRule,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
    accept: impl FnMut(TablePlan) -> Result<T, BuildError>,
) -> Result<Selection<T>, SolverException> {
    select::select(
        &settings.simulator_settings,
        TABLE_BYTES,
        memory,
        stop,
        quality,
        accept,
    )
    .map_err(exception)
}

fn exception(error: BuildError) -> SolverException {
    match error {
        BuildError::Interrupted => SolverException::Interrupted,
        BuildError::NoWalk(_) => SolverException::NoSolution,
        BuildError::Refused(refusal) => {
            unreachable!("a refusal only leads to another table: {refusal:?}")
        }
    }
}

pub(in crate::tropical) struct QualityBound {
    root_bound: RootBound,
    /// Without a table, max quality is the upper bound of every state.
    table: Option<Table>,
    refusals: Vec<Refusal>,
}

#[derive(Clone, Copy)]
pub(in crate::tropical::contour) struct RootBound {
    target: u16,
    upper: u16,
}

impl RootBound {
    /// Return `None` if the craft cannot finish.
    pub(in crate::tropical::contour) fn from_root(target: u16, bound: Option<u32>) -> Option<Self> {
        let upper = bound?.min(u32::from(target)) as u16;
        Some(Self { target, upper })
    }

    pub(in crate::tropical::contour) fn without_table(target: u16) -> Self {
        Self {
            target,
            upper: target,
        }
    }

    pub(in crate::tropical::contour) fn upper(self) -> u16 {
        self.upper
    }

    // Only an upper bound below max quality guarantees that additional quality
    // will survive saturation. User permission to finish below max quality cannot.
    pub(in crate::tropical::contour) fn below_max_quality(self) -> bool {
        self.upper < self.target
    }
}

/// This only writes to the log. Formal verification treats it as a function without a body, so
/// keep the logging out of `QualityBound::build`.
fn warn_unavailable(refusals: &[Refusal]) {
    log::warn!("Searching without a pooled bound: {refusals:?}");
}

impl QualityBound {
    pub(in crate::tropical) fn build(
        planned: QualityBoundPlan,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound");
        let sim = planned.settings().simulator_settings;
        let Selection {
            accepted: table,
            refusals,
        } = planned.build(stop, stats)?;
        let target = sim.max_quality;
        let root_bound = match &table {
            Some(table) => {
                let root = u32::try_from(table.upper(SimulationState::new(&sim))).ok();
                RootBound::from_root(target, root).ok_or(SolverException::NoSolution)?
            }
            None => {
                warn_unavailable(&refusals);
                RootBound::without_table(target)
            }
        };
        Ok(Self {
            root_bound,
            table,
            refusals,
        })
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.refusals.contains(&Refusal::OutOfMemory)
    }

    #[cfg(test)]
    pub(in crate::tropical) fn unavailable(target: u16) -> Self {
        Self {
            root_bound: RootBound::without_table(target),
            table: None,
            refusals: vec![Refusal::TooLarge],
        }
    }

    #[cfg(test)]
    pub(in crate::tropical::contour) fn table(&self) -> &Table {
        match &self.table {
            Some(table) => table,
            None => panic!("test requires a pooled table"),
        }
    }

    pub(in crate::tropical) fn has_table(&self) -> bool {
        self.table.is_some()
    }

    pub(in crate::tropical::contour) fn root_bound(&self) -> RootBound {
        self.root_bound
    }

    #[inline]
    pub(in crate::tropical::contour) fn upper(&self, state: SimulationState) -> Option<u32> {
        match &self.table {
            Some(table) => u32::try_from(table.upper(state)).ok(),
            None => Some(u32::from(self.root_bound.target)),
        }
    }

    pub(in crate::tropical) fn root_may_reach_max_quality(&self) -> bool {
        !self.root_bound().below_max_quality()
    }

    #[inline]
    pub(in crate::tropical) fn may_reach_max_quality(&self, state: SimulationState) -> bool {
        self.upper(state) >= Some(u32::from(self.root_bound.target))
    }
}

impl<'a> BoundTable for &'a QualityBound {
    type Frozen = Frozen<'a>;

    fn freeze(self, effects: Effects, _: NonZeroU8) -> Option<Frozen<'a>> {
        match &self.table {
            Some(table) => table.freeze(effects),
            None => None,
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
