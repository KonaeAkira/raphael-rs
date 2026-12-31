//! The labels of one depth and the history of expanded ones.
use super::{
    Label, QueuedLayer, Steps,
    expand::Cut,
    quality_bound::Ceiling,
    runs::{Older, join, skip_below},
};
use crate::tropical::layer::{GROUPS, Threads};
use rayon::prelude::*;
use std::{cmp::Reverse, collections::TryReserveError, num::NonZeroUsize, sync::Arc};
use tropical_algebra::skyline::{Kept, Skyline};

/// Labels sorted by `Label::key`.
#[derive(Default)]
pub(super) struct SortedLabels(Vec<Label>);

/// Borrowed labels, sorted by `Label::key`.
#[derive(Clone, Copy, Default)]
pub(super) struct Sorted<'a>(&'a [Label]);

impl<'a> Sorted<'a> {
    pub fn new(labels: &'a [Label]) -> Self {
        debug_assert!(labels.is_sorted_by_key(Label::key));
        Self(labels)
    }

    pub fn as_slice(self) -> &'a [Label] {
        self.0
    }
}

impl SortedLabels {
    fn bytes(&self) -> usize {
        self.0.capacity() * size_of::<Label>()
    }

    /// Merge the two sorted lists of each group of a `Layer`. `Label::key` starts with the
    /// `EffectsKey`, so the groups are in order.
    fn merge(groups: &[(Sorted<'_>, Sorted<'_>)]) -> Result<Self, TryReserveError> {
        let mut all = groups
            .iter()
            .flat_map(|(old, new)| old.0.iter().chain(new.0));
        let Some(&first) = all.next() else {
            return Ok(Self::default());
        };
        let count = groups
            .iter()
            .map(|(old, new)| old.0.len() + new.0.len())
            .sum();
        let mut labels = Vec::new();
        labels.try_reserve_exact(count)?;
        labels.resize(count, first);
        let mut rest = labels.as_mut_slice();
        let mut parts = Vec::with_capacity(groups.len());
        for &(Sorted(old), Sorted(new)) in groups {
            let (merged, after) = rest.split_at_mut(old.len() + new.len());
            parts.push((old, new, merged));
            rest = after;
        }
        match Threads::for_labels(count) {
            Threads::One => parts.into_iter().for_each(merge_group),
            Threads::All => parts.into_par_iter().for_each(merge_group),
        }
        debug_assert!(labels.is_sorted_by_key(Label::key));
        Ok(Self(labels))
    }

    /// Join the sorted groups of a `Layer`, which are in order.
    fn concat(groups: [Vec<Label>; GROUPS]) -> Result<Self, TryReserveError> {
        let mut labels = Vec::new();
        labels.try_reserve_exact(groups.iter().map(Vec::len).sum())?;
        for group in groups {
            labels.extend_from_slice(&group);
        }
        debug_assert!(labels.is_sorted_by_key(Label::key));
        Ok(Self(labels))
    }

    /// The labels of each group of a `Layer`.
    fn groups(&self) -> [Sorted<'_>; GROUPS] {
        let mut rest = self.0.as_slice();
        std::array::from_fn(|group| {
            let labels;
            (labels, rest) = rest.split_at(rest.partition_point(|a| a.key().0.group() <= group));
            Sorted(labels)
        })
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[Label] {
        &self.0
    }

    fn as_sorted(&self) -> Sorted<'_> {
        Sorted(&self.0)
    }

