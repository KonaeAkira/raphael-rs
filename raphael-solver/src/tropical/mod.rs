//! Try full quality at successive fixed lengths, then resolve any remaining
//! query with Contour's all-length search.
mod algebra;
mod contour;
mod horizon;
mod query;

use crate::{AtomicFlag, SolverException, SolverSettings};
use contour::ContourSolver;
use horizon::HorizonSolver;
use query::{Candidate, Query, Score};
use raphael_sim::Action;

#[derive(Default)]
pub(crate) struct Statistics {
    pub generated_labels: usize,
    pub expanded_labels: usize,
    pub bound_states: usize,
    pub bound_values: usize,
}

/// One admitted query. Both searches charge the same counters, including on error.
pub(crate) struct TropicalSolver<'a> {
    query: Query<'a>,
    stats: &'a mut Statistics,
}

impl<'a> TropicalSolver<'a> {
    pub(crate) fn new(
        settings: SolverSettings,
        stop: &'a AtomicFlag,
        progress: &'a dyn Fn(usize),
        stats: &'a mut Statistics,
    ) -> Result<Self, SolverException> {
        Ok(Self {
            query: Query::new(settings, stop, progress)?,
            stats,
        })
    }

    pub(crate) fn solve(self) -> Result<Vec<Action>, SolverException> {
        let winner = match HorizonSolver::solve(&self.query, self.stats)? {
            horizon::Outcome::Solved(candidate) => candidate,
            horizon::Outcome::Handoff => ContourSolver::solve(&self.query, self.stats)?,
        };
        self.query.replay(winner)
    }
}

#[cfg(test)]
mod tests;
