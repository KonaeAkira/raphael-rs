//! An upper bound on what a craft can still reach in a number of steps. CP, spent durability, the
//! opportunity cost of a repair and each use of Heart and Soul have prices instead of limits. Any
//! legal suffix maps to a walk that covers both deficits, so its value at any prices is an upper
//! bound.
mod buff_classes;
mod prices;
mod remaining_steps;
mod solver;
mod state;
mod template_graph;

pub(super) use buff_classes::Excluded;
pub(super) use remaining_steps::{Child, ChildBound, Frozen, LayerBound, RemainingLayers};
pub(super) use solver::{BoundError, StepBound, Verdict, optional};
pub(in crate::tropical) use state::Requirement;
#[cfg(test)]
pub(in crate::tropical) use state::Terms;
pub(super) use template_graph::Edge;
