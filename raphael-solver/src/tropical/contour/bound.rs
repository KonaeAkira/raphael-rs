//! An upper bound for every finishing suffix, over all lengths. `view::contour` pools CP and
//! durability in one budget and rounds progress to a grid.
//! If no table fits, the quality cap is the upper bound of every state.
use crate::tropical::view::{self, ContourTable, PlannedContour, QualityRule, Selection};
use crate::tropical::{CraftSettings, Statistics, TABLE_BYTES};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use dp_tables::{BuildError, Refusal};

/// The first table that fits, before it is filled.
pub(in crate::tropical) struct PlannedBound {
    settings: CraftSettings,
    quality: QualityRule,
    first: Selection<PlannedContour>,
}

impl PlannedBound {
    pub(in crate::tropical) fn new(
        settings: CraftSettings,
        quality: QualityRule,
        stop: &AtomicFlag,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound / Plan");
        let first = select(settings, quality, stop, Ok)?;
        Ok(Self {
            settings,
            quality,
            first,
        })
    }

    pub(super) fn settings(&self) -> CraftSettings {
        self.settings
    }

    /// The table, and why better ones were not built.
    pub(super) fn build(
        self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(BuiltBound, Vec<Refusal>), SolverException> {
        let mut fill = |planned: PlannedContour| {
            let cells = planned.estimate().cells;
            let table = planned.fill(stop)?;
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
            Err(BuildError::Refused(_)) => select(self.settings, self.quality, stop, fill)?,
            Err(error) => return Err(exception(error)),
        };
        let bound = selection
            .accepted
            .map_or(BuiltBound::SearchWithoutTable, BuiltBound::Table);
        Ok((bound, selection.refusals))
    }
}

/// See `view::select`.
fn select<T>(
    settings: CraftSettings,
    quality: QualityRule,
    stop: &AtomicFlag,
    accept: impl FnMut(PlannedContour) -> Result<T, BuildError>,
) -> Result<Selection<T>, SolverException> {
    view::select(
        &settings.simulator_settings,
        TABLE_BYTES.0,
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
