use super::*;
use crate::SolverSettings;
use crate::{AtomicFlag, tropical::tests::settings};

// Enumerate the actual solver language without memoization, dominance or bounds.
type Score = (u8, u16, Reverse<u16>);
fn enumerate(
    s: SolverSettings,
    state: SimulationState,
    lines: u8,
    duration: u16,
    best: &mut Option<Score>,
) {
    if state.is_final(&s.simulator_settings) {
        let score = (lines, duration, Reverse(state.quality));
        if state.progress >= s.max_progress()
            && state.quality >= s.max_quality()
            && best.is_none_or(|x| score < x)
        {
            *best = Some(score);
        }
        return;
    }
    if lines >= 5 || best.is_some_and(|(n, _, _)| lines >= n) {
        return;
    }
    for a in FULL_SEARCH_ACTIONS {
        if lines + a.steps() <= 5
            && let Ok(child) = use_action_combo(&s, state, a)
        {
            enumerate(
                s,
                child,
                lines + a.steps(),
                duration + u16::from(a.duration()),
                best,
            );
        }
    }
}

#[test]
fn early_compaction_preserves_each_pending_frontier_across_wraparound() {
    let s = settings(&[Action::BasicSynthesis]);
    let mut early: [Vec<Label>; 4] = Default::default();
    for d in 4u8..=6 {
        let make = |cp, quality, extra| Label {
            state: SimulationState {
                cp,
                quality,
                ..SimulationState::new(&s.simulator_settings)
            },
            duration: 2 * u16::from(d) + extra,
            parent: ROOT,
            action: ActionCombo::None,
        };
        early[usize::from(d) % 4] = vec![
            make(9, 4, 0),
            make(10, 4, 0),
            make(8, 7, d.into()),
            make(10, 4, 0),
        ];
    }
    let mut late = early.clone();
    compact_pending(&mut early, 3, 7);
    for d in 4u8..=6 {
        let i = usize::from(d) % 4;
        assert_eq!(early[i].len(), 2);
        // A new prefix dominates both an earlier survivor and its discards.
        let mut x = late[i][0];
        x.state.cp = 11;
        x.state.quality = 5;
        for batch in [&mut early[i], &mut late[i]] {
            batch.push(x);
            prune(batch, d);
        }
        let keys = |a: &[Label]| {
            a.iter()
                .map(|v| (v.key(), v.state.cp, v.state.quality, v.duration))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&early[i]), keys(&late[i]));
        assert_eq!(early[i].len(), 2);
    }
}

#[test]
fn exact_length_wait_and_overflow_match_unpruned_enumeration() {
    for backload in [false, true] {
        for target in [1, 100, 120, 220, 300] {
            for (adversarial, strict) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let mut s = enumeration_settings();
                s.allow_non_max_quality_solutions = !strict;
                s.simulator_settings.backload_progress = backload;
                s.simulator_settings.adversarial = adversarial;
                s.simulator_settings.max_quality = target;
                let stop = AtomicFlag::new();
                check_enumeration(&Query::new(s, &stop, &|_| {}).unwrap());
            }
        }
    }
}

pub(in crate::tropical) fn enumeration_settings() -> SolverSettings {
    use Action::*;
    settings(&[
        Groundwork,
        DelicateSynthesis,
        BasicSynthesis,
        BasicTouch,
        StandardTouch,
        AdvancedTouch,
        Observe,
        GreatStrides,
        Innovation,
        TrainedPerfection,
    ])
}

pub(in crate::tropical) fn check_enumeration(query: &Query<'_>) {
    let s = query.settings();
    let sim = &s.simulator_settings;
    let mut best = None;
    enumerate(*s, SimulationState::new(sim), 0, 0, &mut best);
    let mut stats = Statistics::default();
    let Outcome::Solved(candidate) = HorizonSolver::solve(query, &mut stats).unwrap() else {
        panic!("Horizon should settle this small search");
    };
    let actions = query.replay(candidate).unwrap();
    let state = SimulationState::from_macro(sim, &actions).unwrap();
    assert!(state.progress >= s.max_progress());
    let duration = actions.iter().map(|a| u16::from(a.time_cost())).sum();
    assert_eq!(
        best,
        Some((actions.len() as u8, duration, Reverse(state.quality)))
    );
    assert!(stats.expanded_labels > 0 && stats.expanded_labels <= stats.generated_labels);
}

#[test]
fn cp_sweep_matches_pairwise_dominance() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    for (depth, losses) in [0, 1, 8, MAX_HORIZON]
        .into_iter()
        .flat_map(|depth| [1, 13].map(|losses| (depth, losses)))
    {
        let mut labels: Vec<_> = (0..341usize)
            .map(|i| {
                let mut state = SimulationState::new(&sim);
                state.progress = (i % 3) as u16;
                state.cp = ((i * 11) % 49) as u16;
                state.quality = if i % 67 == 0 {
                    u16::MAX
                } else {
                    ((i * 37) % 79) as u16
                };
                state.unreliable_quality = ((i * 5) % losses).saturating_sub(6) as u16;
                Label {
                    state,
                    duration: u16::from(depth) * 2 + (i % (usize::from(depth) + 1)) as u16,
                    action: ActionCombo::None,
                    parent: i as u32,
                }
            })
            .collect();
        labels.extend_from_within(..79);
        let all = labels.clone();
        prune(&mut labels, depth);
        for x in all {
            assert!(labels.iter().any(|y| x.key() == y.key() && y.covers(&x)));
        }
        for (i, x) in labels.iter().enumerate() {
            assert!(
                !labels
                    .iter()
                    .enumerate()
                    .any(|(j, y)| i != j && x.key() == y.key() && y.covers(x))
            );
        }
    }
}
