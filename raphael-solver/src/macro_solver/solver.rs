use bump_scope::BumpPool;
use raphael_sim::*;
use rayon::prelude::*;
use smallvec::SmallVec;

use super::beam_search::{self, beam_search};
use super::search_queue::{SearchQueueStats, SearchScore};
use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use crate::macro_solver::search_queue::{Batch, Candidate, SearchQueue};
use crate::quality_upper_bound_solver::QualityUbSolverStats;
use crate::step_lower_bound_solver::StepLbSolverStats;
use crate::utils::AtomicFlag;
use crate::utils::ScopedTimer;
use crate::{QualityUbSolver, SolverException, SolverSettings, StepLbSolver};

use std::vec::Vec;

#[derive(Clone)]
pub struct Solution {
    pub score: (SearchScore, u16),
    pub solver_actions: Vec<ActionCombo>,
}

impl Solution {
    fn actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        for solver_action in &self.solver_actions {
            actions.extend_from_slice(solver_action.actions());
        }
        actions
    }
}

/// Chunks per thread for the main search loop node expansion and filtering.
/// A lower number reduces the number of workers but deteriorates load balancing.
const CHUNKS_PER_THREAD: usize = 16;

const MAX_BEAM_WIDTH: usize = 8_000;
const INITIAL_BEAM_WIDTH: usize = 1_000;
const INITIAL_BEAM_INTERVAL: usize = 1_000_000;

type SolutionCallback<'a> = dyn Fn(&[Action]) + 'a;
type ProgressCallback<'a> = dyn Fn(usize) + 'a;

#[derive(Debug, Default, Clone, Copy)]
pub struct MacroSolverStats {
    pub search_queue_stats: SearchQueueStats,
    pub quality_ub_stats: QualityUbSolverStats,
    pub step_lb_stats: StepLbSolverStats,
}

pub struct MacroSolver<'a> {
    settings: SolverSettings,
    solution_callback: Box<SolutionCallback<'a>>,
    progress_callback: Box<ProgressCallback<'a>>,
    interrupt_signal: AtomicFlag,
    last_solve_runtime_stats: MacroSolverStats,
}

