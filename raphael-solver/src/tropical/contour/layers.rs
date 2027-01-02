//! The labels of one depth and the history of expanded ones.
use super::{
    Label, Pending, QueuedLayer, Steps,
    expand::Cut,
    quality_bound::RootBound,
    runs::{Older, join, skip_below},
};
use crate::tropical::layer::{
    EffectsKey, GROUPS, Threads, copy_bytes, for_each_group, most_at_once,
};
use dp_tables::memory::{Buffer, MemoryBudget, OutOfMemory};
use std::{
    cmp::{Ordering, Reverse},
    num::NonZeroUsize,
    sync::Arc,
};
use tropical_algebra::skyline::{Kept, Skyline};

/// Labels in the groups of a `Layer`, each sorted by `Label::key`. The groups are separate, so that
/// each step copies only a few of them at a time.
#[derive(Default)]
pub(super) struct SortedLabels {
    groups: [Buffer<Label>; GROUPS],
}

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
    fn one(label: Label, memory: &MemoryBudget) -> Result<Self, OutOfMemory> {
        let mut labels = Self::default();
        let group = EffectsKey::new(label.effects).group();
        labels.groups[group] = memory.collect([label].into_iter())?;
        Ok(labels)
    }

    fn merge(&mut self, new: &Self, memory: &MemoryBudget) -> Result<(), OutOfMemory> {
        let threads = Threads::for_labels(self.len() + new.len());
        let groups = self.groups.iter_mut().zip(&new.groups);
        for_each_group(groups, threads, |(old, new)| {
            if !new.is_empty() {
                *old = merge_group(old, new, memory)?;
            }
            Ok(())
        })
    }

    pub fn groups(&self) -> &[Buffer<Label>; GROUPS] {
        &self.groups
    }

    pub fn join(&self, memory: &MemoryBudget) -> Result<Buffer<Label>, OutOfMemory> {
        let mut joined = memory.buffer(self.len())?;
        for group in &self.groups {
            joined.extend(group.iter().copied());
        }
        Ok(joined)
    }

    fn group_counts(&self) -> [usize; GROUPS] {
        self.groups.each_ref().map(|group| group.len())
    }

    pub fn len(&self) -> usize {
        self.group_counts().iter().sum()
    }

    fn is_empty(&self) -> bool {
        self.groups.iter().all(|group| group.is_empty())
    }

    /// Return the `width` best labels and the others. A group is moved if all of its labels go to the
    /// same side. Otherwise neither side keeps the memory of the group, which is often much larger
    /// than the best labels. The choice does not depend on the order of labels with the same key.
    fn split(
        self,
        width: NonZeroUsize,
        memory: &MemoryBudget,
    ) -> Result<(Self, Self), OutOfMemory> {
        let width = width.get();
        let len = self.len();
        if len <= width {
            return Ok((self, Self::default()));
        }
        let threads = Threads::for_labels(len);
        let mut ranks = memory.zeroed::<u64>(len)?;
        let mut rest = &mut *ranks;
        let parts = self.group_counts().map(|count| {
            let (part, after) = std::mem::take(&mut rest).split_at_mut(count);
            rest = after;
            part
        });
        for_each_group(self.groups.iter().zip(parts), threads, |(group, ranks)| {
            for (rank, label) in ranks.iter_mut().zip(group) {
                *rank = label.rank();
            }
            Ok(())
        })?;
        let (better, &mut rank, _) = ranks.select_nth_unstable_by_key(width - 1, |&x| Reverse(x));
        let better = better.iter().filter(|&&x| x > rank).count();
        drop(ranks);
        // No two labels have the same rank, key and durability, because one of them would cover
        // the other. The key begins with the group, so all ties of a group come before those of the next
        // one.
        let tie = |label: &Label| (label.key(), label.durability);
        let mut worse = [0; GROUPS];
        let mut ties: [Buffer<_>; GROUPS] = Default::default();
        let parts = worse.iter_mut().zip(&mut ties);
        for_each_group(self.groups.iter().zip(parts), threads, |(group, parts)| {
            let (worse, ties) = parts;
            *ties = memory.buffer(0)?;
            for label in group {
                match label.rank().cmp(&rank) {
                    Ordering::Less => *worse += 1,
                    Ordering::Equal => ties.push_or_grow(tie(label))?,
                    Ordering::Greater => {}
                }
            }
            Ok(())
        })?;
        let mut taken = width - better;
        let mut last = None;
        let mut waiting = worse;
        for (waiting, ties) in waiting.iter_mut().zip(&mut ties) {
            let from_group = taken.min(ties.len());
            taken -= from_group;
            *waiting += ties.len() - from_group;
            // The later groups have the greater ties, so this group has the last one of the best.
            if from_group > 0 && taken == 0 {
                last = Some(*ties.select_nth_unstable(from_group - 1).1);
            }
        }
        drop(ties);
        let waits = |label: &Label| {
            label.rank() < rank || (label.rank() == rank && Some(tie(label)) > last)
        };
        let (mut best, mut others) = (Self::default(), Self::default());
        let parts = best.groups.iter_mut().zip(&mut others.groups).zip(waiting);
        let groups = self.groups.into_iter().zip(parts);
        for_each_group(groups, threads, |(group, ((best, others), waiting))| {
            if waiting == 0 || waiting == group.len() {
                *if waiting == 0 { best } else { others } = group;
                return Ok(());
            }
            *best = memory.buffer(group.len() - waiting)?;
            *others = memory.buffer(waiting)?;
            for &label in &group {
                if waits(&label) {
                    &mut *others
                } else {
                    &mut *best
                }
                .push(label);
            }
            Ok(())
        })?;
        debug_assert_eq!(best.len(), width);
        Ok((best, others))
    }
}

