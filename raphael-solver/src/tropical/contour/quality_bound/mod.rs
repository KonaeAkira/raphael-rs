//! An upper bound for every finishing suffix, over all lengths. The tables pool CP and durability in
//! one budget and round progress to a grid.
//! If no table fits, the quality cap is the upper bound of every state.
mod select;
mod solver;
mod state;
mod table;

pub(in crate::tropical) use select::ColumnWidth;
pub(super) use solver::Ceiling;
pub(in crate::tropical) use solver::{PlannedBound, PooledQualityBound};
pub(in crate::tropical) use table::QualityRule;
pub(super) use table::{BoxedView, Frozen};

#[cfg(test)]
pub(super) use select::ContourTable;
#[cfg(test)]
pub(super) use solver::tests::for_each_table;
#[cfg(test)]
pub(in crate::tropical) use state::{UNCOUNTED, craft};
