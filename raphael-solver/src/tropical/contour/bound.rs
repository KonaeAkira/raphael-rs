//! An upper bound for every finishing suffix, over all lengths.
//! A discrete budget pools CP and durability. Progress is rounded to a grid.
//! If no grid fits, the proof can use the requested cap as a constant upper bound.
mod model;
mod plan;
mod reach;
mod refusal;
mod row;
mod schedule;
mod strip;
mod table;

#[cfg(test)]
use super::policy;
#[cfg(test)]
use crate::tropical::Query;
use crate::tropical::bound_table::{Finished, FrozenBound};
use crate::tropical::graph::{Node, NodeId, WorstCase};
use crate::tropical::number::Number;
use crate::tropical::state_block::{StateBlock, StatesAfter};
use crate::tropical::{CheckedSettings, Statistics};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use model::Account;
pub(in crate::tropical) use model::ColumnWidth;
use plan::{FittingPlan, Selection, select};
use raphael_sim::*;
pub(super) use refusal::Refusals;
use schedule::{ActiveRow, Nodes, Vertex};
use table::{Lookup, Table};
use wide::i32x8;

/// The first table that fits, before it is filled.
pub(in crate::tropical) struct PlannedBound {
    settings: CheckedSettings,
    first: Selection<FittingPlan>,
    work: Option<u64>,
}

impl PlannedBound {
    pub(in crate::tropical) fn new(
        settings: CheckedSettings,
        stop: &AtomicFlag,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound / Plan");
        let first = select(settings, stop, Ok)?;
        Ok(Self::from_selection(settings, first))
    }

    fn from_selection(settings: CheckedSettings, first: Selection<FittingPlan>) -> Self {
        let accepted = first.accepted.as_ref();
        let work = accepted.map(|(_, plan)| plan.work());
        Self {
            settings,
            first,
            work,
        }
    }

    pub(super) fn settings(&self) -> CheckedSettings {
        self.settings
    }

    /// See `FittingPlan::work`. Return `None` if no table fits.
    pub(in crate::tropical) fn work(&self) -> Option<u64> {
        self.work
    }

    /// Return `None` if no table fits.
    pub(in crate::tropical) fn column_width(&self) -> Option<ColumnWidth> {
        let (_, plan) = self.first.accepted.as_ref()?;
        Some(plan.column_width())
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.first.refusals.out_of_memory()
    }

    /// A plan for the first table with wide columns.
    #[cfg(test)]
    pub(in crate::tropical) fn with_wide_columns(self, stop: &AtomicFlag) -> Self {
        let first = select(self.settings, stop, |plan| match plan.column_width() {
            ColumnWidth::Narrow => Err((
                refusal::Refusal::TableTooLarge.into(),
                Box::new(plan.into_plan()),
            )),
            ColumnWidth::Wide => Ok(plan),
        })
        .unwrap();
        assert!(first.accepted.is_some());
        Self::from_selection(self.settings, first)
    }

    #[cfg(test)]
    pub(in crate::tropical) fn without_memory(mut self) -> Self {
        self.first.refusals.0.push(refusal::Refusal::OutOfMemory);
        self
    }

    pub(super) fn build(
        self,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<(BuiltBound, Refusals), SolverException> {
        let Selection { accepted, refusals } = self.first;
        let Some((nodes, plan)) = accepted else {
            return Ok((BuiltBound::SearchWithoutTable, refusals));
        };
        let error = match Table::build(plan, stop) {
            Ok(table) => {
                let bound = Bound::new(nodes, table, stats);
                return Ok((BuiltBound::Table(bound), refusals));
            }
            Err((error, _)) => error,
        };
        error.refusal()?;
        // There was not enough memory for this table. Fill the first one for which there is. This
        // compiles the graphs again.
        drop(nodes);
        let Selection { accepted, refusals } =
            select(self.settings, stop, |plan| Table::build(plan, stop))?;
        let bound = match accepted {
            Some((nodes, table)) => BuiltBound::Table(Bound::new(nodes, table, stats)),
            None => BuiltBound::SearchWithoutTable,
        };
        Ok((bound, refusals))
    }
}

/// The bound that `PlannedBound::build` returns. This is not an `Option`, because `Bound::upper`
/// already returns `None` for a state that cannot finish.
// A solve has at most one value of this type at a time, so its size does not matter.
// Use `allow`, not `expect`, because clippy does not report this lint on 32-bit targets.
#[allow(clippy::large_enum_variant)]
pub(super) enum BuiltBound {
    Table(Bound),
    /// No table fits. The craft may still have a solution, so the search continues with the quality
    /// cap as the upper bound of every state.
    SearchWithoutTable,
}

#[cfg(test)]
impl BuiltBound {
    fn table(self) -> Option<Bound> {
        match self {
            Self::Table(bound) => Some(bound),
            Self::SearchWithoutTable => None,
        }
    }
}

pub(super) struct Bound {
    nodes: Nodes,
    table: Table,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Place {
    row: ActiveRow,
    phase: i32,
    offset: i32,
}

/// What the table needs besides the states after an action.
pub(in crate::tropical) struct Frozen<'a> {
    bound: &'a Bound,
    place: Place,
    account: Account,
    /// The progress that a state without progress needs besides the bonus of Muscle Memory.
    progress_needed: i32,
}

impl Bound {
    fn new(nodes: Nodes, table: Table, stats: &mut Statistics) -> Self {
        debug_assert_eq!(nodes.by_id().len(), table.schedule().vertices.len());
        debug_assert_eq!(nodes.relaxation, table.schedule().budget.specialists);
        table.count(stats);
        #[cfg(test)]
        table.check(&nodes);
        Self { nodes, table }
    }

