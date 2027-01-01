//! An upper bound for every finishing suffix, over all lengths. `template_graph::contour` pools CP and
//! durability in one budget and rounds progress to a grid.
//! If no table fits, the quality cap is the upper bound of every state.
use crate::tropical::template_graph::{
    self, ContourTable, PlannedContour, QualityRule, Selection,
    contour::{CP_STEP, most_columns},
};
use crate::tropical::{CraftSettings, Statistics, TABLE_BYTES, TableCost, Updates};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use dp_tables::{BuildError, Refusal, memory::MemoryBudget};
use raphael_sim::Settings;

pub(in crate::tropical) use template_graph::ColumnWidth;

/// The first table that fits, before it is filled.
pub(in crate::tropical) struct PlannedBound {
    settings: CraftSettings,
    quality: QualityRule,
    memory: MemoryBudget,
    first: Selection<PlannedContour>,
}

impl PlannedBound {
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

    pub(super) fn settings(&self) -> CraftSettings {
        self.settings
    }

    pub(in crate::tropical) fn cost(&self) -> TableCost {
        match &self.first.accepted {
            Some(planned) => TableCost::Fill(Updates(planned.table.estimate().updates)),
            None => TableCost::NoTable,
        }
    }

    /// Estimate the cell updates that fill the first table that `select` tries, without a plan.
    /// `moves` is the number of moves in Horizon's graph, which has a similar size but merges the
    /// nodes that differ only in their unused charges. So this multiplies by the charges. The few
    /// nodes from before a charge is used do not count.
    pub(in crate::tropical) fn small_work(sim: &Settings, moves: usize) -> Updates {
        let layers = i32::from(sim.max_cp) / CP_STEP;
        let charges = sim.stellar_steady_hand_charges.max(1);
        Updates(moves as u64 * u64::from(charges) * most_columns(sim) * layers as u64)
    }

    /// The memory that `build` needs in addition to what the plan already has.
    pub(in crate::tropical) fn fill_bytes(&self) -> usize {
        let accepted = self.first.accepted.as_ref();
        accepted.map_or(0, |planned| planned.table.estimate().reserve_bytes)
    }

    /// Return `None` if no table fits.
    pub(in crate::tropical) fn column_width(&self) -> Option<ColumnWidth> {
        let accepted = self.first.accepted.as_ref();
        accepted.map(|planned| planned.width)
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.first.refusals.contains(&Refusal::OutOfMemory)
    }

    /// The table, and why better ones were not built.
    pub(super) fn build(
        self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(BuiltBound, Vec<Refusal>), SolverException> {
        let mut fill = |planned: PlannedContour| {
            let cells = planned.table.estimate().cells;
            let table = planned.table.fill(stop)?;
            stats.bound_values = stats.bound_values.saturating_add(cells);
            Ok(table)
        };
        let Selection { accepted, refusals } = self.first;
        let Some(planned) = accepted else {
            return Ok((BuiltBound::SearchWithoutTable, refusals));
        };
        let selection = match fill(planned) {
            Ok(table) => Selection {
                accepted: Some(table),
                refusals,
            },
            // There was not enough memory for this table. Fill the first one for which there is. This
            // makes the graph again.
            Err(BuildError::Refused(_)) => {
                select(self.settings, self.quality, &self.memory, stop, fill)?
            }
            Err(error) => return Err(exception(error)),
        };
        let bound = selection
            .accepted
            .map_or(BuiltBound::SearchWithoutTable, BuiltBound::Table);
        Ok((bound, selection.refusals))
    }
}

/// See `template_graph::select`.
fn select<T>(
    settings: CraftSettings,
    quality: QualityRule,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
    accept: impl FnMut(PlannedContour) -> Result<T, BuildError>,
) -> Result<Selection<T>, SolverException> {
    template_graph::select(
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

/// The bound that `PlannedBound::build` returns.
// A solve has at most one value of this type at a time, so its size does not matter.
// Use `allow`, not `expect`, because clippy does not report this lint on 32-bit targets.
#[allow(clippy::large_enum_variant)]
pub(super) enum BuiltBound {
    Table(ContourTable),
    /// No table fits. The craft may still have a solution, so the search continues with the quality
    /// cap as the upper bound of every state.
    SearchWithoutTable,
}

#[cfg(test)]
pub(super) mod tests;
