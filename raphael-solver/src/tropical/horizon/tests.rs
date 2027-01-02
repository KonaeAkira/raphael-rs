use super::*;
use crate::SolverSettings;
use crate::tropical::{
    ProgressReporter, contour,
    layer::{QueuedLayer, pruned},
};
use crate::{AtomicFlag, tropical::tests::settings};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::{ActionMask, Settings};

// Enumerate the actual solver language without memoization, dominance or bounds.
type Score = (u8, u16, Reverse<u16>);
fn enumerate(
    s: SolverSettings,
    state: SimulationState,
    steps: u8,
    duration: u16,
    best: &mut Option<Score>,
) {
    if state.is_final(&s.simulator_settings) {
        let score = (steps, duration, Reverse(state.quality));
        if state.progress >= s.max_progress()
            && state.quality >= s.max_quality()
            && best.is_none_or(|x| score < x)
        {
            *best = Some(score);
        }
        return;
    }
    if steps >= 5 || best.is_some_and(|(n, _, _)| steps >= n) {
        return;
    }
    for a in FULL_SEARCH_ACTIONS {
        if steps + a.steps() <= 5
            && let Ok(child) = use_action_combo(&s, state, a)
        {
            enumerate(
                s,
                child,
                steps + a.steps(),
                duration + u16::from(a.duration()),
                best,
            );
        }
    }
}

#[test]
fn early_pruning_preserves_each_pending_frontier() {
    let s = settings(&[Action::BasicSynthesis]);
    let mut pending = Pending::new(&MemoryBudget::unlimited());
    // The layer of depth 3 is taken, so the next one has depth 4.
    (0..=3).for_each(|_| drop(pending.advance()));
    let mut late: [Vec<Label>; 3] = Default::default();
    let actions = [
        ActionCombo::Single(Action::BasicTouch),
        ActionCombo::StandardTouch,
        ActionCombo::AdvancedTouch,
    ];
    for ((d, action), late) in (4u8..).zip(actions).zip(&mut late) {
        let make = |cp, quality, slow_steps| Label {
            state: SimulationState {
                cp,
                quality,
                ..SimulationState::new(&s.simulator_settings)
            },
            slow_steps,
            parent: 0,
            action: Some(action),
        };
        *late = vec![make(9, 4, 0), make(10, 4, 0), make(8, 7, d), make(10, 4, 0)];
        for &label in &*late {
            assert!(pending.push(label).is_ok());
        }
    }
    pending.prune(WasteNotRule::MoreIsBetter).unwrap();
    for (d, late) in (4u16..).zip(late) {
        let (depth, layer) = pending.advance().into_depth_and_layer();
        assert_eq!((depth, layer.count()), (d, 2));
        let early: Vec<Label> = layer
            .prune(WasteNotRule::MoreIsBetter, PART)
            .unwrap()
            .into_groups()
            .iter()
            .flatten()
            .flatten()
            .copied()
            .collect();
        // A new prefix dominates both an earlier survivor and its discards.
        let mut x = late[0];
        x.state.cp = 11;
        x.state.quality = 5;
        let [early, late] = [early, late]
            .map(|labels| pruned([labels, vec![x]].concat(), WasteNotRule::MoreIsBetter));
        let keys = |a: &[Label]| {
            a.iter()
                .map(|v| (v.key(), v.state.cp, v.state.quality, v.slow_steps))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&early), keys(&late));
        assert_eq!(early.len(), 2);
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
                check_enumeration(&Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap());
            }
        }
    }
}

#[test]
fn a_required_quality_out_of_reach_has_no_solution() {
    // The durability allows four actions, and each touch adds at most 200 quality.
    let mut s = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (500, 40);
    (sim.base_progress, sim.base_quality) = (100, 100);
    let stop = AtomicFlag::new();
    // First only the quality is out of reach. Then the craft cannot finish, so there is no
    // solution even with a cap of zero, which every macro that finishes reaches.
    for (progress, quality, strict, solvable) in [
        (200, 1000, false, true),
        (200, 1000, true, false),
        (6000, 0, false, false),
        (6000, 0, true, false),
    ] {
        s.simulator_settings.max_progress = progress;
        s.simulator_settings.max_quality = quality;
        s.allow_non_max_quality_solutions = !strict;
        let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let mut stats = Statistics::default();
        let settings = HorizonSettings::new(query.settings());
        let requirement = Requirement::select(&s.simulator_settings);
        let bound = StepBound::without_contour(settings, requirement, &stop, &mut stats);
        assert!(matches!(bound, Err(BoundError::CapExcluded(_))));
        match shortest_at_full_quality(&query, &mut stats) {
            Ok(HorizonResult::Handoff) => assert!(solvable),
            Err(SolverException::NoSolution) => assert!(!solvable),
            _ => panic!("no macro reaches the cap"),
        }
    }
}

