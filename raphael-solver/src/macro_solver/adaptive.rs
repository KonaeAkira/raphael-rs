use super::MacroSolver;
use crate::{
    SolverException,
    adaptive::{Query, Statistics},
    stats::MacroSolverStats,
    utils::ScopedTimer,
};
use raphael_sim::Action;

impl MacroSolver<'_> {
    /// Search for a full-quality macro at successive fixed lengths. A completed
    /// length can settle the optimum, and an independent progress bound can
    /// exclude every finish. Resolve all other requests over all lengths.
    ///
    /// Requires non-adversarial settings, job level 1..=100, base gains 1..=2000,
    /// positive progress, quality 1..=65534, CP up to 2000 and durability in
    /// multiples of five from 5 to 100. Charges require Stellar Steady Hand.
    ///
    /// Returns [SolverException::InternalError] for unsupported settings and
    /// [SolverException::Interrupted] for cancellation. The solution callback
    /// receives only the final macro after replay. The queue metrics count
    /// generated and expanded labels. Step metrics count bound states and values.
    pub fn solve(&mut self) -> Result<Vec<Action>, SolverException> {
        self.last_solve_runtime_stats = MacroSolverStats::default();
        let _total_time = ScopedTimer::new("Total Time");
        let query = Query::new(
            self.settings,
            &self.interrupt_signal,
            &*self.progress_callback,
        )?;
        let mut stats = Statistics::default();
        let result = query.solve(&mut stats);
        let runtime = &mut self.last_solve_runtime_stats;
        runtime.search_queue_stats.inserted_nodes = stats.inserted;
        runtime.search_queue_stats.processed_nodes = stats.processed;
        runtime.step_lb_stats.states = stats.states;
        runtime.step_lb_stats.values = stats.values;
        let actions = result?;
        (self.solution_callback)(&actions);
        Ok(actions)
    }
}
