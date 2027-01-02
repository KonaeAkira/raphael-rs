use super::{
    super::{ActionCombo, LabelFields},
    *,
};
use crate::tropical::{
    layer::{PendingLabel, pruned},
    tests::settings,
};
use rand::{Rng, SeedableRng};
use raphael_sim::{Action, SimulationState};

impl SortedLabels {
    /// Sort `labels` and remove the dominated ones.
    pub(in crate::tropical::contour) fn new(labels: Vec<Label>, root_bound: RootBound) -> Self {
        Self::from_sorted(pruned(labels, root_bound))
    }

    fn from_sorted(labels: Vec<Label>) -> Self {
        let memory = MemoryBudget::unlimited();
        let mut groups: [Vec<Label>; GROUPS] = Default::default();
        for label in labels {
            groups[label.key().0.group()].push(label);
        }
        Self {
            groups: groups.map(|group| memory.collect(group.into_iter()).unwrap()),
        }
    }

    fn joined(&self) -> Vec<Label> {
        self.groups.iter().flatten().copied().collect()
    }
}

impl SearchQueue {
    /// Let several labels wait at depth 0.
    pub(in crate::tropical::contour) fn with_waiting(
        labels: Vec<Label>,
        root_bound: RootBound,
    ) -> Self {
        Self {
            waiting: vec![SortedLabels::new(labels, root_bound)],
            expanded: Expanded::default(),
            memory: MemoryBudget::unlimited(),
        }
    }
}

#[test]
fn a_queued_label_waits_for_its_depth() {
    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    for (steps, action) in [
        (1, ActionCombo::Single(Action::BasicTouch)),
        (2, ActionCombo::StandardTouch),
        (3, ActionCombo::AdvancedTouch),
    ] {
        let mut pending = Pending::new(&MemoryBudget::unlimited());
        let label = Label::from(LabelFields {
            state,
            duration: 3,
            upper: 0,
            parent: 0,
            action: Some(action),
        });
        assert!(pending.push(label).is_ok());
        for step in 1..=steps {
            assert!(pending.waiting());
            // Pruning keeps the depths of empty layers.
            pending.prune(RootBound::without_table(0)).unwrap();
            assert_eq!(pending.next_depth(), step - 1);
            let (depth, layer) = pending.advance().into_depth_and_layer();
            assert_eq!(depth, step - 1);
            assert_eq!(layer.count(), usize::from(step == steps));
        }
        assert!(!pending.waiting());
    }
}

#[test]
fn groups_give_the_same_sources_as_one_sort() {
    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = ActionCombo::Single(Action::BasicTouch);
    let root_bound = RootBound::without_table(1000);
    let parents = |labels: &[Label]| {
        let mut parents: Vec<u32> = labels.iter().map(|label| label.parent).collect();
        parents.sort_unstable();
        parents
    };
    // `Layer` uses several threads only for the second count.
    for count in [2_000_u32, 100_000] {
        let mut labels = Vec::new();
        for i in 0..count {
            let mut state = start;
            state.effects.set_inner_quiet((i % 11) as u8);
            state.effects.set_waste_not((i / 11 % 9) as u8);
            state.progress = (i * 7 % 5) as u16;
            state.quality = (i * 7919 % 997) as u16;
            state.cp = (i.wrapping_mul(104_729) % 101) as u16;
            let label = Label::from(LabelFields {
                state,
                duration: 3,
                upper: (i % 7) as u16,
                parent: i,
                action: Some(action),
            });
            labels.push(label);
        }
        let score_to_beat = ScoreToBeat::new(None, 4, 1000);
        let queued = QueuedLayer::new(1, labels.iter().copied());
        let sources = into_sources(
            queued,
            SortedLabels::default(),
            score_to_beat,
            root_bound,
            &Expanded::default(),
        )
        .unwrap()
        .joined();
        assert!(sources.is_sorted_by_key(Label::key));
        labels.retain(|label| label.upper >= 4);
        let eligible = labels.len();
        let expected = pruned(labels, root_bound);
        // The larger layer has more labels with each key.
        let most = if count == 2_000 {
            eligible
        } else {
            eligible / 2
        };
        assert!(sources.len() < most);
        assert_eq!(parents(&sources), parents(&expected));
    }
}