#[test]
fn an_exclusion_for_a_lowered_budget_is_not_an_answer() {
    // 150 uses of Basic Synthesis finish the craft, but the lowered durability allows fewer.
    // Without Groundwork, no length that Horizon tries has enough progress even for free, so
    // `StepBound::build` would stop before `BuffClasses` checks the cap.
    let mut s = settings(&[Action::BasicSynthesis, Action::Groundwork]);
    s.allow_non_max_quality_solutions = false;
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (0, 2000);
    (sim.base_progress, sim.max_progress) = (100, 18_000);
    sim.max_quality = 0;
    let stop = AtomicFlag::new();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = shortest_at_full_quality(&query, &mut Statistics::default());
    assert!(matches!(result, Ok(HorizonResult::Handoff)));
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
    enumerate(**s, SimulationState::new(sim), 0, 0, &mut best);
    let mut stats = Statistics::default();
    let HorizonResult::Solved(candidate) = shortest_at_full_quality(query, &mut stats).unwrap()
    else {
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
    for (most_slow, losses) in [0, 1, 8, MAX_HORIZON]
        .into_iter()
        .flat_map(|most_slow| [1, 13].map(|losses| (most_slow, losses)))
    {
        let mut labels: Vec<_> = (0..341usize)
            .map(|i| {
                let mut state = SimulationState::new(&sim);
                state.progress = (i % 3) as u16;
                state.durability = 5 + (i % 2) as u16;
                state.cp = ((i * 11) % 49) as u16;
                state.quality = if i % 67 == 0 {
                    u16::MAX
                } else {
                    ((i * 37) % 79) as u16
                };
                state.unreliable_quality = ((i * 5) % losses).saturating_sub(6) as u16;
                Label {
                    state,
                    slow_steps: (i % (usize::from(most_slow) + 1)) as u8,
                    action: None,
                    parent: i as u32,
                }
            })
            .collect();
        labels.extend_from_within(..79);
        let copies = labels.len();
        labels.extend_from_within(..79);
        for label in &mut labels[copies..] {
            label.state.unreliable_quality += 1;
        }
        let all = labels.clone();
        let labels = pruned(labels, WasteNotRule::MoreIsBetter);
        assert!(labels.is_sorted_by_key(|x| (
            x.key(),
            Reverse(x.state.cp),
            x.slow_steps,
            Reverse(x.state.quality),
            Reverse(x.state.unreliable_quality),
        )));
        for x in all {
            assert!(
                labels
                    .iter()
                    .any(|y| y.covers(&x, WasteNotRule::MoreIsBetter))
            );
        }
        for (i, x) in labels.iter().enumerate() {
            assert!(
                !labels
                    .iter()
                    .enumerate()
                    .any(|(j, y)| i != j && x.key() == y.key() && y.term().covers(x.term()))
            );
        }
    }
}

fn random_settings(rng: &mut StdRng) -> Settings {
    let mut allowed_actions = ActionMask::all();
    for _ in 0..rng.random_range(0..6) {
        let removed = [
            Action::BasicTouch,
            Action::CarefulSynthesis,
            Action::PrudentTouch,
            Action::PrudentSynthesis,
            Action::Innovation,
            Action::QuickInnovation,
        ];
        allowed_actions = allowed_actions.remove(*removed.choose(rng).unwrap());
    }
    let job_level = *[10, 50, 66, 82, 88, 96, 100, 100].choose(rng).unwrap();
    Settings {
        max_cp: 500,
        max_durability: *[35, 40, 80].choose(rng).unwrap(),
        max_progress: rng.random_range(100..6000),
        max_quality: 5000,
        base_progress: rng.random_range(1..300),
        base_quality: rng.random_range(1..300),
        job_level,
        allowed_actions,
        adversarial: rng.random(),
        backload_progress: rng.random(),
        stellar_steady_hand_charges: if job_level < 96 { 0 } else { 2 },
    }
}

/// If this holds for two labels then it still holds after any action, or after an action that
/// replaces a prudent one. It is `Label::covers`, but it also allows Expedience for only the better
/// label if the worse one has no Steady Hand. The worse label cannot use Expedience then, and the
/// better one loses it before the next Steady Hand.
#[test]
fn a_label_still_covers_after_each_action() {
    let label = |state| Label {
        state,
        slow_steps: 0,
        parent: 0,
        action: None,
    };
    let covers = |mut better: SimulationState, worse: SimulationState, rule| {
        if worse.effects.stellar_steady_hand() == 0 {
            (better.effects).set_expedience(worse.effects.expedience());
        }
        label(better).covers(&label(worse), rule)
    };
    let mut rng = StdRng::seed_from_u64(0);
    let (mut replaced, mut finished, mut expedience) = (0, 0, 0);
    let mut checked = [0, 0];
    for _ in 0..1_000_000 {
        let sim = random_settings(&mut rng);
        let settings = SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: false,
        };
        let rule = WasteNotRule::new(&sim);
        let mut better = SimulationState::new(&sim);
        for _ in 0..rng.random_range(0..10) {
            let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
            if let Ok(child) = use_action_combo(&settings, better, action)
                && !child.is_final(&sim)
            {
                better = child;
            }
        }
        better.cp = rng.random_range(0..=sim.max_cp);
        better.durability = rng.random_range(1..=sim.max_durability);
        let mut worse = better;
        worse.durability = rng.random_range(1..=better.durability);
        if rng.random() {
            worse.cp = rng.random_range(0..=better.cp);
            worse.quality = rng.random_range(0..=better.quality);
            if sim.adversarial {
                worse.unreliable_quality = rng.random_range(0..=500);
            }
        }
        let e = better.effects;
        worse.effects = e
            .with_manipulation(rng.random_range(0..=e.manipulation()))
            .with_waste_not(rng.random_range(0..=e.waste_not()))
            .with_great_strides(rng.random_range(0..=e.great_strides()))
            .with_innovation(rng.random_range(0..=e.innovation()))
            .with_stellar_steady_hand(rng.random_range(0..=e.stellar_steady_hand()));
        if worse.effects.stellar_steady_hand() == 0 {
            worse.effects.set_expedience(false);
        }
        if !covers(better, worse, rule) {
            continue;
        }
        expedience += usize::from(better.effects.expedience() != worse.effects.expedience());
        for action in FULL_SEARCH_ACTIONS {
            let Ok(worse) = use_action_combo(&settings, worse, action) else {
                continue;
            };
            let same = use_action_combo(&settings, better, action).map(|state| (state, action));
            let (better, used) = same.unwrap_or_else(|_| {
                replaced += 1;
                let other = ActionCombo::Single(match action {
                    ActionCombo::Single(Action::PrudentTouch) => Action::BasicTouch,
                    ActionCombo::Single(Action::PrudentSynthesis) => Action::CarefulSynthesis,
                    _ => panic!("{action:?} {better:?} {worse:?}"),
                });
                (use_action_combo(&settings, better, other).unwrap(), other)
            });
            assert!(used.slow_steps() <= action.slow_steps() && used.steps() == action.steps());
            checked[usize::from(rule == WasteNotRule::Equal)] += 1;
            if worse.progress >= sim.max_progress {
                finished += 1;
                assert!(better.progress >= sim.max_progress && better.quality >= worse.quality);
            } else if !worse.is_final(&sim) {
                assert!(!better.is_final(&sim));
                assert!(
                    covers(better, worse, rule),
                    "{action:?} {better:?} {worse:?}"
                );
            }
        }
    }
    assert!(checked.iter().all(|&count| count > 0));
    assert!(replaced > 0 && finished > 0 && expedience > 0);
}

