use std::cmp::Reverse;
use std::collections::BTreeMap;

use raphael_sim::SimulationState;
use rayon::prelude::*;
use smallvec::SmallVec;

use super::pareto_front::ParetoFront;
use super::search_queue::SearchScore;
use super::solver::{Solution, score_child};
use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use crate::utils::{AtomicFlag, ScopedTimer};
use crate::{QualityUbSolver, SolverException, SolverSettings, StepLbSolver};

#[derive(Clone)]
pub struct Node {
    pub state: SimulationState,
    pub score: SearchScore,
    pub actions: SmallVec<[ActionCombo; 24]>,
}

/// Returns the best solution found when starting from `starting_nodes`.
pub fn beam_search(
    settings: &SolverSettings,
    quality_ub_solver: &QualityUbSolver,
    step_lb_solver: &StepLbSolver,
    interrupt_signal: &AtomicFlag,
    beam_width: usize,
    starting_nodes: Vec<Node>,
) -> Result<Option<Solution>, SolverException> {
    let _timer = ScopedTimer::new("Beam Search");
    let mut solution: Option<Solution> = None;
    let mut pareto_front = ParetoFront::default();
    // Unexpanded nodes, grouped by number of steps.
    let mut layers: BTreeMap<u8, Vec<Node>> = BTreeMap::new();
    for node in starting_nodes {
        let layer = layers.entry(node.score.current_steps).or_default();
        layer.push(node);
    }
    while let Some((_steps, mut layer)) = layers.pop_first() {
        if interrupt_signal.is_set() {
            return Err(SolverException::Interrupted);
        }
        if let Some(solution) = &solution {
            layer.retain(|node| node.score > solution.score.0);
        }
        let mut beam: Vec<Node> = pareto_front
            .insert_batch(layer, |node| &node.state, |node| node.score)
            .collect();
        // Many nodes have the same score, so the tie-break matters a lot.
        beam.par_sort_by_key(|node| Reverse((node.score, node.state.quality)));
        beam.truncate(beam_width);

        let children: Vec<Vec<Node>> = beam
            .par_iter()
            .map(|node| expand(node, settings, quality_ub_solver, step_lb_solver))
            .collect::<Result<_, SolverException>>()?;
        for child in children.into_iter().flatten() {
            if child.state.progress < settings.max_progress() {
                let layer = layers.entry(child.score.current_steps).or_default();
                layer.push(child);
                continue;
            }
            let score = (child.score, child.state.quality);
            if solution.as_ref().is_none_or(|best| best.score < score) {
                solution = Some(Solution {
                    score,
                    solver_actions: child.actions.into_vec(),
                });
            }
        }
    }
    Ok(solution)
}

fn expand(
    node: &Node,
    settings: &SolverSettings,
    quality_ub_solver: &QualityUbSolver,
    step_lb_solver: &StepLbSolver,
) -> Result<Vec<Node>, SolverException> {
    let mut children = Vec::new();
    for action in FULL_SEARCH_ACTIONS {
        if let Ok(state) = use_action_combo(settings, node.state, action)
            && let Some(score) = score_child(
                settings,
                quality_ub_solver,
                step_lb_solver,
                &state,
                node.score,
                action,
            )?
        {
            let mut actions = node.actions.clone();
            actions.push(action);
            children.push(Node {
                state,
                score,
                actions,
            });
        }
    }
    Ok(children)
}
