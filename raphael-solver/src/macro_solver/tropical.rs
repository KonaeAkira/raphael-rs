use super::MacroSolver;
use crate::{
    SolverException,
    stats::MacroSolverStats,
    tropical::{Statistics, TropicalSolver},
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
        let _total_time = ScopedTimer::new("Tropical / Total Time");
        let mut stats = Statistics::default();
        let solver = TropicalSolver::new(
            self.settings,
            &self.interrupt_signal,
            &*self.progress_callback,
            &mut stats,
        )?;
        let result = solver.solve();
        let runtime = &mut self.last_solve_runtime_stats;
        runtime.search_queue_stats.inserted_nodes = stats.generated_labels;
        runtime.search_queue_stats.processed_nodes = stats.expanded_labels;
        runtime.step_lb_stats.states = stats.bound_states;
        runtime.step_lb_stats.values = stats.bound_values;
        let actions = result?;
        (self.solution_callback)(&actions);
        Ok(actions)
    }
}