    /// Return the `width` best labels and the others. Neither keeps the memory of `self`, which is
    /// often much larger than the best labels. The choice does not depend on the order of labels
    /// with the same key.
    fn split(self, width: NonZeroUsize) -> Result<(Self, Self), TryReserveError> {
        let Self(labels) = self;
        let width = width.get();
        if labels.len() <= width {
            return Ok((Self(labels), Self::default()));
        }
        let mut ranks = Vec::new();
        ranks.try_reserve_exact(labels.len())?;
        ranks.extend(labels.iter().map(Label::rank));
        let (better, &mut rank, _) = ranks.select_nth_unstable_by_key(width - 1, |&x| Reverse(x));
        let better = better.iter().filter(|&&x| x > rank).count();
        // No two labels have the same rank, key and durability, because one of them would cover
        // the other.
        let tie = |label: &Label| (label.key(), label.durability);
        let mut ties = Vec::new();
        ties.try_reserve_exact(ranks.iter().filter(|&&x| x == rank).count())?;
        ties.extend(labels.iter().filter(|x| x.rank() == rank).map(tie));
        let (_, &mut last, _) = ties.select_nth_unstable(width - better - 1);
        let (mut best, mut others) = (Vec::new(), Vec::new());
        best.try_reserve_exact(width)?;
        others.try_reserve_exact(labels.len() - width)?;
        for label in labels {
            let waits = label.rank() < rank || (label.rank() == rank && tie(&label) > last);
            if waits { &mut others } else { &mut best }.push(label);
        }
        debug_assert_eq!(best.len(), width);
        Ok((Self(best), Self(others)))
    }
}

/// Remove the labels that a label of `covering` covers. Both are sorted by `Label::key`.
fn remove_covered(covering: Sorted<'_>, labels: &mut Vec<Label>, steps: Steps) {
    debug_assert!(labels.is_sorted_by_key(Label::key));
    let mut rest = covering.as_slice();
    let mut kept = Kept::new();
    let mut last = None;
    labels.retain(|label| {
        let key = label.key();
        if last != Some(key) {
            last = Some(key);
            rest = skip_below(rest, key);
            kept.clear();
            rest.iter()
                .take_while(|a| a.key() == key)
                .for_each(|a| kept.push(a.term(steps)));
        }
        !kept.covers(label.term(steps))
    });
}

/// `old` and `new` are sorted by `Label::key`, and `merged` has the length of both together.
fn merge_group((old, new, merged): (&[Label], &[Label], &mut [Label])) {
    let (mut i, mut j) = (0, 0);
    for label in merged {
        if j == new.len() || i < old.len() && old[i].key() <= new[j].key() {
            *label = old[i];
            i += 1;
        } else {
            *label = new[j];
            j += 1;
        }
    }
}

/// Return the labels that `cut` allows and no other label dominates. `waiting` holds the labels of
/// this depth that earlier passes did not expand.
fn into_sources(
    queued: QueuedLayer<Label>,
    waiting: SortedLabels,
    cut: Cut,
    ceiling: Ceiling,
    expanded: &Expanded,
) -> Result<SortedLabels, TryReserveError> {
    let (depth, mut layer) = queued.into_depth_and_layer();
    let threads = Threads::for_labels(layer.count() + waiting.len());
    layer.retain(|label| cut.eligible(label.upper, depth));
    let (last_depth, last) = &expanded.last;
    let last = if last_depth + 1 == depth {
        last.as_sorted()
    } else {
        Sorted::default()
    };
    let row = |depth| {
        let row = expanded.rows.get(usize::from(depth));
        row.map(|row| row.as_sorted()).unwrap_or_default()
    };
    // If the row was freed, `last` still has the labels that this pass expanded.
    let shorter = (depth.checked_sub(1).map(row))
        .filter(|row| !row.as_slice().is_empty())
        .unwrap_or(last);
    let same = row(depth);
    // An earlier pass compared the waiting labels with each other and with the labels that were
    // expanded before this pass, so only `last` and the new labels can cover them.
    let groups = layer.prune_with(waiting.groups(), threads, |new, waiting| {
        let waiting = waiting.as_slice();
        let mut old = Vec::new();
        old.try_reserve_exact(waiting.len())?;
        old.extend((waiting.iter()).filter(|label| cut.eligible(label.upper, depth)));
        remove_covered(last, &mut old, Steps::Fewer);
        let older = Older {
            waiting: Sorted::new(&old),
            same,
            shorter,
        };
        join(&new.into_vec(), older, ceiling)
    })?;
    drop(waiting);
    SortedLabels::concat(groups)
}

/// Add empty rows until `rows` has the index `row`.
fn grow<T: Default>(rows: &mut Vec<T>, row: usize) -> Result<(), TryReserveError> {
    rows.try_reserve((row + 1).saturating_sub(rows.len()))?;
    // This loop makes formal verification easier than `resize_with` does.
    while rows.len() <= row {
        rows.push(T::default());
    }
    Ok(())
}