/// Remove the labels that a label of `covering` covers. Both are sorted by `Label::key`.
fn remove_covered(covering: Sorted<'_>, labels: &mut Buffer<Label>, steps: Steps) {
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

/// `old` and `new` are sorted by `Label::key`.
fn merge_group(
    old: &[Label],
    new: &[Label],
    memory: &MemoryBudget,
) -> Result<Buffer<Label>, OutOfMemory> {
    let mut merged = memory.buffer(old.len() + new.len())?;
    let mut new = new.iter().peekable();
    for &label in old {
        while let Some(&label) = new.next_if(|a| a.key() < label.key()) {
            merged.push(label);
        }
        merged.push(label);
    }
    merged.extend(new.copied());
    Ok(merged)
}

/// Return the labels that `cut` allows and no other label dominates. `waiting` holds the labels of
/// this depth that earlier passes did not expand.
fn into_sources(
    queued: QueuedLayer<Label>,
    waiting: SortedLabels,
    cut: Cut,
    root_bound: RootBound,
    expanded: &Expanded,
) -> Result<SortedLabels, OutOfMemory> {
    let (depth, mut layer) = queued.into_depth_and_layer();
    let threads = Threads::for_labels(layer.count() + waiting.len());
    layer.retain(|label| cut.eligible(label.upper, depth));
    let (last_depth, last) = &expanded.last;
    let last = (last_depth + 1 == depth).then_some(&**last);
    let row = |depth| expanded.rows.get(usize::from(depth)).map(|row| &**row);
    // If the row was freed, `last` still has the labels that this pass expanded.
    let shorter = (depth.checked_sub(1).and_then(row))
        .filter(|row| !row.is_empty())
        .or(last);
    let same = row(depth);
    let mut waiting = waiting.groups;
    let older = std::array::from_fn(|i| {
        let expanded = [last, same, shorter].map(|labels| {
            labels.map_or_else(Sorted::default, |labels| Sorted::new(&labels.groups[i]))
        });
        (std::mem::take(&mut waiting[i]), expanded)
    });
    // An earlier pass compared the waiting labels with each other and with the labels that were
    // expanded before this pass, so only `last` and the new labels can cover them.
    let groups = layer.map_groups(older, threads, |new, (mut old, [last, same, shorter])| {
        let new = new.take();
        let memory = new.memory();
        old.retain(|label| cut.eligible(label.upper, depth));
        remove_covered(last, &mut old, Steps::Fewer);
        if new.count() == 0 {
            old.shrink_to_fit();
            return Ok(old);
        }
        let older = Older {
            waiting: Sorted::new(&old),
            same,
            shorter,
        };
        let left = join(&new, older, root_bound, memory)?;
        let labels = memory.collect(left.iter().map(|&i| {
            let i = i as usize;
            *(old.get(i)).unwrap_or_else(|| new.get(i - old.len()))
        }))?;
        debug_assert!(labels.is_sorted_by_key(Label::key));
        Ok(labels)
    })?;
    Ok(SortedLabels { groups })
}

/// Add empty rows until `rows` has the index `row`.
fn grow<T: Default>(rows: &mut Vec<T>, row: usize) -> Result<(), OutOfMemory> {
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
        memory: &MemoryBudget,
    ) -> Result<Arc<SortedLabels>, OutOfMemory> {
        let sources = Arc::new(sources);
        self.last = (depth, Arc::clone(&sources));
        let row = usize::from(depth);
        grow(&mut self.rows, row)?;
        let row = &mut self.rows[row];
        if row.is_empty() {
            *row = Arc::clone(&sources);
        } else if !sources.is_empty() {
            // Only `last` shares a row, and it was replaced above.
            let row = Arc::get_mut(row).expect("no other owner");
            row.merge(&sources, memory)?;
        }
        Ok(sources)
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
        let rows = self.rows.iter_mut().take(depth.into());
        for row in rows.filter(|row| !row.is_empty()) {
            *row = Arc::default();
        }
    }
}

pub(super) struct Layers {
    /// The labels of each depth that no pass has expanded yet.
    waiting: Vec<SortedLabels>,
    expanded: Expanded,
    memory: MemoryBudget,
}