impl<'a> MacroSolver<'a> {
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
            last_solve_runtime_stats: MacroSolverStats::default(),
        }
    }

    pub fn solve(&mut self) -> Result<Vec<Action>, SolverException> {
        log::debug!(
            "rayon::current_num_threads() = {}",
            rayon::current_num_threads()
        );

        self.last_solve_runtime_stats = MacroSolverStats::default();
        let allocator = BumpPool::default();
        let mut quality_ub_solver =
            QualityUbSolver::new(self.settings, self.interrupt_signal.clone(), &allocator);
        let mut step_lb_solver = StepLbSolver::new(self.settings, self.interrupt_signal.clone());

        let _total_time = ScopedTimer::new("Total Time");

        let initial_state = SimulationState::new(&self.settings.simulator_settings);

        let timer = ScopedTimer::new("Quality UB Solver");
        quality_ub_solver.precompute()?;
        drop(timer);

        // The StepLbSolver is only queried when a state has the potential to reach max_quality.
        // If the quality upper-bound of the initial state is less than max_quality, then no
        // subsequent state can reach max_quality, which in turn means the StepLbSolver is not needed.
        let initial_state_quality_ub = quality_ub_solver.quality_upper_bound(initial_state)?;
        let Some(initial_state_quality_ub) = initial_state_quality_ub else {
            self.last_solve_runtime_stats.quality_ub_stats = quality_ub_solver.runtime_stats();
            return Err(SolverException::NoSolution);
        };
        if initial_state_quality_ub >= self.settings.max_quality() {
            let _timer = ScopedTimer::new("Step LB Solver");
            step_lb_solver.precompute()?;
        }

        let beam_solution = beam_search(
            &self.settings,
            &quality_ub_solver,
            &step_lb_solver,
            &self.interrupt_signal,
            INITIAL_BEAM_WIDTH,
            vec![beam_search::Node {
                state: initial_state,
                score: SearchScore::MAX,
                actions: SmallVec::default(),
            }],
        )?;

        let timer = ScopedTimer::new("Search");
        let actions = self
            .do_solve(
                &quality_ub_solver,
                &mut step_lb_solver,
                initial_state,
                beam_solution,
            )?
            .actions();
        drop(timer);

        log::debug!("{:?}", self.runtime_stats());

        Ok(actions)
    }

    fn do_solve(
        &mut self,
        quality_ub_solver: &QualityUbSolver,
        step_lb_solver: &mut StepLbSolver,
        state: SimulationState,
        mut solution: Option<Solution>,
    ) -> Result<Solution, SolverException> {
        let mut search_queue = SearchQueue::new(self.settings, state);
        let mut min_accepted_score = match &solution {
            Some(solution) => {
                (self.solution_callback)(&solution.actions());
                solution.score.0
            }
            None => SearchScore::MIN,
        };
        let mut next_beam_width = INITIAL_BEAM_WIDTH;
        let mut next_beam_search = INITIAL_BEAM_INTERVAL;

        while let Some(Batch {
            max_score: score,
            nodes: batch,
        }) = search_queue.pop_batch()?
            && score >= min_accepted_score
        {
            if self.interrupt_signal.is_set() {
                return Err(SolverException::Interrupted);
            }

            if score.quality_upper_bound >= self.settings.max_quality()
                && score.steps_lower_bound != u8::MAX
            {
                let budget = score.steps_lower_bound.saturating_add(1);
                step_lb_solver.extend_precompute(budget)?;
            }

            // Most inserted nodes are never processed if the best known solution is bad,
            // so look for a better one whenever many nodes have been inserted.
            let inserted_nodes = search_queue.runtime_stats().inserted_nodes;
            if inserted_nodes >= next_beam_search {
                next_beam_width = MAX_BEAM_WIDTH.min(2 * next_beam_width);
                next_beam_search = 2 * inserted_nodes;
                let nodes = batch
                    .par_iter()
                    .map(|&(state, score, node_idx)| beam_search::Node {
                        state,
                        score,
                        actions: search_queue
                            .get_actions_from_node_idx(node_idx)
                            .into_iter()
                            .collect(),
                    })
                    .collect();
                let beam_solution = beam_search(
                    &self.settings,
                    quality_ub_solver,
                    step_lb_solver,
                    &self.interrupt_signal,
                    next_beam_width,
                    nodes,
                )?;
                if let Some(beam_solution) = beam_solution
                    && solution
                        .as_ref()
                        .is_none_or(|best| best.score < beam_solution.score)
                {
                    min_accepted_score = beam_solution.score.0;
                    search_queue.drop_nodes_below_score(min_accepted_score);
                    (self.solution_callback)(&beam_solution.actions());
                    solution = Some(beam_solution);
                }
            }

            let create_worker_data = || WorkerData {
                settings: &self.settings,
                quality_ub_solver,
                step_lb_solver,
                search_queue: &search_queue,
                min_accepted_score,
                candidate_states: Vec::new(),
                best_intermediate_solution: None,
            };

            let num_chunks = CHUNKS_PER_THREAD * rayon::current_num_threads();
            let chunk_len = std::cmp::max(1, batch.len().div_ceil(num_chunks));
            let worker_results = batch
                .par_chunks(chunk_len)
                .map(|chunk| {
                    let mut worker_data = create_worker_data();
                    for &(state, score, backtrack_id) in chunk {
                        worker_data.process_state(state, score, backtrack_id)?;
                    }
                    Ok(worker_data.finalize())
                })
                .collect::<Result<Vec<_>, SolverException>>()?;

            // Update the current best intermediate solution.
            for worker_data in &worker_results {
                if let Some(worker_solution) = worker_data.best_intermediate_solution.as_ref()
                    && Some(worker_solution.score) > solution.as_ref().map(|s| s.score)
                {
                    solution = Some(worker_solution.clone());
                    (self.solution_callback)(&solution.as_ref().unwrap().actions());
                }
            }

            min_accepted_score = worker_results
                .iter()
                .map(|result| result.min_accepted_score)
                .max()
                .unwrap_or(min_accepted_score);
            search_queue.drop_nodes_below_score(min_accepted_score);

            // Add all eligible candidate states to the search queue.
            let candidate_lists: Vec<&[Candidate]> = worker_results
                .iter()
                .map(|worker_data| {
                    let candidates = &worker_data.candidate_states;
                    let first_eligible = candidates
                        .partition_point(|candidate| candidate.score < min_accepted_score);
                    &candidates[first_eligible..]
                })
                .collect();
            search_queue.push_sorted(&candidate_lists);

            (self.progress_callback)(search_queue.runtime_stats().processed_nodes);
        }

        self.last_solve_runtime_stats = MacroSolverStats {
            search_queue_stats: search_queue.runtime_stats(),
            quality_ub_stats: quality_ub_solver.runtime_stats(),
            step_lb_stats: step_lb_solver.runtime_stats(),
        };

        if let Some(solution) = &solution
            && solution.score.0.quality_upper_bound < self.settings.max_quality()
            && !self.settings.allow_non_max_quality_solutions
        {
            return Err(SolverException::NoSolution);
        }

        solution.ok_or(SolverException::NoSolution)
    }

    pub fn runtime_stats(&self) -> MacroSolverStats {
        self.last_solve_runtime_stats
    }
}