#[derive(Default)]
struct Expanded {
    /// The labels of each depth, or an empty row if they were freed.
    rows: Vec<Arc<SortedLabels>>,
    /// The depth and the labels of the last call of `add`.
    last: (u16, Arc<SortedLabels>),
}

impl Expanded {
    fn add(
        &mut self,
        depth: u16,
        sources: SortedLabels,
    ) -> Result<Arc<SortedLabels>, TryReserveError> {
        let sources = Arc::new(sources);
        self.last = (depth, Arc::clone(&sources));
        let row = usize::from(depth);
        grow(&mut self.rows, row)?;
        let row = &mut self.rows[row];
        if row.is_empty() {
            *row = Arc::clone(&sources);
        } else if !sources.is_empty() {
            let groups: Vec<_> = row.groups().into_iter().zip(sources.groups()).collect();
            *row = Arc::new(SortedLabels::merge(&groups)?);
        }
        Ok(sources)
    }

    fn bytes(&self) -> usize {
        let (depth, last) = &self.last;
        // A row can be the same allocation as `last`.
        let shared = (self.rows.get(usize::from(*depth))).is_some_and(|row| Arc::ptr_eq(row, last));
        let rows = self.rows.iter().map(|row| row.bytes()).sum::<usize>();
        rows + if shared { 0 } else { last.bytes() }
    }

    /// Free the row of the least depth. Return `None` if this would free no memory.
    fn free_first(&mut self) -> Option<()> {
        let (_, last) = &self.last;
        let mut rows = self.rows.iter_mut();
        let row = rows.find(|row| !row.is_empty() && !Arc::ptr_eq(row, last))?;
        *row = Arc::default();
        Some(())
    }

    fn free_before(&mut self, depth: u16) {
        for row in self.rows.iter_mut().take(depth.into()) {
            *row = Arc::default();
        }
    }
}

pub(super) struct Layers {
    /// The labels of each depth that no pass has expanded yet.
    waiting: Vec<SortedLabels>,
    expanded: Expanded,
}

impl Layers {
    pub fn new(root: Label) -> Self {
        Self {
            waiting: vec![SortedLabels(vec![root])],
            expanded: Expanded::default(),
        }
    }

    pub fn bytes(&self) -> usize {
        self.waiting.iter().map(SortedLabels::bytes).sum::<usize>() + self.expanded.bytes()
    }

    /// The size of the labels that wait at `depth`.
    pub fn waiting_bytes(&self, depth: u16) -> usize {
        (self.waiting.get(usize::from(depth))).map_or(0, SortedLabels::bytes)
    }

    /// Forget the expanded labels of the least depth. A later pass can then expand labels that they
    /// cover, but `last` still covers those of the next depth. Return `None` if this would free no
    /// memory.
    pub fn forget_expanded(&mut self) -> Option<()> {
        self.expanded.free_first()
    }

    pub fn has_waiting_prefixes(&self) -> bool {
        self.waiting.iter().any(|labels| !labels.is_empty())
    }

    /// Labels can wait only at depths below this number.
    pub fn depths(&self) -> usize {
        self.waiting.len()
    }

    /// Return the labels of the next depth that this pass expands. The others wait.
    pub fn take_best(
        &mut self,
        queued: QueuedLayer<Label>,
        width: NonZeroUsize,
        cut: Cut,
        ceiling: Ceiling,
    ) -> Result<Arc<SortedLabels>, TryReserveError> {
        let depth = queued.depth();
        let row = usize::from(depth);
        grow(&mut self.waiting, row)?;
        let waiting = std::mem::take(&mut self.waiting[row]);
        let sources = into_sources(queued, waiting, cut, ceiling, &self.expanded)?;
        let (sources, waiting) = sources.split(width)?;
        self.waiting[row] = waiting;
        // A later pass finds new labels of this depth only if labels of a shorter length wait. Only
        // new labels are compared with the rows before this depth.
        if self.waiting[..row].iter().all(SortedLabels::is_empty) {
            self.expanded.free_before(depth);
        }
        self.expanded.add(depth, sources)
    }
}