#[test]
fn ties_are_split_in_the_order_of_their_keys() {
    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let labels = (0..200).map(|i| {
        let mut state = start;
        state.effects.set_inner_quiet((i % 10) as u8);
        state.effects.set_waste_not((i / 10 % 4) as u8);
        state.progress = (i / 40) as u16;
        Label::from(LabelFields {
            state,
            duration: 3,
            // The first three have a better rank and the last five a worse one.
            upper: 10 + u16::from(i < 3) - u16::from(i >= 195),
            parent: i,
            action: None,
        })
    });
    let labels: Vec<_> = labels.collect();
    let root_bound = RootBound::without_table(1000);
    let memory = MemoryBudget::unlimited();
    let parents = |labels: &[Label]| -> Vec<_> { labels.iter().map(|x| x.parent).collect() };
    let mut sorted = labels.clone();
    sorted.sort_by_key(|label| (Reverse(label.rank()), label.key(), label.durability));
    for width in 1..labels.len() {
        let layer = SortedLabels::new(labels.clone(), root_bound);
        assert!(
            layer
                .groups
                .iter()
                .filter(|group| !group.is_empty())
                .count()
                > 4
        );
        let (best, others) = layer
            .split(NonZeroUsize::new(width).unwrap(), &memory)
            .unwrap();
        for (part, expected) in [(best, &sorted[..width]), (others, &sorted[width..])] {
            let [mut part, mut expected] = [parents(&part.joined()), parents(expected)];
            part.sort_unstable();
            expected.sort_unstable();
            assert_eq!(part, expected, "{width}");
        }
    }
}

#[test]
fn small_and_large_layers_lose_the_labels_that_expanded_labels_dominate() {
    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    // No two labels have the same key.
    let label = |i: u32| {
        let mut state = start;
        state.effects.set_inner_quiet((i % 11) as u8);
        state.progress = (i / 11) as u16;
        Label::from(LabelFields {
            state,
            duration: 3,
            upper: 0,
            parent: i,
            action: None,
        })
    };
    let root_bound = RootBound::without_table(1000);
    let memory = MemoryBudget::unlimited();
    let score_to_beat = ScoreToBeat::new(None, 0, 1000);
    // `into_sources` uses several threads only for the second count.
    for count in [2_000_u32, 100_000] {
        let sources = |depth, part: Option<u32>, expanded: &Expanded| {
            let labels = (0..count)
                .filter(|i| part.is_none_or(|part| i % 4 == part))
                .map(label);
            into_sources(
                QueuedLayer::new(depth, labels),
                SortedLabels::default(),
                score_to_beat,
                root_bound,
                expanded,
            )
            .unwrap()
        };
        let mut expanded = Expanded::default();
        for (depth, part) in [(4, 1), (5, 2), (4, 0)] {
            let row = sources(depth, Some(part), &Expanded::default());
            expanded.add(depth, row, &memory).unwrap();
        }
        let left = sources(5, None, &expanded).joined();
        assert!(left.is_sorted_by_key(Label::key));
        let mut parents: Vec<u32> = left.iter().map(|label| label.parent).collect();
        parents.sort_unstable();
        assert_eq!(
            parents,
            (0..count).filter(|i| i % 4 == 3).collect::<Vec<_>>()
        );
    }
}

#[test]
fn history_removes_exactly_the_labels_that_an_expanded_label_dominates() {
    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let memory = MemoryBudget::unlimited();
    let mut dropped = 0;
    for (root_bound, losses) in [10, 5]
        .map(|root| RootBound::from_root(10, Some(root)).unwrap())
        .into_iter()
        .flat_map(|root_bound| [1, 4].map(|losses| (root_bound, losses)))
    {
        let steps = Steps::Same(root_bound);
        let mut expanded = Expanded::default();
        let mut before: Vec<Label> = Vec::new();
        for _ in 0..4 {
            let mut sources: Vec<Label> = (0..200)
                .map(|_| {
                    let mut state = root;
                    state.progress = rng.random_range(0..8);
                    state.cp = rng.random_range(0..6);
                    state.durability = rng.random_range(0..6);
                    state.quality = rng.random_range(0..6);
                    state.unreliable_quality = rng.random_range(0..losses);
                    Label::from(LabelFields {
                        state,
                        duration: rng.random_range(0..6),
                        upper: 0,
                        parent: 0,
                        action: None,
                    })
                })
                .collect();
            sources.sort_by_key(Label::key);
            let fields = |l: &Label| (l.state(), l.duration);
            let expected: Vec<_> = sources
                .iter()
                .filter(|l| {
                    !before
                        .iter()
                        .any(|a| a.key() == l.key() && a.term(steps).dominates(l.term(steps)))
                })
                .map(fields)
                .collect();
            let total = sources.len();
            let mut sources = memory.collect(sources.into_iter()).unwrap();
            if let Some(row) = expanded.rows.get(3) {
                remove_dominated(Sorted::new(&row.joined()), &mut sources, steps);
            }
            let sources = SortedLabels::from_sorted(sources.to_vec());
            let sources = expanded.add(3, sources, &memory).unwrap();
            let sources = sources.joined();
            assert_eq!(sources.iter().map(fields).collect::<Vec<_>>(), expected);
            dropped += total - sources.len();
            before.extend(&sources);
            assert_eq!(expanded.rows[3].len(), before.len());
            assert!(expanded.rows[3].joined().is_sorted_by_key(Label::key));
        }
        expanded.free_before(3);
        assert_eq!(expanded.rows[3].len(), before.len());
        expanded.free_before(4);
        assert_eq!(expanded.rows[3].len(), 0);
    }
    assert!(dropped > 0);
}

