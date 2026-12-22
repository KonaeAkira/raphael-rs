use raphael_sim::*;
use raphael_solver::{AtomicFlag, MacroSolver, SolverSettings};

#[derive(Debug, Clone, Copy)]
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
    // These settings exercise the adaptive admission check. A rejected
    // request must not look like a proof that the craft is impossible.
    #[cfg(feature = "adaptive")]
    if settings.simulator_settings.adversarial || settings.max_quality() == 0 {
        assert!(matches!(
            result,
            Err(raphael_solver::SolverException::InternalError(_))
        ));
        assert_eq!(solver.runtime_stats().search_queue_stats.processed_nodes, 0);
        return Vec::new();
    }
    let score = result.as_ref().map(|actions| {
        let final_state =
            SimulationState::from_macro(&settings.simulator_settings, actions).unwrap();
        assert!(final_state.progress >= settings.max_progress());
        if settings.simulator_settings.backload_progress {
            assert!(is_progress_backloaded(&settings, actions));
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
    });
    expected_score.assert_debug_eq(&score);
    // Queue and precomputation snapshots describe only the stock algorithm.
    if !cfg!(feature = "adaptive") {
        expected_runtime_stats.assert_debug_eq(&solver.runtime_stats());
    }
    result.unwrap_or_default()
}
