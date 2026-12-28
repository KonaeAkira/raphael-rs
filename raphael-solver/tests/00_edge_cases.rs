use expect_test::expect;
use raphael_sim::*;
use raphael_solver::{AtomicFlag, MacroSolver, SolverSettings};

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
struct SolutionScore {
    pub capped_quality: u16,
    pub steps: u8,
    pub duration: u8,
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

fn test_with_settings(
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
    let score = result.clone().map(|actions| {
        let final_state =
            SimulationState::from_macro(&settings.simulator_settings, &actions).unwrap();
        assert!(final_state.progress >= settings.max_progress());
        if settings.simulator_settings.backload_progress {
            assert!(is_progress_backloaded(&settings, &actions));
        }
        SolutionScore {
            capped_quality: std::cmp::min(final_state.quality, settings.max_quality()),
            steps: actions.len() as u8,
            duration: actions.iter().map(|action| action.time_cost()).sum(),
            overflow_quality: final_state.quality.saturating_sub(settings.max_quality()),
        }
    });
    expected_score.assert_debug_eq(&score);
    expected_runtime_stats.assert_debug_eq(&solver.runtime_stats());
    result.unwrap_or_default()
}

#[test]
fn unsolvable() {
    let simulator_settings = Settings {
        max_cp: 100,
        max_durability: 60,
        max_progress: 4000,
        max_quality: 1000,
        base_progress: 100,
        base_quality: 100,
        job_level: 90,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Err(
            NoSolution,
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 0,
                processed_nodes: 0,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 62567,
                values: 270695,
            },
            step_lb_stats: StepLbSolverStats {
                states: 0,
                values: 0,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
fn zero_quality() {
    let simulator_settings = Settings {
        max_cp: 80,
        max_durability: 60,
        max_progress: 1920,
        max_quality: 1000,
        base_progress: 100,
        base_quality: 100,
        job_level: 90,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 0,
                steps: 5,
                duration: 14,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 170,
                processed_nodes: 98,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 47358,
                values: 174900,
            },
            step_lb_stats: StepLbSolverStats {
                states: 0,
                values: 0,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
fn max_quality() {
    let simulator_settings = Settings {
        max_cp: 400,
        max_durability: 60,
        max_progress: 2000,
        max_quality: 1000,
        base_progress: 100,
        base_quality: 100,
        job_level: 90,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 1000,
                steps: 11,
                duration: 28,
                overflow_quality: 100,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1004546,
                processed_nodes: 68237,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 416500,
                values: 2188755,
            },
            step_lb_stats: StepLbSolverStats {
                states: 13774,
                values: 227863,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
fn large_progress_quality_increase() {
    let simulator_settings = Settings {
        max_cp: 300,
        max_durability: 40,
        max_progress: u16::MAX,
        max_quality: u16::MAX,
        base_progress: 10000,
        base_quality: 10000,
        job_level: 100,
        allowed_actions: ActionMask::all(),
        adversarial: true,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 65535,
                steps: 4,
                duration: 11,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 332,
                processed_nodes: 45,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 1917573,
                values: 6154129,
            },
            step_lb_stats: StepLbSolverStats {
                states: 856,
                values: 3457,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
fn backload_progress_single_delicate_synthesis() {
    let simulator_settings = Settings {
        max_cp: 100,
        max_durability: 20,
        max_progress: 100,
        max_quality: 100,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: true,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 100,
                steps: 1,
                duration: 3,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1,
                processed_nodes: 1,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 4490,
                values: 4490,
            },
            step_lb_stats: StepLbSolverStats {
                states: 1,
                values: 1,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/216
fn issue_216_steplbsolver_crash() {
    let simulator_settings = Settings {
        max_cp: 649,
        max_durability: 40,
        max_progress: 2125,
        max_quality: 8600,
        base_progress: 400,
        base_quality: 468,
        job_level: 100,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 8600,
                steps: 10,
                duration: 25,
                overflow_quality: 596,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1455286,
                processed_nodes: 79403,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 318011,
                values: 1238748,
            },
            step_lb_stats: StepLbSolverStats {
                states: 11070,
                values: 58944,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/312
fn issue_312_quick_innovation_reflect() {
    let simulator_settings = Settings {
        max_cp: 18,
        max_durability: 55,
        max_progress: 550,
        max_quality: 1399,
        base_progress: 306,
        base_quality: 311,
        job_level: 100,
        allowed_actions: ActionMask::regular().add(Action::QuickInnovation),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 1399,
                steps: 3,
                duration: 9,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 20,
                processed_nodes: 4,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 42561,
                values: 49528,
            },
            step_lb_stats: StepLbSolverStats {
                states: 89,
                values: 153,
            },
        }
    "#]];
    let actions = test_with_settings(solver_settings, expected_score, expected_runtime_stats);
    assert_eq!(
        actions,
        [
            Action::QuickInnovation,
            Action::Reflect,
            Action::CarefulSynthesis
        ]
    );
}

#[test]
/// The Hasty Touch > Daring Touch "combo" is not actually a combo, as Daring Touch is enabled
/// by the Expedience effect, which means that actions that don't tick effects such as Quick Innovation
/// may be used inbetween Hasty Touch and Daring Touch.
///
/// This is a specially constructed case where using Hasty Touch > Quick Innovation > Daring Touch
/// is optimal to test that the solver doesn't accidentally "optimize away" this particular case.
fn daring_touch_interrupted_combo() {
    let simulator_settings = Settings {
        max_cp: 0,
        max_durability: 30,
        max_progress: 500,
        max_quality: 347,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions: ActionMask::regular().add(Action::QuickInnovation),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 1,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 347,
                steps: 5,
                duration: 14,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 19,
                processed_nodes: 6,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 36036,
                values: 46722,
            },
            step_lb_stats: StepLbSolverStats {
                states: 1722,
                values: 3229,
            },
        }
    "#]];
    let actions = test_with_settings(solver_settings, expected_score, expected_runtime_stats);
    assert_eq!(
        actions,
        [
            Action::StellarSteadyHand,
            Action::HastyTouch,
            Action::QuickInnovation,
            Action::DaringTouch,
            Action::RapidSynthesis
        ]
    );
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/298
fn low_level_steplbsolver_crash() {
    let simulator_settings = Settings {
        max_cp: 10,
        max_durability: 60,
        max_progress: 45,
        max_quality: 250,
        base_progress: 22,
        base_quality: 68,
        job_level: 6,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 0,
                steps: 3,
                duration: 9,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 3,
                processed_nodes: 3,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 1074,
                values: 1874,
            },
            step_lb_stats: StepLbSolverStats {
                states: 255,
                values: 255,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
/// Test a bug where the solver would sometimes give a macro that does not reach target quality
/// even with `allow_non_max_quality_solutions = false`.
/// https://github.com/KonaeAkira/raphael-rs/issues/352
fn solution_must_reach_target_quality() {
    let simulator_settings = Settings {
        max_cp: 710,
        max_durability: 35,
        max_progress: 5622,
        max_quality: 14204,
        base_progress: 300,
        base_quality: 280,
        job_level: 100,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: false,
    };
    let expected_score = expect![[r#"
        Err(
            NoSolution,
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 7329,
                processed_nodes: 5990,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 1024266,
                values: 20795551,
            },
            step_lb_stats: StepLbSolverStats {
                states: 86582,
                values: 2833426,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/355
fn high_max_stellar_steady_hand_charges() {
    // Regrowth Formula Compounds - 5855/5424/776
    let simulator_settings = Settings {
        max_cp: 776,
        max_durability: 45,
        max_progress: 6900,
        max_quality: 22100,
        base_progress: 311,
        base_quality: 297,
        job_level: 100,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 4,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: false,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 22100,
                steps: 34,
                duration: 85,
                overflow_quality: 186,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 4412382,
                processed_nodes: 483188,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 15175788,
                values: 215451643,
            },
            step_lb_stats: StepLbSolverStats {
                states: 1055617,
                values: 19338952,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
/// This particular config requires using Observe on its own as a cheap way to tick Manipulation.
fn standalone_observe_required_to_finish() {
    let simulator_settings = Settings {
        max_cp: 148,
        max_durability: 20,
        max_progress: 1125,
        max_quality: 1000,
        base_progress: 100,
        base_quality: 100,
        job_level: 65,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 0,
                steps: 7,
                duration: 19,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1320,
                processed_nodes: 754,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 20240,
                values: 50972,
            },
            step_lb_stats: StepLbSolverStats {
                states: 0,
                values: 0,
            },
        }
    "#]];
    let actions = test_with_settings(solver_settings, expected_score, expected_runtime_stats);
    assert_eq!(
        actions,
        [
            Action::MuscleMemory,
            Action::Manipulation,
            Action::Observe,
            Action::Veneration,
            Action::CarefulSynthesis,
            Action::CarefulSynthesis,
            Action::CarefulSynthesis
        ]
    );
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/396
fn muscle_memory_progress_rounding() {
    let simulator_settings = Settings {
        max_cp: 620,
        max_durability: 35,
        max_progress: 7150,
        max_quality: 10675,
        base_progress: 274,
        base_quality: 301,
        job_level: 100,
        allowed_actions: ActionMask::regular(),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: false,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 10675,
                steps: 22,
                duration: 59,
                overflow_quality: 45,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 6686,
                processed_nodes: 5538,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 868766,
                values: 17175882,
            },
            step_lb_stats: StepLbSolverStats {
                states: 54230,
                values: 2303125,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}

#[test]
fn delicate_synthesis_required_to_finish() {
    let simulator_settings = Settings {
        max_cp: 32,
        max_durability: 10,
        max_progress: 150,
        max_quality: 100,
        base_progress: 100,
        base_quality: 100,
        job_level: 100,
        allowed_actions: ActionMask::none()
            .add(Action::BasicSynthesis)
            .add(Action::DelicateSynthesis),
        adversarial: true,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 100,
                steps: 1,
                duration: 3,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1,
                processed_nodes: 1,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 101,
                values: 101,
            },
            step_lb_stats: StepLbSolverStats {
                states: 1,
                values: 1,
            },
        }
    "#]];
    let actions = test_with_settings(solver_settings, expected_score, expected_runtime_stats);
    assert_eq!(actions, [Action::DelicateSynthesis]);
}

#[test]
/// https://github.com/KonaeAkira/raphael-rs/issues/396
fn max_durability_of_five() {
    let simulator_settings = Settings {
        max_cp: 32,
        max_durability: 5,
        max_progress: 100,
        max_quality: 100,
        base_progress: 100,
        base_quality: 100,
        job_level: 86,
        allowed_actions: ActionMask::regular().add(Action::HeartAndSoul),
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    };
    let solver_settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    let expected_score = expect![[r#"
        Ok(
            SolutionScore {
                capped_quality: 100,
                steps: 1,
                duration: 3,
                overflow_quality: 0,
            },
        )
    "#]];
    let expected_runtime_stats = expect![[r#"
        MacroSolverStats {
            search_queue_stats: SearchQueueStats {
                inserted_nodes: 1,
                processed_nodes: 1,
            },
            quality_ub_stats: QualityUbSolverStats {
                states: 374,
                values: 374,
            },
            step_lb_stats: StepLbSolverStats {
                states: 1,
                values: 1,
            },
        }
    "#]];
    test_with_settings(solver_settings, expected_score, expected_runtime_stats);
}