#[test]
fn an_expanded_label_removes_labels_with_one_step_more() {
    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let score_to_beat = ScoreToBeat::new(None, 0, 1000);
    let memory = MemoryBudget::unlimited();
    let sources = |depth, duration, expanded: &Expanded| {
        let label = Label::from(LabelFields {
            state,
            duration,
            upper: 100,
            parent: 0,
            action: None,
        });
        let queued = QueuedLayer::new(depth, [label]);
        into_sources(
            queued,
            SortedLabels::default(),
            score_to_beat,
            RootBound::without_table(100),
            expanded,
        )
        .unwrap()
    };
    let slow = || sources(3, 9, &Expanded::default());
    let mut last = Expanded::default();
    last.add(3, slow(), &memory).unwrap();
    // The row is the same allocation as `last`.
    assert!(last.free_first().is_none());
    let mut row = Expanded::default();
    row.add(3, slow(), &memory).unwrap();
    row.add(9, SortedLabels::default(), &memory).unwrap();
    let mut freed = Expanded::default();
    freed.add(3, slow(), &memory).unwrap();
    // This copies the row, so it is not the same allocation as `last` any more.
    freed.add(3, slow(), &memory).unwrap();
    freed.free_first().unwrap();
    assert!(freed.rows[3].is_empty());
    for expanded in [&last, &row, &freed] {
        for (depth, left) in [(2, 1), (3, 1), (4, 0), (5, 1)] {
            assert_eq!(sources(depth, 6, expanded).len(), left, "{depth}");
        }
    }
    assert_eq!(sources(3, 9, &row).len(), 0);
}

#[test]
fn waiting_labels_give_the_same_sources_as_new_ones() {
    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let memory = MemoryBudget::unlimited();
    let score_to_beat = |floor| ScoreToBeat::new(None, floor, 1000);
    // `into_sources` uses several threads only for the second count.
    for (count, spread, repeats) in [(200, 2, 100), (40_000, 40, 2)] {
        for (root_bound, _) in [10, 5]
            .map(|upper| RootBound::from_root(10, Some(upper)).unwrap())
            .into_iter()
            .flat_map(|root_bound| (0..repeats).map(move |i| (root_bound, i)))
        {
            let mut parent = 0;
            let mut labels = || -> Vec<Label> {
                (0..count)
                    .map(|_| {
                        let mut state = root;
                        state.effects.set_inner_quiet(rng.random_range(0..8));
                        state.progress = rng.random_range(0..spread);
                        state.cp = rng.random_range(0..12);
                        state.durability = rng.random_range(0..6);
                        state.quality = rng.random_range(0..12);
                        state.unreliable_quality = rng.random_range(0..3);
                        parent += 1;
                        Label::from(LabelFields {
                            state,
                            duration: rng.random_range(0..6),
                            upper: rng.random_range(0..10),
                            parent,
                            action: None,
                        })
                    })
                    .collect()
            };
            let sources = |labels: &[Label], waiting, floor, expanded: &Expanded| {
                let queued = QueuedLayer::new(4, labels.iter().copied());
                into_sources(queued, waiting, score_to_beat(floor), root_bound, expanded).unwrap()
            };
            let [shorter, first, last, second] = std::array::from_fn(|_| labels());
            let none = SortedLabels::default;
            let mut expanded = Expanded::default();
            let shorter = SortedLabels::new(shorter, root_bound);
            expanded.add(3, shorter, &memory).unwrap();
            let left = sources(&first, none(), 0, &expanded);
            let width = NonZeroUsize::new(left.len() / 3).unwrap();
            let (waiting, rest) = left.split(width, &memory).unwrap();
            assert_eq!(waiting.len(), width.get());
            let threads = Threads::for_labels(rest.len() + count);
            assert_eq!(threads == Threads::All, count > 200);
            assert!(
                waiting.joined().iter().map(Label::rank).min()
                    >= rest.joined().iter().map(Label::rank).max()
            );
            expanded.add(4, waiting, &memory).unwrap();
            let last = SortedLabels::new(last, root_bound);
            expanded.add(3, last, &memory).unwrap();

            let all = [rest.joined(), second.clone()].concat();
            let expected = sources(&all, none(), 3, &expanded);
            let actual = sources(&second, rest, 3, &expanded);
            assert!(actual.joined().is_sorted_by_key(Label::key));
            let states = |labels: &SortedLabels| {
                let mut states: Vec<_> = (labels.joined().iter())
                    .map(|label| (label.key(), label.term(Steps::Same(root_bound))))
                    .map(|(key, term)| (key, term.coefficient, term.powers))
                    .collect();
                states.sort_unstable();
                states
            };
            assert!(!expected.is_empty() && expected.len() < all.len());
            assert_eq!(states(&actual), states(&expected));
        }
    }
}

