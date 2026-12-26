//! Try full quality at successive fixed lengths, then resolve any remaining
//! query with Contour's all-length search.
mod algebra;
mod bound_table;
mod contour;
mod graph;
mod horizon;
mod label_list;
mod layer;
mod number;
mod query;
mod repair;
mod shared_action;
mod skyline;
mod state_block;
mod trace;

use crate::{AtomicFlag, SolverException, SolverSettings, utils::ScopedTimer};
use contour::ContourSolver;
use horizon::HorizonSolver;
use query::{Candidate, CheckedSettings, CraftSettings, ProgressReporter, Query, Score};
use raphael_sim::{Action, SimulationState};

#[derive(Debug, Default, Clone, Copy)]
pub struct Statistics {
    pub generated_labels: usize,
    pub expanded_labels: usize,
    pub bound_states: usize,
    pub bound_values: usize,
}

// Quality if the last touch that Poor could hit was Normal. In adversarial mode
// `state.quality` assumes the worst case. In normal mode both are equal.
fn best_quality(state: SimulationState) -> u32 {
    u32::from(state.quality) + u32::from(state.unreliable_quality)
}

type SolutionCallback<'a> = dyn Fn(&[Action]) + 'a;
type ProgressCallback<'a> = dyn Fn(usize) + 'a;

pub struct TropicalSolver<'a> {
    settings: SolverSettings,
    solution_callback: Box<SolutionCallback<'a>>,
    progress_callback: Box<ProgressCallback<'a>>,
    interrupt_signal: AtomicFlag,
    last_solve_runtime_stats: Statistics,
}

impl<'a> TropicalSolver<'a> {
    pub fn new(
        settings: SolverSettings,
        solution_callback: Box<SolutionCallback<'a>>,
        progress_callback: Box<ProgressCallback<'a>>,
        interrupt_signal: AtomicFlag,
    ) -> Self {
        Self {
            settings,
            solution_callback,
            progress_callback,
            interrupt_signal,
            last_solve_runtime_stats: Statistics::default(),
        }
    }

    /// Search for a full-quality macro at successive fixed lengths. A completed
    /// length can settle the optimum, and the progress and quality bounds can
    /// exclude every finish. Resolve all other requests over all lengths.
    ///
    /// Requires job level 1..=100, positive base progress, base quality 1..=14316,
    /// positive progress and positive durability.
    ///
    /// The solution callback receives only the final macro after replay.
    ///
    /// # Errors
    ///
    /// - [SolverException::UnsupportedSettings] for unsupported settings.
    /// - [SolverException::NoSolution] if no macro meets the settings.
    /// - [SolverException::Interrupted] for cancellation.
    /// - [SolverException::SearchQueueCapacityExceeded] if the search expands more labels
    ///   than a `u32` can index, or goes past 21,842 steps.
    /// - [SolverException::OutOfMemory] if there is no memory left for the search.
    /// - [SolverException::InternalError] if the simulator rejects the macro that was found.
    pub fn solve(&mut self) -> Result<Vec<Action>, SolverException> {
        self.last_solve_runtime_stats = Statistics::default();
        let _total_time = ScopedTimer::new("Tropical / Total Time");
        let mut query = Query::new(
            self.settings,
            &self.interrupt_signal,
            ProgressReporter::new(&*self.progress_callback),
        )?;
        let stats = &mut self.last_solve_runtime_stats;
        let winner = match HorizonSolver::solve(&query, stats)? {
            horizon::HorizonResult::Solved(candidate) => candidate,
            horizon::HorizonResult::Handoff => {
                query.drop_bound_if_out_of_memory();
                ContourSolver::solve(&query, stats)?
            }
        };
        let actions = query.replay(winner)?;
        (self.solution_callback)(&actions);
        Ok(actions)
    }

    pub fn runtime_stats(&self) -> Statistics {
        self.last_solve_runtime_stats
    }
}

#[cfg(test)]
mod tests;
