//! This is the only test of this program, because the allocator counts all threads together.
use std::alloc::System;

use cap::Cap;
use raphael_sim::{Action, ActionMask, Settings};
use raphael_solver::{AtomicFlag, SolverException, SolverSettings, TropicalSolver};

#[global_allocator]
static MEMORY: Cap<System> = Cap::new(System, usize::MAX);

/// A web page cannot have more than 4 GiB.
#[test]
fn a_search_that_runs_out_of_memory_stays_below_4_gib() {
    // The search has not finished this craft when it reaches its budget.
    let settings = SolverSettings {
        simulator_settings: Settings {
            max_cp: 2000,
            max_durability: 100,
            max_progress: u16::MAX,
            max_quality: u16::MAX,
            base_progress: 1200,
            base_quality: 90,
            job_level: 100,
            allowed_actions: ActionMask::all()
                .remove(Action::TrainedEye)
                .remove(Action::TrainedPerfection),
            adversarial: false,
            backload_progress: false,
            stellar_steady_hand_charges: u8::MAX,
        },
        allow_non_max_quality_solutions: true,
    };
    let mut solver = TropicalSolver::new(
        settings,
        Box::new(|_| {}),
        Box::new(|_| {}),
        AtomicFlag::new(),
    );
    let result = solver.solve();
    let peak = MEMORY.max_allocated();
    assert_eq!(result, Err(SolverException::OutOfMemory));
    assert!(peak as u64 <= 1 << 32, "{peak} bytes");
    // A search that gives up too early does not use its budget.
    assert!(peak as u64 >= 3 << 30, "{peak} bytes");
}
