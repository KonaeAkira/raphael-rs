use bump_scope::BumpPool;
use raphael_sim::*;

use crate::{
    SolverSettings,
    actions::{FULL_SEARCH_ACTIONS, use_action_combo},
    test_utils::*,
};

use super::QualityUbSolver;

/// Test that the QualityUbSolver is consistent and admissible.
/// It is consistent if the step-lb of a parent state is never greater than the step-lb of a child state.
/// It is admissible if the quality-ub of a state is never less than the quality of a reachable final state.
fn check_consistency(solver_settings: SolverSettings) {
    let allocator = BumpPool::default();
    let mut solver = QualityUbSolver::new(
        solver_settings,
        crate::utils::AtomicFlag::default(),
        &allocator,
    );
    solver.precompute().unwrap();
    let solver_shard = solver.create_shard();
    for state in generate_random_states(solver_settings, 1_000_000)
        .filter(|state| state.effects.combo() == Combo::None)
    {
        let state_upper_bound = solver_shard.quality_upper_bound(state).unwrap();
        for action in FULL_SEARCH_ACTIONS {
            let child_upper_bound = match use_action_combo(&solver_settings, state, action) {
                Ok(child) => match child.is_final(&solver_settings.simulator_settings) {
                    false => solver_shard.quality_upper_bound(child).unwrap(),
                    true if child.progress >= solver_settings.max_progress() => {
                        Some(std::cmp::min(solver_settings.max_quality(), child.quality))
                    }
                    true => None,
                },
                Err(_) => None,
            };
            if state_upper_bound < child_upper_bound {
                dbg!(state, action, state_upper_bound, child_upper_bound);
                panic!("Parent's upper bound is less than child's upper bound");
            }
        }
    }
}

#[test_case::test_matrix(
    [20, 60, 80],
    [REGULAR_ACTIONS, NO_MANIPULATION, WITH_SPECIALIST_ACTIONS]
)]
fn consistency(max_durability: u16, allowed_actions: ActionMask) {
    let simulator_settings = Settings {
        max_progress: 2000,
        max_quality: 2000,
        max_durability,
        max_cp: 1000,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions,
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 1,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    check_consistency(solver_settings);
}

#[test]
fn tricks_of_the_trade_reduced_cp_headroom() {
    let simulator_settings = Settings {
        max_progress: 2000,
        max_quality: 60000,
        max_durability: 40,
        max_cp: 776,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions: ActionMask::all().remove(Action::TrainedEye),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let state = SimulationState::from_macro(
        &simulator_settings,
        &[
            Action::Manipulation,
            Action::HeartAndSoul,
            Action::TricksOfTheTrade,
        ],
    )
    .unwrap();
    let allocator = BumpPool::default();
    let mut solver = QualityUbSolver::new(
        solver_settings,
        crate::utils::AtomicFlag::default(),
        &allocator,
    );
    solver.precompute().unwrap();
    // This must not error (state must already be precomputed).
    solver.create_shard().quality_upper_bound(state).unwrap();
}

/// TricksOfTheTrade can skip over the CP value at which the child template becomes maximal.
#[test]
fn tricks_of_the_trade_skips_maximal_cp() {
    let simulator_settings = Settings {
        max_progress: 1000,
        max_quality: 0,
        max_durability: 80,
        max_cp: 500,
        base_progress: 250,
        base_quality: 250,
        job_level: 100,
        allowed_actions: REGULAR_ACTIONS.add(Action::HeartAndSoul),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let allocator = BumpPool::default();
    let mut solver = QualityUbSolver::new(
        solver_settings,
        crate::utils::AtomicFlag::default(),
        &allocator,
    );
    // This must not error (child states must already be precomputed).
    solver.precompute().unwrap();
}

/// Custom recipes can have a max durability that is not a multiple of 5.
#[test]
fn durability_not_multiple_of_five() {
    let simulator_settings = Settings {
        max_progress: 2000,
        max_quality: 20000,
        max_durability: 12,
        max_cp: 0,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions: REGULAR_ACTIONS.remove(Action::TrainedPerfection),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    // This state has 2 durability left, so it is not final.
    let state =
        SimulationState::from_macro(&simulator_settings, &[Action::BasicSynthesis]).unwrap();
    let allocator = BumpPool::default();
    let mut solver = QualityUbSolver::new(
        solver_settings,
        crate::utils::AtomicFlag::default(),
        &allocator,
    );
    solver.precompute().unwrap();
    // This must not error (state must already be precomputed).
    solver.create_shard().quality_upper_bound(state).unwrap();
}