#[test]
fn prune_returns_an_error_if_it_gets_no_memory() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let label = Label {
        state: SimulationState::new(&sim),
        slow_steps: 0,
        action: None,
        parent: 0,
    };
    let mut pending = Pending::new(&MemoryBudget::unlimited());
    for _ in 0..2 {
        assert!(pending.push(label).is_ok());
    }
    pending.drop_index();
    let pruned = pending.prune(WasteNotRule::MoreIsBetter);
    assert_eq!(pruned, Err(OutOfMemory));
}

/// Another order of the same actions can leave more turns.
#[test]
fn prune_removes_a_label_with_shorter_timers() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let label = |cp, great_strides, veneration| {
        let mut state = SimulationState::new(&sim);
        state.cp = cp;
        state.effects = (state.effects)
            .with_great_strides(great_strides)
            .with_veneration(veneration);
        Label {
            state,
            slow_steps: 0,
            action: None,
            parent: 0,
        }
    };
    let kept = |labels: [Label; 2]| pruned(labels.to_vec(), WasteNotRule::MoreIsBetter).len();
    assert_eq!(kept([label(10, 3, 1), label(10, 2, 1)]), 1);
    assert_eq!(kept([label(10, 3, 1), label(10, 3, 2)]), 2);
    assert_eq!(kept([label(10, 3, 1), label(11, 2, 1)]), 2);

    // `remove_shorter_timers` needs the most memory for each label when its hash table has just
    // doubled. No other label covers one of these, because those with more CP have less quality.
    for count in [29, 57, 113, 225, 449] {
        let mut labels: Vec<_> = (0..count).map(|cp| label(cp, 3, 1)).collect();
        for label in &mut labels {
            label.state.quality = count - label.state.cp;
        }
        let mut shorter = labels[0];
        shorter.state.effects.set_great_strides(2);
        labels[1] = shorter;
        let kept = pruned(labels, WasteNotRule::MoreIsBetter);
        assert_eq!(kept.len(), usize::from(count) - 1);
    }
}

