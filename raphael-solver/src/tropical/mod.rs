//! Try max quality at successive fixed lengths, then resolve any remaining
//! craft with Contour's all-length search.
mod bound_table;
mod contour;
mod horizon;
mod layer;
mod polyfill;
mod shared_action;
mod solve_context;
mod state_block;
mod template_graph;
mod trace;

use crate::{AtomicFlag, SolverException, SolverSettings, utils::ScopedTimer};
use horizon::HorizonResult;
use polyfill::{ProgressCallback, SolutionCallback};
use raphael_sim::{Action, SimulationState};
use solve_context::{
    CheckedSettings, CraftSettings, ProgressReporter, Score, Solution, SolveContext,
};

/// A web page cannot have more than 4 GiB. The search gets nine tenths of it. The rest is for what
/// the search does not count, such as temporary copies. The budget is the same on all platforms.
/// More threads need more of it while they prune, see `layer::groups_at_once`.
const MEMORY: usize = ((1u64 << 32) / 10 * 9) as usize;
const _: () = assert!(MEMORY as u64 == (1 << 32) / 10 * 9);
/// The most memory for the tables of one search. The rest of the budget is for the states that the
/// search keeps, because their number is not known in advance.
const TABLE_BYTES: usize = MEMORY / 3;

#[derive(Debug, Default, Clone, Copy)]
pub struct Statistics {
    pub generated_labels: usize,
    pub expanded_labels: usize,
    pub bound_values: usize,
}

impl From<std::collections::TryReserveError> for SolverException {
    fn from(_: std::collections::TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

impl From<dp_tables::memory::OutOfMemory> for SolverException {
    fn from(_: dp_tables::memory::OutOfMemory) -> Self {
        Self::OutOfMemory
    }
}

// Quality if the last touch that Poor could hit was Normal. In adversarial mode
// `state.quality` assumes the worst case. In normal mode both are equal.
fn best_quality(state: SimulationState) -> u32 {
    u32::from(state.quality) + u32::from(state.unreliable_quality)
}

/// A number of cell updates of a table (see `Estimate::updates` in `dp_tables`). The searches
/// compare work in this unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct CellUpdates(u64);

impl CellUpdates {
    fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }
}

/// The cost of filling the table of Contour's bound.
enum TableCost {
    /// No table fits, so the bound has no table and costs nothing.
    NoTable,
    Fill(CellUpdates),
}

fn sort_key(fields: [u16; 4]) -> u64 {
    fields.iter().fold(0, |key, &x| key << 16 | u64::from(x))
}

fn reversed(field: u16) -> u16 {
    !field
}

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
    /// - [SolverException::OutOfMemory] if there is no memory left for the search, or if it needs
    ///   more than its budget, which is the same on all platforms.
    /// - [SolverException::InternalError] if the simulator rejects the macro that was found.
    pub fn solve(&mut self) -> Result<Vec<Action>, SolverException> {
        self.last_solve_runtime_stats = Statistics::default();
        let _total_time = ScopedTimer::new("Tropical / Total Time");
        let mut context = SolveContext::with_bounds(
            self.settings,
            &self.interrupt_signal,
            ProgressReporter::new(&*self.progress_callback),
            horizon::reward_in_exact_steps,
            contour::quality_with_cp_and_durability,
        )?;
        let stats = &mut self.last_solve_runtime_stats;
        let winner = match horizon::shortest_at_max_quality(&context, stats)? {
            HorizonResult::Solved(candidate) => candidate,
            HorizonResult::Handoff => contour::best_at_any_length(&mut context, stats)?,
        };
        let actions = context.replay(winner)?;
        (self.solution_callback)(&actions);
        Ok(actions)
    }

    pub fn runtime_stats(&self) -> Statistics {
        self.last_solve_runtime_stats
    }
}

#[cfg(test)]
mod tests;