    /// Return `None` if the table has no row for `effects`.
    pub(super) fn freeze(&self, effects: Effects) -> Option<Frozen<'_>> {
        let nodes = &self.nodes;
        let place = self.locate(Node {
            effects,
            after_poor: false,
        })?;
        Some(Frozen {
            bound: self,
            place,
            account: self.table.schedule().budget.account(effects, place.phase),
            progress_needed: i32::from(nodes.settings.max_progress())
                - i32::from(nodes.muscle_memory(effects)),
        })
    }

    #[cfg(test)]
    pub(super) fn build(query: &Query<'_>, stats: &mut Statistics) -> Option<Self> {
        let planned = PlannedBound::new(query.settings(), query.stop()).ok()?;
        planned.build(query.stop(), stats).ok()?.0.table()
    }

    #[cfg(test)]
    pub(super) fn coarse(
        query: &Query<'_>,
        progress_scale: i32,
        stats: &mut Statistics,
    ) -> Option<Self> {
        let graph = schedule::Graph::compile(
            query.settings(),
            query.stop(),
            model::Specialists::Exact,
            policy::GRAPH_LIMIT,
        )
        .ok()?;
        let table = Table::try_grid(
            &graph,
            model::Grid {
                cp_step: 2,
                progress_scale,
            },
            1,
            query.stop(),
        )?;
        Some(Self::new(graph.nodes, table, stats))
    }

    /// Return `None` if the state cannot finish.
    pub(super) fn upper(&self, s: SimulationState) -> Option<u32> {
        let (normal, poor) = WorstCase::split(s);
        let bound = self.upper_in(s, normal)?;
        match poor {
            Some(poor) => Some(bound.min(self.upper_in(s, poor)?)),
            None => Some(bound),
        }
    }

    // `case` must be one of the cases of `s`.
    fn upper_in(&self, s: SimulationState, case: WorstCase) -> Option<u32> {
        match self.locate(case.node(s.effects)) {
            Some(place) => self.upper_at(place, s, case.earned()),
            None => Some(u32::from(self.table.schedule().scale.target)),
        }
    }

    fn locate(&self, node: Node) -> Option<Place> {
        let NodeId(i) = self.nodes.find(node)?;
        let Vertex { row, phase, offset } = self.table.schedule().vertices[i];
        Some(Place {
            row: row?,
            phase,
            offset,
        })
    }

    #[inline]
    fn upper_at(&self, place: Place, s: SimulationState, earned: u32) -> Option<u32> {
        let nodes = &self.nodes;
        let budget = self.table.schedule().budget;
        let t = (budget.state(s, place.phase) + place.offset) as usize;
        let need = i32::from(nodes.settings.max_progress())
            - i32::from(s.progress)
            - i32::from(nodes.muscle_memory(s.effects));
        let cell = Lookup {
            row: place.row,
            demand: budget.demand(need) as usize,
            earned,
        };
        self.table.read(t, cell)
    }
}

impl FrozenBound for Frozen<'_> {
    const FINISHED: Finished = Finished::Keep;

    /// The unit is one point of quality. This is -1 if a state cannot finish.
    #[inline(always)]
    fn upper(&self, states: StatesAfter) -> i32x8 {
        let budget = self.bound.table.schedule().budget;
        let t = budget.layer(states.cp.at_least(0), states.durability, self.account)
            + self.place.offset;
        let demand = budget.demand(i32x8::splat(self.progress_needed) - states.progress);
        let (t, demand) = (t.to_array(), demand.to_array());
        let mut upper = [-1; StateBlock::LEN];
        for (i, earned) in states.quality.to_array().into_iter().enumerate() {
            let cell = Lookup {
                row: self.place.row,
                demand: demand[i] as usize,
                earned: earned as u32,
            };
            if let Some(value) = self.bound.table.read(t[i] as usize, cell) {
                upper[i] = value as i32;
            }
        }
        i32x8::new(upper)
    }
}

#[cfg(test)]
mod tests;