#[test]
fn prune_removes_exactly_the_covered_labels() {
    let mut rng = StdRng::seed_from_u64(0);
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let (mut other_cp, mut shorter, mut chains) = (0, 0, 0);
    for round in 0..2_000 {
        let rule = [WasteNotRule::MoreIsBetter, WasteNotRule::Equal][round % 2];
        let mut labels: Vec<Label> = Vec::new();
        for parent in 0..100 {
            let mut state = SimulationState::new(&sim);
            state.cp = rng.random_range(1..3);
            state.durability = rng.random_range(1..4);
            state.effects = (state.effects)
                .with_inner_quiet(rng.random_range(0..2))
                .with_manipulation(rng.random_range(0..3))
                .with_waste_not(rng.random_range(0..3))
                .with_innovation(rng.random_range(0..2))
                .with_great_strides(rng.random_range(0..2))
                .with_quick_innovation_available(rng.random());
            let slow_steps = rng.random_range(0..2);
            if (labels.iter()).all(|x| (x.state, x.slow_steps) != (state, slow_steps)) {
                labels.push(Label {
                    state,
                    slow_steps,
                    action: None,
                    parent,
                });
            }
        }
        let uncovered = |labels: &[Label], compared: &dyn Fn(&Label, &Label) -> bool| {
            let covered = |x: &Label| {
                let others = labels.iter().filter(|y| y.parent != x.parent);
                others
                    .filter(|y| compared(y, x) && y.covers(x, rule))
                    .count()
            };
            let (kept, removed): (Vec<_>, Vec<_>) = labels.iter().partition(|x| covered(x) == 0);
            let twice = removed.iter().filter(|x| covered(x) > 1).count();
            (kept, removed.len(), twice)
        };
        let (expected, removed, _) = uncovered(&labels, &|y, x| {
            y.state.effects == x.state.effects && y.state.durability == x.state.durability
        });
        other_cp += removed;
        let (expected, removed, twice) = uncovered(&expected, &|y, x| y.term() == x.term());
        shorter += removed;
        chains += twice;
        let parents = |labels: &[Label]| {
            let mut parents: Vec<_> = labels.iter().map(|label| label.parent).collect();
            parents.sort_unstable();
            parents
        };
        assert_eq!(parents(&pruned(labels, rule)), parents(&expected));
    }
    assert!(other_cp > 0 && shorter > 0 && chains > 0);
}