impl Layers {
    pub fn new(root: Label, memory: &MemoryBudget) -> Result<Self, OutOfMemory> {
        Ok(Self {
            waiting: vec![SortedLabels::one(root, memory)?],
            expanded: Expanded::default(),
            memory: memory.clone(),
        })
    }

    /// The most bytes that `take_best` allocates for the next layer of `pending`, in addition to the
    /// labels that it frees. If very many labels have the rank of the last one within the width, it can
    /// need more.
    pub fn take_best_bytes(&self, pending: &Pending<Label>, width: NonZeroUsize) -> usize {
        const LABEL: usize = size_of::<Label>();
        let depth = usize::from(pending.next_depth());
        let mut counts = pending.next_counts();
        let add = |counts: &mut [usize; GROUPS], labels: &SortedLabels| {
            for (count, more) in counts.iter_mut().zip(labels.group_counts()) {
                *count += more;
            }
        };
        if let Some(waiting) = self.waiting.get(depth) {
            add(&mut counts, waiting);
        }
        let join = copy_bytes::<Label>(counts);
        let count = counts.iter().sum::<usize>();
        let split = if count > width.get() {
            (most_at_once(counts) * LABEL).max(count * size_of::<u64>())
        } else {
            0
        };
        // A row that has labels gets copies of the new ones, which are also in `last`.
        let merge = match self.expanded.rows.get(depth) {
            Some(row) if !row.is_empty() => {
                add(&mut counts, row);
                (most_at_once(counts) + count.min(width.get())).saturating_mul(LABEL)
            }
            _ => 0,
        };
        join.max(split).max(merge)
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
        root_bound: RootBound,
    ) -> Result<Arc<SortedLabels>, OutOfMemory> {
        let depth = queued.depth();
        let row = usize::from(depth);
        grow(&mut self.waiting, row)?;
        let waiting = std::mem::take(&mut self.waiting[row]);
        let sources = into_sources(queued, waiting, cut, root_bound, &self.expanded)?;
        let (sources, waiting) = sources.split(width, &self.memory)?;
        self.waiting[row] = waiting;
        // A later pass finds new labels of this depth only if labels of a shorter length wait. Only
        // new labels are compared with the rows before this depth.
        if self.waiting[..row].iter().all(SortedLabels::is_empty) {
            self.expanded.free_before(depth);
        }
        self.expanded.add(depth, sources, &self.memory)
    }
}

#[cfg(test)]
impl SortedLabels {
    /// Sort `labels` and remove the dominated ones.
    pub fn new(labels: Vec<Label>, root_bound: RootBound) -> Self {
        Self::from_sorted(crate::tropical::layer::pruned(labels, root_bound))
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

#[cfg(test)]
impl Layers {
    /// Let several labels wait at depth 0.
    pub fn with_waiting(labels: Vec<Label>, root_bound: RootBound) -> Self {
        Self {
            waiting: vec![SortedLabels::new(labels, root_bound)],
            expanded: Expanded::default(),
            memory: MemoryBudget::unlimited(),
        }
    }
}

#[test]
fn a_queued_label_waits_for_its_depth() {
    use super::{ActionCombo, LabelFields};
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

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
    use super::LabelFields;
    use crate::tropical::{layer::pruned, tests::settings};
    use raphael_sim::{Action, SimulationState};

    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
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
        let cut = Cut::new(None, 4, 1000);
        let queued = QueuedLayer::new(1, labels.iter().copied());
        let sources = into_sources(
            queued,
            SortedLabels::default(),
            cut,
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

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
    let root_bound = RootBound::without_table(1000);
    let memory = MemoryBudget::unlimited();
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
    use super::LabelFields;
    use crate::tropical::layer::PendingLabel;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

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
                        .any(|a| a.key() == l.key() && a.term(steps).covers(l.term(steps)))
                })
                .map(fields)
                .collect();
            let total = sources.len();
            let mut sources = memory.collect(sources.into_iter()).unwrap();
            if let Some(row) = expanded.rows.get(3) {
                remove_covered(Sorted::new(&row.joined()), &mut sources, steps);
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let cut = super::expand::Cut::new(None, 0, 1000);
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
            cut,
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
    use super::LabelFields;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let memory = MemoryBudget::unlimited();
    let cut = |floor| Cut::new(None, floor, 1000);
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
                into_sources(queued, waiting, cut(floor), root_bound, expanded).unwrap()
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
    let root_bound = RootBound::without_table(100);
    let mut layers = Layers::with_waiting(vec![label(1, 9), label(5, 1)], root_bound);
    let mut advance = |depth, labels: &[Label], width| {
        let width = NonZeroUsize::new(width).unwrap();
        let sources = layers
            .take_best(
                QueuedLayer::new(depth, labels.iter().copied()),
                width,
                Cut::new(None, 0, 100),
                root_bound,
            )
            .unwrap();
        let labels: Vec<_> = (sources.joined().iter())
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