#[cfg(test)]
impl SortedLabels {
    /// Sort `labels` and remove the dominated ones.
    fn new(labels: Vec<Label>, ceiling: Ceiling) -> Self {
        Self(crate::tropical::layer::pruned(labels, ceiling))
    }
}

#[cfg(test)]
impl Layers {
    /// Let several labels wait at depth 0.
    pub fn with_waiting(labels: Vec<Label>, ceiling: Ceiling) -> Self {
        Self {
            waiting: vec![SortedLabels::new(labels, ceiling)],
            expanded: Expanded::default(),
        }
    }
}

#[test]
fn a_queued_label_waits_for_its_depth() {
    use super::LabelFields;
    use super::{ActionCombo, Pending};
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    for (steps, action) in [
        (1, ActionCombo::Single(Action::BasicTouch)),
        (2, ActionCombo::StandardTouch),
        (3, ActionCombo::AdvancedTouch),
    ] {
        let mut pending = Pending::new();
        let label = Label::from(LabelFields {
            state,
            duration: 3,
            upper: 0,
            parent: 0,
            action: Some(action),
        });
        pending.push(label).unwrap();
        for step in 1..=steps {
            assert!(pending.waiting());
            // Pruning keeps the depths of empty layers.
            pending.prune(Ceiling::without_table(0)).unwrap();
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
    use super::LabelFields;
    use crate::tropical::{layer::pruned, tests::settings};
    use raphael_sim::{Action, SimulationState};

    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
    let ceiling = Ceiling::without_table(1000);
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
        let cut = Cut::new(None, 4, 1000);
        let queued = QueuedLayer::new(1, labels.iter().copied());
        let sources = into_sources(
            queued,
            SortedLabels::default(),
            cut,
            ceiling,
            &Expanded::default(),
        )
        .unwrap()
        .0;
        assert!(sources.is_sorted_by_key(Label::key));
        labels.retain(|label| label.upper >= 4);
        let eligible = labels.len();
        let expected = pruned(labels, ceiling);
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
fn small_and_large_layers_lose_the_labels_that_expanded_labels_cover() {
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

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
    let ceiling = Ceiling::without_table(1000);
    let cut = Cut::new(None, 0, 1000);
    // `into_sources` uses several threads only for the second count.
    for count in [2_000_u32, 100_000] {
        let sources = |depth, part: Option<u32>, expanded: &Expanded| {
            let labels = (0..count)
                .filter(|i| part.is_none_or(|part| i % 4 == part))
                .map(label);
            into_sources(
                QueuedLayer::new(depth, labels),
                SortedLabels::default(),
                cut,
                ceiling,
                expanded,
            )
            .unwrap()
        };
        let mut expanded = Expanded::default();
        for (depth, part) in [(4, 1), (5, 2), (4, 0)] {
            let row = sources(depth, Some(part), &Expanded::default());
            expanded.add(depth, row).unwrap();
        }
        let left = sources(5, None, &expanded).0;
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
    use super::LabelFields;
    use crate::tropical::layer::PendingLabel;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let mut dropped = 0;
    for (ceiling, losses) in [10, 5]
        .map(|root| Ceiling::from_root(10, Some(root)).unwrap())
        .into_iter()
        .flat_map(|ceiling| [1, 4].map(|losses| (ceiling, losses)))
    {
        let steps = Steps::Same(ceiling);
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
                        .any(|a| a.key() == l.key() && a.term(steps).covers(l.term(steps)))
                })
                .map(fields)
                .collect();
            let total = sources.len();
            let mut sources = SortedLabels(sources);
            if let Some(row) = expanded.rows.get(3) {
                remove_covered(row.as_sorted(), &mut sources.0, steps);
            }
            let sources = expanded.add(3, sources).unwrap();
            let sources = sources.as_slice();
            assert_eq!(sources.iter().map(fields).collect::<Vec<_>>(), expected);
            dropped += total - sources.len();
            before.extend(sources);
            assert_eq!(expanded.rows[3].len(), before.len());
            assert!(expanded.rows[3].0.is_sorted_by_key(Label::key));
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let cut = super::expand::Cut::new(None, 0, 1000);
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
            cut,
            Ceiling::without_table(100),
            expanded,
        )
        .unwrap()
    };
    let slow = || sources(3, 9, &Expanded::default());
    let mut last = Expanded::default();
    last.add(3, slow()).unwrap();
    // The row is the same allocation as `last`.
    assert_eq!(last.bytes(), slow().bytes());
    assert!(last.free_first().is_none());
    let mut row = Expanded::default();
    row.add(3, slow()).unwrap();
    row.add(9, SortedLabels::default()).unwrap();
    let mut freed = Expanded::default();
    freed.add(3, slow()).unwrap();
    // This copies the row, so it is not the same allocation as `last` any more.
    freed.add(3, slow()).unwrap();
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let cut = |floor| Cut::new(None, floor, 1000);
    // `into_sources` uses several threads only for the second count.
    for (count, spread, repeats) in [(200, 2, 100), (40_000, 40, 2)] {
        for (ceiling, _) in [10, 5]
            .map(|upper| Ceiling::from_root(10, Some(upper)).unwrap())
            .into_iter()
            .flat_map(|ceiling| (0..repeats).map(move |i| (ceiling, i)))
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
                into_sources(queued, waiting, cut(floor), ceiling, expanded).unwrap()
            };
            let [shorter, first, last, second] = std::array::from_fn(|_| labels());
            let none = SortedLabels::default;
            let mut expanded = Expanded::default();
            expanded
                .add(3, SortedLabels::new(shorter, ceiling))
                .unwrap();
            let left = sources(&first, none(), 0, &expanded);
            let width = NonZeroUsize::new(left.len() / 3).unwrap();
            let (waiting, rest) = left.split(width).unwrap();
            assert_eq!(waiting.len(), width.get());
            let threads = Threads::for_labels(rest.len() + count);
            assert_eq!(threads == Threads::All, count > 200);
            assert!(
                waiting.0.iter().map(Label::rank).min() >= rest.0.iter().map(Label::rank).max()
            );
            expanded.add(4, waiting).unwrap();
            expanded.add(3, SortedLabels::new(last, ceiling)).unwrap();

            let all = [rest.0.as_slice(), &second].concat();
            let expected = sources(&all, none(), 3, &expanded);
            let actual = sources(&second, rest, 3, &expanded);
            assert!(actual.0.is_sorted_by_key(Label::key));
            let states = |labels: &SortedLabels| {
                let mut states: Vec<_> = (labels.0.iter())
                    .map(|label| (label.key(), label.term(Steps::Same(ceiling))))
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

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
    let sorted = SortedLabels::new(labels, Ceiling::without_table(10)).0;
    let mut reversed: Vec<_> = sorted.iter().rev().copied().collect();
    reversed.sort_by_key(Label::key);
    let mut tied = 0;
    for width in (1..sorted.len()).filter_map(NonZeroUsize::new) {
        let split = |labels: &[Label]| {
            let (best, others) = SortedLabels(labels.to_vec()).split(width).unwrap();
            [best, others].map(|SortedLabels(labels)| {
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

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
    let ceiling = Ceiling::without_table(100);
    let mut layers = Layers::with_waiting(vec![label(1, 9), label(5, 1)], ceiling);
    let mut advance = |depth, labels: &[Label], width| {
        let width = NonZeroUsize::new(width).unwrap();
        let sources = layers
            .take_best(
                QueuedLayer::new(depth, labels.iter().copied()),
                width,
                Cut::new(None, 0, 100),
                ceiling,
            )
            .unwrap();
        let labels: Vec<_> = (sources.as_slice().iter())
            .map(|x| (x.cp, x.quality))
            .collect();
        let kept: Vec<_> = (layers.expanded.rows.iter()).map(|row| row.len()).collect();
        (labels, kept)
    };
    assert_eq!(advance(0, &[], 1), (vec![(1, 9)], vec![1]));
    assert_eq!(advance(0, &[], 2), (vec![(5, 1)], vec![2]));
    // The first pass expanded a label that covers the first of these labels.
    let new = [label(1, 8), label(2, 2)];
    assert_eq!(advance(1, &new, 2), (vec![(2, 2)], vec![0, 1]));
}