#[test]
fn the_choice_of_the_best_labels_ignores_the_order_of_labels_with_one_key() {
    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let labels: Vec<_> = (0..2000)
        .map(|parent| {
            let mut state = root;
            state.progress = rng.random_range(0..20);
            state.cp = rng.random_range(0..3);
            state.durability = rng.random_range(0..6);
            state.quality = rng.random_range(0..3);
            Label::from(LabelFields {
                state,
                duration: 0,
                upper: 5,
                parent,
                action: None,
            })
        })
        .collect();
    let sorted = SortedLabels::new(labels, RootBound::without_table(10)).joined();
    let mut reversed: Vec<_> = sorted.iter().rev().copied().collect();
    reversed.sort_by_key(Label::key);
    let memory = MemoryBudget::unlimited();
    let mut tied = 0;
    for width in (1..sorted.len()).filter_map(NonZeroUsize::new) {
        let split = |labels: &[Label]| {
            let labels = SortedLabels::from_sorted(labels.to_vec());
            let (best, others) = labels.split(width, &memory).unwrap();
            [best, others].map(|labels| {
                let labels = labels.joined();
                assert!(labels.is_sorted_by_key(Label::key));
                let mut ranks: Vec<_> = labels.iter().map(|x| (x.rank(), x.parent)).collect();
                ranks.sort_unstable();
                ranks
            })
        };
        let [best, others] = split(&sorted);
        assert_eq!(best.len(), width.get());
        let (lowest, highest) = (best[0].0, others.last().unwrap().0);
        assert!(lowest >= highest);
        tied += usize::from(lowest == highest);
        assert_eq!([best, others], split(&reversed));
    }
    assert!(tied > 10, "{tied}");
}

#[test]
fn new_labels_are_compared_with_all_expanded_labels_one_step_shorter() {
    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let label = |cp, quality| {
        Label::from(LabelFields {
            state: SimulationState {
                cp,
                quality,
                ..root
            },
            duration: 0,
            upper: 100,
            parent: 0,
            action: None,
        })
    };
    let root_bound = RootBound::without_table(100);
    let mut queue = SearchQueue::with_waiting(vec![label(1, 9), label(5, 1)], root_bound);
    let mut advance = |depth, labels: &[Label], width| {
        let width = NonZeroUsize::new(width).unwrap();
        let sources = queue
            .take_best(
                QueuedLayer::new(depth, labels.iter().copied()),
                width,
                ScoreToBeat::new(None, 0, 100),
                root_bound,
            )
            .unwrap();
        let labels: Vec<_> = (sources.joined().iter())
            .map(|x| (x.cp, x.quality))
            .collect();
        let kept: Vec<_> = (queue.expanded.rows.iter()).map(|row| row.len()).collect();
        (labels, kept)
    };
    assert_eq!(advance(0, &[], 1), (vec![(1, 9)], vec![1]));
    assert_eq!(advance(0, &[], 2), (vec![(5, 1)], vec![2]));
    // The first pass expanded a label that dominates the first of these labels.
    let new = [label(1, 8), label(2, 2)];
    assert_eq!(advance(1, &new, 2), (vec![(2, 2)], vec![0, 1]));
}