#[test]
fn prune_keeps_a_label_with_more_unreliable_quality() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    let labels = [(20, 0), (10, 5)].map(|(cp, unreliable_quality)| {
        let mut state = SimulationState::new(&sim);
        state.cp = cp;
        state.quality = 10;
        state.unreliable_quality = unreliable_quality;
        Label {
            state,
            slow_steps: 0,
            action: None,
            parent: 0,
        }
    });
    assert_eq!(pruned(labels.to_vec(), WasteNotRule::MoreIsBetter).len(), 2);
}

#[test]
fn parts_keep_the_labels_that_one_prune_keeps() {
    let sim = settings(&[Action::BasicSynthesis]).simulator_settings;
    // The first count fits in one part. The second needs several.
    for count in [1000, 4 * PART as u32] {
        let mut labels = Vec::new();
        for i in 0..count {
            let mut state = SimulationState::new(&sim);
            state.progress = (i % 977) as u16;
            state.effects.set_inner_quiet((i % 11) as u8);
            state.cp = (i.wrapping_mul(2_654_435_761) >> 20) as u16;
            state.quality = (i.wrapping_mul(1_640_531_527) >> 20) as u16;
            let label = Label {
                state,
                slow_steps: (i % 7) as u8,
                parent: i,
                action: None,
            };
            labels.push(label);
        }
        let (_, layer) = QueuedLayer::new(10, labels.iter().copied()).into_depth_and_layer();
        assert_eq!(layer.count(), labels.len());
        let whole = pruned(labels, WasteNotRule::MoreIsBetter);
        let parts = layer.prune(WasteNotRule::MoreIsBetter, PART).unwrap();
        let parts = into_parts(parts, &MemoryBudget::unlimited()).unwrap();
        assert_eq!(parts.len() == 1, count == 1000);
        assert!(parts.iter().all(|part| part.len() <= PART));
        let sorted = |labels: &[Label]| {
            let mut parents: Vec<_> = labels.iter().map(|label| label.parent).collect();
            parents.sort_unstable();
            parents
        };
        let joined: Vec<Label> = parts.iter().flatten().copied().collect();
        assert_eq!(sorted(&joined), sorted(&whole));
    }
}

