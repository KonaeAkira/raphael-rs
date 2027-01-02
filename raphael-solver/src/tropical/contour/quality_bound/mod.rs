//! An upper bound for every finishing suffix, over all lengths. The tables pool CP and durability in
//! one budget and round progress to a grid.
//! If no table fits, max quality is the upper bound of every state.
mod select;
mod solver;
mod state;
mod table;
mod template_graph;

pub(in crate::tropical) use select::ColumnWidth;
pub(super) use solver::RootBound;
pub(in crate::tropical) use solver::{QualityBound, QualityBoundPlan};
pub(super) use table::Frozen;
pub(in crate::tropical) use table::QualityRule;

#[cfg(test)]
pub(super) use solver::tests::for_each_table;
#[cfg(test)]
pub(super) use table::Table;
pub(in crate::tropical) use template_graph::PooledEdge;
#[cfg(test)]
pub(in crate::tropical) use template_graph::{NODE_LIMIT, moves};
