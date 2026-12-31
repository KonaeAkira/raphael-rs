//! Compare the new labels of one group with each other and with older labels.
use std::{collections::TryReserveError, ops::Range};

use tropical_algebra::skyline::{Kept, Skyline};

use super::{Label, Steps, layers::Sorted, quality_bound::Ceiling};
use crate::tropical::{
    layer::{EffectsKey, group_by_effects},
    reversed, sort_key,
};

pub(super) type Key = (EffectsKey, u16);

/// The labels from the first one whose key is not below `key`. It is usually near the start, so
/// look there first.
pub(super) fn skip_below(labels: &[Label], key: Key) -> &[Label] {
    let mut size = 1;
    while size < labels.len() && labels[size - 1].key() < key {
        size *= 2;
    }
    let near = &labels[..size.min(labels.len())];
    &labels[near.partition_point(|a| a.key() < key)..]
}

/// The part of `Sorted` that was not returned yet. The keys that are asked for must increase.
struct Rest<'a>(&'a [Label]);

impl<'a> Rest<'a> {
    fn new(labels: Sorted<'a>) -> Self {
        Self(labels.as_slice())
    }

    fn below(&mut self, key: Key) -> &'a [Label] {
        let rest = skip_below(self.0, key);
        let below = &self.0[..self.0.len() - rest.len()];
        self.0 = rest;
        below
    }

    fn run(&mut self, key: Key) -> &'a [Label] {
        self.below(key);
        let end = self.0.iter().take_while(|a| a.key() == key).count();
        let run;
        (run, self.0) = self.0.split_at(end);
        run
    }
}

/// The indices of labels, sorted by `Label::key`. In a run of labels with the same key, no later
/// label covers an earlier one. Of labels with the same term, the first one has the lowest `upper`,
/// which is valid for all of them.
struct Runs {
    /// The progress, CP, durability and quality of a label as one number, and its index.
    order: Vec<(u64, u32)>,
    /// The part of `order` for each `EffectsKey`.
    effects: Vec<(EffectsKey, Range<usize>)>,
}

impl Runs {
    fn new(labels: &[Label]) -> Result<Self, TryReserveError> {
        let (mut order, effects) = group_by_effects(labels, EffectsKey::new, |label, i| {
            let fields = [label.cp, label.durability, label.quality].map(reversed);
            let [cp, durability, quality] = fields;
            (sort_key([label.progress, cp, durability, quality]), i)
        })?;
        let rest = |i: u32| {
            let label = &labels[i as usize];
            let best = reversed(label.quality.saturating_add(label.unreliable_quality));
            (
                sort_key([label.duration, best, label.upper, 0]),
                label.parent,
            )
        };
        for (_, range) in &effects {
            order[range.clone()]
                .sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| rest(a.1).cmp(&rest(b.1))));
        }
        Ok(Self { order, effects })
    }

    fn iter(&self) -> impl Iterator<Item = (Key, &[(u64, u32)])> {
        let progress = |fields: u64| (fields >> 48) as u16;
        self.effects.iter().flat_map(move |(effects, range)| {
            self.order[range.clone()]
                .chunk_by(move |a, b| progress(a.0) == progress(b.0))
                .map(move |run| ((*effects, progress(run[0].0)), run))
        })
    }
}

/// The labels that earlier steps or passes found.
#[derive(Clone, Copy, Default)]
pub(super) struct Older<'a> {
    /// Labels with the same number of steps that are not expanded yet.
    pub waiting: Sorted<'a>,
    /// Expanded labels with the same number of steps.
    pub same: Sorted<'a>,
    /// Expanded labels with fewer steps.
    pub shorter: Sorted<'a>,
}