#[test]
fn expansion_matches_the_simulator() {
    let mut rng = StdRng::seed_from_u64(0);
    for (requirement, max_progress, max_quality, adversarial) in [
        (Requirement::Progress, 2000, 5000, false),
        (Requirement::Quality, 6000, 1500, false),
        (Requirement::Progress, 2000, 5000, true),
        (Requirement::Quality, 6000, 1500, true),
    ] {
        let sim = Settings {
            max_cp: 400,
            max_durability: 40,
            max_progress,
            max_quality,
            base_progress: 200,
            base_quality: 200,
            job_level: 100,
            allowed_actions: ActionMask::all(),
            adversarial,
            backload_progress: false,
            stellar_steady_hand_charges: 0,
        };
        let settings = SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: false,
        };
        let stop = AtomicFlag::new();
        let settings = HorizonSettings::new(CraftSettings::new(settings).unwrap());
        let mut stats = Statistics::default();
        let mut bound =
            StepBound::without_contour(settings, requirement, &stop, &mut stats).unwrap();
        let mut layers = bound
            .prepare(11.try_into().unwrap(), &stop, &mut stats)
            .unwrap();
        let (mut kept, mut finished, mut possible, mut fewer) = (0, 0, 0, 0);
        for remaining in (1..=11u8).rev() {
            let bound = layers.next_layer(0).unwrap();
            for _ in 0..20 {
                let mut labels = Vec::new();
                for _ in 0..3 {
                    let mut state = SimulationState::new(&sim);
                    for _ in 0..rng.random_range(0..12) {
                        let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
                        if let Ok(child) = use_action_combo(&settings, state, action)
                            && !child.is_final(&sim)
                        {
                            state = child;
                        }
                    }
                    labels.extend((0..rng.random_range(1..=CHUNK / 3)).map(|_| Label {
                        state: SimulationState {
                            cp: rng.random_range(0..=sim.max_cp),
                            durability: rng.random_range(1..=sim.max_durability),
                            progress: rng.random_range(0..max_progress),
                            quality: rng.random_range(0..=max_quality * 5 / 4),
                            unreliable_quality: if adversarial && rng.random() {
                                rng.random_range(0..500)
                            } else {
                                0
                            },
                            ..state
                        },
                        slow_steps: 3,
                        parent: 0,
                        action: None,
                    }));
                }
                let checks = Checks {
                    settings,
                    bound,
                    quality_bound: None,
                    durability: None,
                };
                let mut expected = Vec::new();
                for (i, label) in labels.iter().enumerate() {
                    for action in FULL_SEARCH_ACTIONS {
                        let Some(after) = bound.after(action.steps().try_into().unwrap()) else {
                            continue;
                        };
                        let is_last = action.steps() == remaining;
                        assert_eq!(matches!(after, Child::Last), is_last);
                        let Ok(state) = use_action_combo(&settings, label.state, action) else {
                            continue;
                        };
                        let allowed = match after {
                            Child::Last => {
                                state.progress >= max_progress && state.quality >= max_quality
                            }
                            Child::Unfinished(_) if state.is_final(&sim) => false,
                            Child::Unfinished(bound) => bound.allows(state),
                        };
                        if allowed {
                            finished += usize::from(is_last);
                            let slow_steps = label.slow_steps + action.slow_steps();
                            expected.push((state, slow_steps, i as u32, action));
                        }
                    }
                }
                let allowed = |steps_fewer: u8| {
                    let allows = |label: &&Label| {
                        matches!(bound.after(steps_fewer.try_into().unwrap()),
                            Some(Child::Unfinished(bound)) if bound.allows(label.state))
                    };
                    labels.iter().filter(allows).count()
                };
                let counts = checks.count(&labels);
                assert_eq!(counts.expanded, labels.len());
                assert_eq!([counts.one_fewer, counts.two_fewer], [1, 2].map(allowed));
                fewer += usize::from(counts.two_fewer < counts.one_fewer);
                let mut trace = Trace::new(&MemoryBudget::unlimited());
                let recorded = trace.record(&labels, Label::entry).unwrap();
                let result: Vec<_> = (checks.expand(&recorded).unwrap().iter())
                    .map(|v| (v.state, v.slow_steps, v.parent, v.action.unwrap()))
                    .collect();
                assert_eq!(result, expected, "{requirement:?}, {remaining} steps left");
                kept += result.len();
                possible += labels.len() * FULL_SEARCH_ACTIONS.len();
            }
        }
        assert!(finished > 50, "{finished} finished");
        assert!(fewer > 20, "{fewer}");
        assert!(
            kept > possible / 20 && kept < possible / 2,
            "{kept} of {possible}"
        );
    }
}

/// A craft that needs exactly the progress and quality of a random macro, and the macro.
pub(super) fn random_craft(rng: &mut StdRng, actions: usize) -> (SolverSettings, Vec<ActionCombo>) {
    let mut s = settings(&[]);
    let sim = &mut s.simulator_settings;
    sim.allowed_actions = ActionMask::regular();
    sim.max_cp = 300;
    sim.max_durability = 40;
    loop {
        let sim = &mut s.simulator_settings;
        (sim.max_progress, sim.max_quality) = (u16::MAX, u16::MAX);
        let mut state = SimulationState::new(sim);
        let mut taken = Vec::new();
        // Few draws are enough unless the macro has run out of CP and durability.
        for _ in 0..50 * actions {
            if taken.len() == actions {
                break;
            }
            let &action = FULL_SEARCH_ACTIONS.choose(rng).unwrap();
            let last = taken.len() + 1 == actions;
            if let Ok(child) = use_action_combo(&s, state, action)
                && (last || child.durability > 0)
                && (!last || (action.steps() == 1 && child.progress > state.progress))
            {
                taken.push(action);
                state = child;
            }
        }
        if taken.len() == actions && state.quality > 0 {
            let sim = &mut s.simulator_settings;
            (sim.max_progress, sim.max_quality) = (state.progress, state.quality);
            return (s, taken);
        }
    }
}

