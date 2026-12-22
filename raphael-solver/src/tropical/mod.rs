//! Try full quality at successive fixed lengths, then resolve any remaining
//! query with Contour's all-length search.
mod contour;
mod horizon;
mod query;

use crate::SolverException;
pub(crate) use query::{Candidate, Query, Score};
use raphael_sim::Action;

#[derive(Default)]
pub(crate) struct Statistics {
    pub generated_labels: usize,
    pub expanded_labels: usize,
    pub bound_states: usize,
    pub bound_values: usize,
}

impl Query<'_> {
    pub(crate) fn solve(&self, stats: &mut Statistics) -> Result<Vec<Action>, SolverException> {
        match self.fixed_length(stats)? {
            Some(actions) => Ok(actions),
            None => self.all_lengths(stats),
        }
    }
}
