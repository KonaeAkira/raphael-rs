//! The labels of each depth that wait for a later pass, and those that were expanded.
use super::{
    Label, Pending, QueuedLayer, Steps,
    expand::ScoreToBeat,
    pareto_front::{Older, skip_below, undominated},
    quality_bound::RootBound,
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
use tropical_algebra::pareto_front::ParetoFront;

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

    pub fn concat(&self, memory: &MemoryBudget) -> Result<Buffer<Label>, OutOfMemory> {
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
        // No two labels have the same rank, key and durability, because one of them would dominate
        // the other. The key begins with the group, so all ties of a group come before those of the
        // next one.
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

/// Remove the labels that a label of `dominating` dominates. Both are sorted by `Label::key`.
fn remove_dominated(dominating: Sorted<'_>, labels: &mut Buffer<Label>, steps: Steps) {
    debug_assert!(labels.is_sorted_by_key(Label::key));
    let mut rest = dominating.as_slice();
    let mut kept = ParetoFront::new();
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
        !kept.dominates(label.term(steps))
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

/// Return the labels that `score_to_beat` allows and no other label dominates. `waiting` holds the
/// labels of this depth that earlier passes did not expand.
fn into_sources(
    queued: QueuedLayer<Label>,
    waiting: SortedLabels,
    score_to_beat: ScoreToBeat,
    root_bound: RootBound,
    expanded: &Expanded,
) -> Result<SortedLabels, OutOfMemory> {
    let (depth, mut layer) = queued.into_depth_and_layer();
    let threads = Threads::for_labels(layer.count() + waiting.len());
    layer.retain(|label| score_to_beat.eligible(label.upper, depth));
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
    // expanded before this pass, so only `last` and the new labels can dominate them.
    let groups = layer.map_groups(older, threads, |new, (mut old, [last, same, shorter])| {
        let new = new.take();
        let memory = new.memory();
        old.retain(|label| score_to_beat.eligible(label.upper, depth));
        remove_dominated(last, &mut old, Steps::Fewer);
        if new.count() == 0 {
            old.shrink_to_fit();
            return Ok(old);
        }
        let older = Older {
            waiting: Sorted::new(&old),
            same,
            shorter,
        };
        let left = undominated(&new, older, root_bound, memory)?;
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

pub(super) struct SearchQueue {
    /// The labels of each depth that no pass has expanded yet.
    waiting: Vec<SortedLabels>,
    expanded: Expanded,
    memory: MemoryBudget,
}

impl SearchQueue {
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
        let prune = copy_bytes::<Label>(counts);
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
        prune.max(split).max(merge)
    }

    /// Forget the expanded labels of the least depth. A later pass can then expand labels that they
    /// dominate, but `last` still dominates those of the next depth. Return `None` if this would
    /// free no memory.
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
        score_to_beat: ScoreToBeat,
        root_bound: RootBound,
    ) -> Result<Arc<SortedLabels>, OutOfMemory> {
        let depth = queued.depth();
        let row = usize::from(depth);
        grow(&mut self.waiting, row)?;
        let waiting = std::mem::take(&mut self.waiting[row]);
        let sources = into_sources(queued, waiting, score_to_beat, root_bound, &self.expanded)?;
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
mod tests;
