use raphael_sim::*;
use raphael_solver::{AtomicFlag, MacroSolver, SolverException, SolverSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
struct SolutionScore {
    pub capped_quality: u16,
    pub steps: usize,
    pub duration: u16,
    pub overflow_quality: u16,
}

fn is_progress_backloaded(settings: &SolverSettings, actions: &[Action]) -> bool {
    let mut state = SimulationState::new(&settings.simulator_settings);
    let mut quality_lock = None;
    for action in actions {
        state = state
            .use_action(*action, Condition::Normal, &settings.simulator_settings)
            .unwrap();
        if state.progress != 0 && quality_lock.is_none() {
            quality_lock = Some(state.quality);
        }
    }
    quality_lock.is_none_or(|quality| state.quality == quality)
}

fn solution_score(
    settings: SolverSettings,
    result: &Result<Vec<Action>, SolverException>,
) -> Result<SolutionScore, SolverException> {
    result.clone().map(|actions| {
        let final_state =
            SimulationState::from_macro(&settings.simulator_settings, &actions).unwrap();
        assert!(final_state.progress >= settings.max_progress());
        if settings.simulator_settings.backload_progress {
            assert!(is_progress_backloaded(&settings, &actions));
        }
        SolutionScore {
            capped_quality: std::cmp::min(final_state.quality, settings.max_quality()),
            steps: actions.len(),
            duration: actions
                .iter()
                .map(|action| u16::from(action.time_cost()))
                .sum(),
            overflow_quality: final_state.quality.saturating_sub(settings.max_quality()),
        }
    })
}

/// Checks the solver against the snapshots. Returns its macro.
pub fn test_with_settings(
    settings: SolverSettings,
    expected_score: expect_test::Expect,
    expected_runtime_stats: expect_test::Expect,
) -> Vec<Action> {
    let mut solver = MacroSolver::new(
        settings,
        Box::new(|_| {}),
        Box::new(|_| {}),
        AtomicFlag::new(),
    );
    let result = solver.solve();
    let score = solution_score(settings, &result);
    expected_score.assert_debug_eq(&score);
    expected_runtime_stats.assert_debug_eq(&solver.runtime_stats());
    result.unwrap_or_default()
}