#[test]
fn the_quality_bound_is_due_once_the_search_has_cost_as_much() {
    let mut s = settings(&[]);
    s.simulator_settings.allowed_actions = ActionMask::regular();
    s.simulator_settings.max_cp = 200;
    let stop = AtomicFlag::new();
    let mut stats = Statistics::default();
    let horizon = HorizonSettings::new(CraftSettings::new(s).unwrap());
    let mut bound =
        StepBound::without_contour(horizon, Requirement::Quality, &stop, &mut stats).unwrap();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let TableCost::Fill(Updates(work)) = query.quality_bound_cost().unwrap() else {
        panic!("a table should fit")
    };
    let enough = work.div_ceil(UPDATES_PER_LABEL) as usize;
    assert!(enough > 1);
    let mut is_due = |bound: &mut StepBound, expanded_labels| {
        let mut layers = bound
            .prepare(5.try_into().unwrap(), &stop, &mut stats)
            .unwrap();
        let layer = layers.next_layer(0).unwrap();
        let stats = Statistics {
            expanded_labels,
            ..Statistics::default()
        };
        let work = search_work(&stats).saturating_add(layer.chosen_work());
        quality_bound_is_due(&query, layer.layer_size(), work).unwrap()
    };
    assert!(!is_due(&mut bound, enough - 1));
    assert!(is_due(&mut bound, enough));
    // The tables that `choose_prices` adds count too. The best prices for a longer length are not
    // those that `build` chose.
    let length = (bound.candidate_lengths.start() + 4).try_into().unwrap();
    bound
        .choose_prices(length, Updates(u64::MAX), &stop, &mut Statistics::default())
        .unwrap();
    assert!(is_due(&mut bound, enough - 1));
}

/// The cap is out of reach, and a table of Contour's bound with columns of either width shows it. So
/// the search ends as soon as it builds the table.
fn cap_out_of_reach() -> SolverSettings {
    let mut s = settings(&[
        Action::CarefulSynthesis,
        Action::Groundwork,
        Action::BasicTouch,
        Action::PreparatoryTouch,
        Action::Innovation,
        Action::Veneration,
    ]);
    let sim = &mut s.simulator_settings;
    (sim.max_cp, sim.max_durability) = (150, 80);
    (sim.base_progress, sim.max_progress) = (100, 900);
    (sim.base_quality, sim.max_quality) = (100, 1300);
    s
}

#[test]
fn an_expensive_length_builds_the_quality_bound_first_unless_its_columns_are_wide() {
    let s = cap_out_of_reach();
    let stop = AtomicFlag::new();
    let query = || Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let switches = |query: Query<'_>, expanded| {
        let mut stats = Statistics::default();
        let settings = HorizonSettings::new(query.settings());
        let requirement = Requirement::select(&s.simulator_settings);
        let mut solver = HorizonSolver {
            query: &query,
            settings,
            bound: StepBound::without_contour(settings, requirement, &stop, &mut stats).unwrap(),
            timing: BoundTiming::BeforeLength,
            durability_graph: None,
            durability: OnceCell::new(),
        };
        let previous = LabelCounts {
            expanded,
            one_fewer: expanded / 10,
            two_fewer: expanded / 100,
        };
        assert!(!previous.stalled());
        let first = NonZeroU8::new(*solver.bound.candidate_lengths.start()).unwrap();
        let switch = solver.should_switch_to_contour(first, Some(previous), &mut stats);
        // The cap is out of reach, so the search ends if and only if the bound was built.
        let switch = switch.unwrap();
        assert_eq!(query.cached_quality_bound().is_some(), switch);
        switch
    };
    assert!(!switches(query(), 100));
    assert!(switches(query(), 1000));
    assert!(!switches(query().with_wide_columns(), 1000));
}