struct WorkerResult {
    min_accepted_score: SearchScore,
    candidate_states: Vec<Candidate>,
    best_intermediate_solution: Option<Solution>,
}

struct WorkerData<'main, 'alloc> {
    settings: &'main SolverSettings,
    quality_ub_solver: &'main QualityUbSolver<'alloc>,
    step_lb_solver: &'main StepLbSolver,
    search_queue: &'main SearchQueue,
    min_accepted_score: SearchScore,
    candidate_states: Vec<Candidate>,
    best_intermediate_solution: Option<Solution>,
}

impl<'main, 'alloc> WorkerData<'main, 'alloc> {
    fn finalize(mut self) -> WorkerResult {
        self.candidate_states
            .sort_by_key(|candidate| candidate.score);
        WorkerResult {
            min_accepted_score: self.min_accepted_score,
            candidate_states: self.candidate_states,
            best_intermediate_solution: self.best_intermediate_solution,
        }
    }

    fn update_min_score(&mut self, score: SearchScore) {
        self.min_accepted_score = std::cmp::max(self.min_accepted_score, score);
    }

    fn add_candidate_state(
        &mut self,
        state: SimulationState,
        score: SearchScore,
        action: ActionCombo,
        parent_id: usize,
    ) -> Result<(), SolverException> {
        if state.progress >= self.settings.max_progress() {
            if self
                .best_intermediate_solution
                .as_ref()
                .is_none_or(|solution| solution.score < (score, state.quality))
            {
                let mut actions = self.search_queue.get_actions_from_node_idx(parent_id);
                actions.push(action);
                self.best_intermediate_solution = Some(Solution {
                    score: (score, state.quality),
                    solver_actions: actions.into_vec(),
                });
            }
        } else if score >= self.min_accepted_score {
            self.candidate_states
                .push(Candidate::try_new(score, action, parent_id)?);
        }
        Ok(())
    }

    fn process_state(
        &mut self,
        state: SimulationState,
        score: SearchScore,
        backtrack_id: usize,
    ) -> Result<(), SolverException> {
        for action in FULL_SEARCH_ACTIONS {
            if let Ok(state) = use_action_combo(self.settings, state, action) {
                let Some(child_score) = score_child(
                    self.settings,
                    self.quality_ub_solver,
                    self.step_lb_solver,
                    &state,
                    score,
                    action,
                )?
                else {
                    continue;
                };
                if state.progress >= self.settings.max_progress() {
                    self.update_min_score(child_score);
                }
                self.add_candidate_state(state, child_score, action, backtrack_id)?;
            }
        }
        Ok(())
    }
}

/// Returns `None` if the child state cannot lead to a valid solution.
pub fn score_child(
    settings: &SolverSettings,
    quality_ub_solver: &QualityUbSolver,
    step_lb_solver: &StepLbSolver,
    state: &SimulationState,
    parent_score: SearchScore,
    action: ActionCombo,
) -> Result<Option<SearchScore>, SolverException> {
    let current_steps = parent_score.current_steps + action.steps();
    let current_duration = parent_score.current_duration + action.duration();
    if state.progress >= settings.max_progress() {
        return Ok(Some(SearchScore {
            quality_upper_bound: std::cmp::min(state.quality, settings.max_quality()),
            steps_lower_bound: current_steps,
            duration_lower_bound: current_duration,
            current_steps,
            current_duration,
        }));
    }
    if state.is_final(&settings.simulator_settings) {
        return Ok(None);
    }
    let Some(quality_upper_bound) = quality_ub_solver.quality_upper_bound(*state)? else {
        return Ok(None);
    };
    let quality_upper_bound = std::cmp::min(parent_score.quality_upper_bound, quality_upper_bound);
    let steps_lower_bound = if quality_upper_bound >= settings.max_quality() {
        let hint = parent_score.steps_lower_bound.saturating_sub(current_steps);
        step_lb_solver
            .step_lower_bound(*state, hint)?
            .saturating_add(current_steps)
    } else if settings.allow_non_max_quality_solutions {
        current_steps
    } else {
        return Ok(None);
    };
    Ok(Some(SearchScore {
        quality_upper_bound,
        steps_lower_bound,
        duration_lower_bound: current_duration + 3,
        current_steps,
        current_duration,
    }))
}
