#[cfg(not(feature = "tropical"))]
mod pareto_front;
#[cfg(not(feature = "tropical"))]
mod search_queue;
#[cfg(not(feature = "tropical"))]
mod solver;
#[cfg(feature = "tropical")]
mod tropical;

#[cfg(not(feature = "tropical"))]
use crate::FinishSolver;
use crate::{AtomicFlag, SolverSettings, stats::MacroSolverStats};
use raphael_sim::Action;

type SolutionCallback<'a> = dyn Fn(&[Action]) + 'a;
type ProgressCallback<'a> = dyn Fn(usize) + 'a;

pub struct MacroSolver<'a> {
    settings: SolverSettings,
    solution_callback: Box<SolutionCallback<'a>>,
    progress_callback: Box<ProgressCallback<'a>>,
    #[cfg(not(feature = "tropical"))]
    finish_solver: FinishSolver,
    interrupt_signal: AtomicFlag,
    last_solve_runtime_stats: MacroSolverStats,
}

impl<'a> MacroSolver<'a> {
    /// Clients that reuse saved solutions must distinguish the two search algorithms.
    pub const IS_TROPICAL: bool = cfg!(feature = "tropical");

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
            #[cfg(not(feature = "tropical"))]
            finish_solver: FinishSolver::new(settings),
            interrupt_signal,
            last_solve_runtime_stats: MacroSolverStats::default(),
        }
    }

    pub fn runtime_stats(&self) -> MacroSolverStats {
        self.last_solve_runtime_stats
    }
}