#[test]
fn the_first_tables_stop_once_they_cost_as_much_as_the_quality_bound() {
    let mut s = cap_out_of_reach();
    let stop = AtomicFlag::new();
    let [lenient, strict] = [true, false].map(|allow_lower_quality| {
        s.allow_non_max_quality_solutions = allow_lower_quality;
        let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let query = query.with_wide_columns();
        let mut stats = Statistics::default();
        let result = shortest_at_full_quality(&query, &mut stats);
        assert!(matches!(result, Ok(HorizonResult::Handoff)));
        stats
    });
    // All of the first tables together cost more than the quality bound, which ends the search
    // before it starts.
    assert_eq!(lenient.expanded_labels, 0);
    // If the cap is required then Contour may never need the bound.
    assert!(strict.expanded_labels > 0);
    assert!(lenient.bound_values < strict.bound_values);
}

#[test]
fn horizon_continues_if_the_quality_bound_allows_the_cap() {
    let mut s = settings(&[]);
    let sim = &mut s.simulator_settings;
    sim.allowed_actions = ActionMask::regular();
    (sim.max_cp, sim.max_durability) = (200, 80);
    (sim.base_progress, sim.max_progress) = (100, 1500);
    (sim.base_quality, sim.max_quality) = (100, 1500);
    let stop = AtomicFlag::new();
    let [lenient, strict] = [true, false].map(|allow_lower_quality| {
        s.allow_non_max_quality_solutions = allow_lower_quality;
        let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let mut stats = Statistics::default();
        let result = shortest_at_full_quality(&query, &mut stats).unwrap();
        let HorizonResult::Solved(candidate) = result else {
            panic!("Horizon should reach the cap");
        };
        let bound = query.cached_quality_bound();
        assert!(bound.is_some_and(|bound| bound.has_table() && bound.root_may_reach_cap()));
        candidate.score
    });
    assert_eq!(lenient, strict);
}

#[test]
fn a_length_stalls_if_the_growth_slows() {
    let stalled = |two, one, expanded| {
        LabelCounts {
            expanded,
            one_fewer: one,
            two_fewer: two,
        }
        .stalled()
    };
    assert!(!stalled(0, 0, 1) && !stalled(10, 30, 90) && !stalled(10, 30, 51));
    assert!(stalled(10, 30, 50) && stalled(30, 30, 30));
}

#[test]
fn the_forecast_continues_the_growth_up_to_the_number_of_actions() {
    let forecast = |one_fewer, expanded| {
        LabelCounts {
            expanded,
            one_fewer,
            two_fewer: 0,
        }
        .forecast()
    };
    assert_eq!((forecast(2, 4), forecast(0, 3)), (8, 9));
    assert_eq!(forecast(1, 100), 100 * FULL_SEARCH_ACTIONS.len() as u64);
}

#[test]
fn a_solution_makes_the_quality_bound_unnecessary() {
    // More than 8 labels wait when the search finds the first solution.
    let mut s = settings(&[
        Action::BasicSynthesis,
        Action::CarefulSynthesis,
        Action::PrudentSynthesis,
        Action::BasicTouch,
        Action::PrudentTouch,
        Action::PreparatoryTouch,
        Action::Reflect,
        Action::HeartAndSoul,
        Action::IntensiveSynthesis,
    ]);
    s.simulator_settings.base_progress = 100;
    s.simulator_settings.max_progress = 240;
    s.simulator_settings.max_quality = 100;
    let stop = AtomicFlag::new();
    let query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
    let result = shortest_at_full_quality(&query, &mut Statistics::default());
    assert!(matches!(result, Ok(HorizonResult::Solved(_))));
    assert!(query.cached_quality_bound().is_none());
}

#[test]
fn horizon_and_contour_agree_on_random_crafts() {
    let mut rng = StdRng::seed_from_u64(0);
    let stop = AtomicFlag::new();
    let mut solved = 0;
    for _ in 0..12 {
        let (s, _) = random_craft(&mut rng, 7);
        let mut stats = Statistics::default();
        let mut query = Query::new(s, &stop, ProgressReporter::new(&|_| {})).unwrap();
        let result = shortest_at_full_quality(&query, &mut stats).unwrap();
        let HorizonResult::Solved(horizon) = result else {
            continue;
        };
        let contour = contour::best_at_any_length(&mut query, &mut stats).unwrap();
        let score = |x: &Candidate| (x.score.quality, x.score.steps, x.score.duration);
        assert_eq!(score(&horizon), score(&contour), "{s:?}");
        solved += 1;
    }
    assert!(solved > 6, "{solved} solved");
}