/// Remove the labels of `new` that a label of any list covers, and the labels of `older.waiting`
/// that a label of `new` covers. Return the others of these two lists, sorted by `Label::key`.
pub(super) fn join(
    new: &[Label],
    older: Older<'_>,
    ceiling: Ceiling,
) -> Result<Vec<Label>, TryReserveError> {
    let steps = Steps::Same(ceiling);
    let mut waiting = Rest::new(older.waiting);
    let mut same = Rest::new(older.same);
    let mut shorter = Rest::new(older.shorter);
    let mut left = Vec::new();
    left.try_reserve_exact(new.len() + waiting.0.len())?;
    let mut kept = Kept::new();
    for (key, run) in Runs::new(new)?.iter() {
        left.extend_from_slice(waiting.below(key));
        let (old, shorter, same) = (waiting.run(key), shorter.run(key), same.run(key));
        if run.len() == 1 && old.is_empty() && shorter.is_empty() && same.is_empty() {
            left.push(new[run[0].1 as usize]);
            continue;
        }
        let first_old = left.len();
        left.extend_from_slice(old);
        let first_new = left.len();
        kept.clear();
        for label in shorter {
            kept.push(label.term(Steps::Fewer));
        }
        for label in same.iter().chain(old) {
            kept.push(label.term(steps));
        }
        for &(_, i) in run {
            let label = new[i as usize];
            let term = label.term(steps);
            if !kept.covers(term) {
                kept.push(term);
                left.push(label);
            }
        }
        if !old.is_empty() && first_new < left.len() {
            kept.clear();
            for label in &left[first_new..] {
                kept.push(label.term(steps));
            }
            let mut end = first_old;
            for i in first_old..left.len() {
                let label = left[i];
                if i >= first_new || !kept.covers(label.term(steps)) {
                    left[end] = label;
                    end += 1;
                }
            }
            left.truncate(end);
        }
    }
    left.extend_from_slice(waiting.0);
    Ok(left)
}

#[test]
fn join_removes_exactly_the_covered_labels() {
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let mut parent = 0;
    let mut labels = |count| -> Vec<Label> {
        let mut label = || {
            let mut state = root;
            state.effects.set_inner_quiet(rng.random_range(0..4));
            state.progress = rng.random_range(0..4);
            state.cp = rng.random_range(0..5);
            state.durability = rng.random_range(0..5);
            state.quality = rng.random_range(0..5);
            state.unreliable_quality = rng.random_range(0..3);
            parent += 1;
            Label::from(LabelFields {
                state,
                duration: rng.random_range(0..4),
                upper: rng.random_range(0..3),
                parent,
                action: None,
            })
        };
        (0..count).map(|_| label()).collect()
    };
    let parents = |labels: &[Label]| {
        let mut parents: Vec<u32> = labels.iter().map(|label| label.parent).collect();
        parents.sort_unstable();
        parents
    };
    for (round, ceiling) in [10, 5]
        .map(|upper| Ceiling::from_root(10, Some(upper)).unwrap())
        .into_iter()
        .flat_map(|ceiling| (0..200).map(move |round| (round, ceiling)))
    {
        let steps = Steps::Same(ceiling);
        let covers =
            |a: &Label, b: &Label, steps| a.key() == b.key() && a.term(steps).covers(b.term(steps));
        // Of labels that cover each other, the one with the lowest `upper` and `parent` is kept.
        let left = |labels: &[Label]| -> Vec<Label> {
            let better = |a: &Label, b: &Label| {
                covers(a, b, steps)
                    && (!covers(b, a, steps) || (a.upper, a.parent) < (b.upper, b.parent))
            };
            let is_left = |b: &&Label| !labels.iter().any(|a| better(a, b));
            labels.iter().filter(is_left).copied().collect()
        };
        // With few new labels, some older labels have a key that no new label has.
        let new = labels([100, 5, 0][round % 3]);
        let [shorter, same, mut waiting] =
            [round % 4 * 20, round % 5 * 10, round % 7 * 10].map(|count| {
                let mut labels = left(&labels(count));
                labels.sort_unstable_by_key(Label::key);
                labels
            });
        // `join` expects that no expanded label covers a waiting one.
        waiting.retain(|b| {
            !(shorter.iter().any(|a| covers(a, b, Steps::Fewer))
                || same.iter().any(|a| covers(a, b, steps)))
        });
        let mut expected = left(&new);
        expected.retain(|b| {
            !(shorter.iter().any(|a| covers(a, b, Steps::Fewer))
                || same.iter().chain(&waiting).any(|a| covers(a, b, steps)))
        });
        let old = waiting
            .iter()
            .filter(|b| !expected.iter().any(|a| covers(a, b, steps)));
        let expected: Vec<Label> = old.chain(&expected).copied().collect();
        let older = Older {
            waiting: Sorted::new(&waiting),
            same: Sorted::new(&same),
            shorter: Sorted::new(&shorter),
        };
        let actual = join(&new, older, ceiling).unwrap();
        assert!(actual.is_sorted_by_key(Label::key));
        assert_eq!(parents(&actual), parents(&expected));
    }
}
