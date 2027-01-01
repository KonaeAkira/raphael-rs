//! The labels of one depth that wait for expansion. Both searches sort a layer to remove
//! the dominated labels. `Layer` splits it into groups, so that only a part is sorted at a time.
use std::{hash::Hash, ops::Range, sync::Mutex};

use raphael_sim::{Effects, SimulationState};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::actions::ActionCombo;
use dp_tables::memory::{Buffer, ChunkList, Counted, MemoryBudget, OutOfMemory, Reservation};

pub(super) const GROUPS: usize = 16;
const _: () = assert!(GROUPS.is_power_of_two());

/// The number of groups that `for_each_group` works on at the same time. Pruning a group creates an
/// index of its labels, so more threads need more memory. The groups can have different sizes, above
/// all in Horizon.
fn groups_at_once() -> usize {
    rayon::current_num_threads().min(GROUPS)
}

/// The threads that work on the groups of a layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Threads {
    One,
    All,
}

impl Threads {
    /// Giving the groups of a small layer to other threads would take longer than the work. The
    /// groups of a larger layer have on average at least 128 labels, as many as a task of
    /// `Expansion` has.
    pub fn for_labels(count: usize) -> Self {
        if count <= GROUPS * 128 {
            Self::One
        } else {
            Self::All
        }
    }
}

/// Fewer waiting labels than this are not pruned before their layer is taken.
const LARGE_PENDING_LABELS: usize = if cfg!(test) { 8 } else { 4_000_000 };

pub(super) trait PendingLabel: Copy {
    fn state(&self) -> SimulationState;

    fn effects(&self) -> Effects {
        self.state().effects
    }

    /// Labels for which this is equal are in the same group of a `Layer`. It must be equal for labels
    /// that `prune` compares.
    fn group_effects(&self) -> Effects {
        self.effects()
    }

    /// The action that led to this label, or `None` for the initial state.
    fn action(&self) -> Option<ActionCombo>;

    /// What `prune` needs besides the labels.
    type Rule: Copy + Sync;

    /// The most bytes that `prune` takes from `memory` for each label.
    const INDEX_BYTES: usize;

    /// Return the indices of the labels that are not dominated, in sorted order. A label may be
    /// compared only with labels that have the same `group_effects`.
    fn prune(
        labels: SameDepth<'_, Self>,
        rule: Self::Rule,
        memory: &MemoryBudget,
    ) -> Result<Buffer<u32>, OutOfMemory>;
}

/// Labels of one depth. Only this module creates one, so `PendingLabel::prune` can compare the
/// labels without their depth.
pub(super) struct SameDepth<'a, L>(&'a ChunkList<L>);

impl<'a, L> SameDepth<'a, L> {
    pub fn labels(self) -> &'a ChunkList<L> {
        self.0
    }
}

/// Call `f` with the item of each group.
pub(super) fn for_each_group<T>(
    mut groups: impl Iterator<Item = T> + Send,
    threads: Threads,
    f: impl Fn(T) -> Result<(), OutOfMemory> + Sync,
) -> Result<(), OutOfMemory> {
    match threads {
        Threads::One => groups.try_for_each(f),
        Threads::All => {
            // Each task takes the next group when it finishes one, because the groups can have
            // different sizes.
            let groups = Mutex::new(groups);
            let next = || groups.lock().unwrap().next();
            (0..groups_at_once())
                .into_par_iter()
                .try_for_each(|_| std::iter::from_fn(next).try_for_each(&f))
        }
    }
}

/// The most labels that `for_each_group` can work on at the same time.
pub(super) fn most_at_once(mut counts: [usize; GROUPS]) -> usize {
    counts.sort_unstable();
    counts[GROUPS - groups_at_once()..].iter().sum()
}

/// The most bytes that `for_each_group` needs to find the labels to keep in groups of these sizes and
/// then to copy them. The copy needs only the indices that `PendingLabel::prune` returns.
pub(super) fn copy_bytes<L: PendingLabel>(counts: [usize; GROUPS]) -> usize {
    let copy = size_of::<u32>() + size_of::<L>();
    most_at_once(counts).saturating_mul(copy.max(L::INDEX_BYTES))
}

const KEY_FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;
const _: () = assert!(KEY_FACTOR % 2 == 1);

/// Different effects have different keys, because the factor is odd. The high bits depend on
/// all effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct EffectsKey(u64);

impl EffectsKey {
    pub fn new(effects: Effects) -> Self {
        Self(effects.into_bits().wrapping_mul(KEY_FACTOR))
    }

    /// The highest bits of the key.
    pub fn group(self) -> usize {
        (self.0 >> (u64::BITS - GROUPS.ilog2())) as usize
    }
}

/// The entries of labels, and the part of them for each of the effects.
pub(super) type ByEffects<E, K> = (Buffer<E>, Vec<(K, Range<usize>)>);

/// Create an entry from each label and its index. Group the entries by the effects of the labels,
/// in the order of `key`, which must differ for different effects.
///
/// The number of different effects is much lower than the number of labels, so a hash table groups
/// the labels faster than a sort does. `memory` does not count what grows only with the effects.
pub(super) fn group_by_effects<L: PendingLabel, E: Copy + Default, K: Copy + Ord + Hash>(
    labels: &ChunkList<L>,
    key: impl Fn(Effects) -> K,
    entry: impl Fn(&L, u32) -> E,
    memory: &MemoryBudget,
) -> Result<ByEffects<E, K>, OutOfMemory> {
    let mut found: FxHashMap<K, u32> = FxHashMap::default();
    let mut counts: Vec<(K, usize)> = Vec::new();
    let mut class_of = memory.buffer::<u32>(labels.count())?;
    for label in labels.chunks().flatten() {
        let key = key(label.effects());
        let class = *found.entry(key).or_insert_with(|| {
            counts.push((key, 0));
            counts.len() as u32 - 1
        });
        counts[class as usize].1 += 1;
        class_of.push(class);
    }
    let mut classes: Vec<usize> = (0..counts.len()).collect();
    classes.sort_unstable_by_key(|&class| counts[class].0);
    let mut next = vec![0; counts.len()];
    let mut effects = Vec::with_capacity(counts.len());
    let mut start = 0;
    for class in classes {
        let (key, count) = counts[class];
        let end = start + count;
        next[class] = start;
        effects.push((key, start..end));
        start = end;
    }
    let mut entries = memory.buffer(labels.count())?;
    entries.resize(labels.count(), E::default());
    // This loop is faster with a slice, because the address of a slice stays in a register.
    let places = &mut *entries;
    for ((i, label), class) in (0..).zip(labels.chunks().flatten()).zip(&class_of) {
        let next = &mut next[*class as usize];
        places[*next] = entry(label, i);
        *next += 1;
    }
    Ok((entries, effects))
}

/// The labels of one depth. Other modules add labels only through `Pending::push`, so that a layer
/// does not mix depths.
///
/// Labels with the same effects are in the same group. If each group is sorted by
/// `EffectsKey`, the groups joined in order are sorted too.
pub(super) struct Layer<L> {
    groups: [ChunkList<L>; GROUPS],
}

impl<L: Counted> Layer<L> {
    fn new(memory: &MemoryBudget) -> Self {
        Self {
            groups: std::array::from_fn(|_| ChunkList::new(memory)),
        }
    }
}

/// A layer that `Pending::advance` returned, and its depth. Keeping them together makes formal
/// verification easier, because the depth must be the one of this layer.
pub(super) struct QueuedLayer<L> {
    depth: u16,
    layer: Layer<L>,
}

impl<L> QueuedLayer<L> {
    pub fn depth(&self) -> u16 {
        self.depth
    }

    pub fn into_depth_and_layer(self) -> (u16, Layer<L>) {
        (self.depth, self.layer)
    }
}

/// A layer in which each group is sorted and has no dominated labels. A new label could break
/// both, so labels cannot be added.
pub(super) struct PrunedLayer<L> {
    /// The parts of each group.
    groups: [Vec<Buffer<L>>; GROUPS],
}

impl<L: PendingLabel + Send> Layer<L> {
    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    pub fn count(&self) -> usize {
        self.groups.iter().map(|group| group.count()).sum()
    }

    fn group_counts(&self) -> [usize; GROUPS] {
        self.groups.each_ref().map(ChunkList::count)
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool + Sync) {
        let threads = Threads::for_labels(self.count());
        let retain = |group: &mut ChunkList<L>| group.retain(&keep);
        match threads {
            Threads::One => self.groups.iter_mut().for_each(retain),
            Threads::All => self.groups.par_iter_mut().for_each(retain),
        }
    }

    /// The number of labels for which each group has memory.
    fn capacities(&self) -> [usize; GROUPS] {
        self.groups.each_ref().map(ChunkList::capacity)
    }

    /// Split each group into parts of at most `part` labels.
    pub fn prune(mut self, rule: L::Rule, part: usize) -> Result<PrunedLayer<L>, OutOfMemory> {
        let threads = Threads::for_labels(self.count());
        let groups = self.map_groups([(); GROUPS], threads, |group, ()| {
            let group = group.take();
            let memory = group.memory();
            let kept = L::prune(SameDepth(&group), rule, memory)?;
            let label = |&i: &u32| *group.get(i as usize);
            let parts = kept.chunks(part);
            parts
                .map(|part| memory.collect(part.iter().map(label)))
                .collect()
        })?;
        Ok(PrunedLayer { groups })
    }

    /// Remove the dominated labels without copying the others. Only the indices need `memory`.
    fn prune_in_place(&mut self, rule: L::Rule, memory: &MemoryBudget) -> Result<(), OutOfMemory> {
        let threads = Threads::for_labels(self.count());
        self.map_groups([(); GROUPS], threads, |group, ()| {
            let indices = L::prune(SameDepth(group), rule, memory)?;
            let mut kept = memory.buffer(group.count())?;
            kept.resize(group.count(), false);
            for &i in &indices {
                kept[i as usize] = true;
            }
            let mut kept = kept.iter();
            group.retain(|_| kept.next() == Some(&true));
            Ok(())
        })?;
        Ok(())
    }

    /// Call `map` with each group and its item of `with`.
    pub fn map_groups<T: Send, R: Default + Send>(
        &mut self,
        with: [T; GROUPS],
        threads: Threads,
        map: impl Fn(&mut ChunkList<L>, T) -> Result<R, OutOfMemory> + Sync,
    ) -> Result<[R; GROUPS], OutOfMemory> {
        let mut results: [R; GROUPS] = Default::default();
        let groups = self.groups.iter_mut().zip(with).zip(&mut results);
        for_each_group(groups, threads, |((group, with), result)| {
            *result = map(group, with)?;
            Ok(())
        })?;
        Ok(results)
    }
}

impl<L> PrunedLayer<L> {
    pub fn into_groups(self) -> [Vec<Buffer<L>>; GROUPS] {
        self.groups
    }
}

/// The layers that wait for expansion. An action takes one to three steps. So after
/// `advance` returns the layer of depth d, these are the layers of depths d+1, d+2 and d+3.
pub(super) struct Pending<L> {
    /// The depth of `layers[0]`. Each of the others is one deeper than the one before it.
    /// Storing one depth makes formal verification easier than a depth in each layer does,
    /// because nothing has to prove that the three depths stay consecutive.
    next_depth: u16,
    layers: [Layer<L>; 3],
    /// The labels are pruned when there are more than this.
    limit: usize,
    memory: MemoryBudget,
    /// Enough for `prune`. It grows together with the memory for the labels, so the labels can always be
    /// pruned.
    index: Reservation,
    /// Whether `prune_once` was called since the last `advance`.
    pruned_once: bool,
}

impl<L: PendingLabel + Send> Pending<L> {
    pub fn new(memory: &MemoryBudget) -> Self {
        Self {
            next_depth: 0,
            layers: std::array::from_fn(|_| Layer::new(memory)),
            limit: LARGE_PENDING_LABELS,
            memory: memory.clone(),
            index: Reservation::empty(memory),
            pruned_once: false,
        }
    }

    /// The layer and the group of a label.
    fn place(label: &L) -> [usize; 2] {
        let steps = label.action().map_or(1, ActionCombo::steps);
        let group = EffectsKey::new(label.group_effects()).group();
        [usize::from(steps) - 1, group]
    }

    /// `label` must be the initial label, or a child of a label that has the depth of the layer that
    /// `advance` returned last. The next `advance` returns a label without an action.
    ///
    /// If there is no memory for the label or for pruning it, return the label.
    #[inline]
    pub fn push(&mut self, label: L) -> Result<(), L> {
        let [layer, group] = Self::place(&label);
        if self.layers[layer].groups[group].is_full() && self.add_chunk([layer, group]).is_err() {
            return Err(label);
        }
        self.layers[layer].groups[group].push(label);
        Ok(())
    }

    #[cold]
    fn add_chunk(&mut self, [layer, group]: [usize; 2]) -> Result<(), OutOfMemory> {
        let before = self.index.bytes();
        self.index
            .try_resize(self.index_bytes(Some([layer, group])))?;
        let added = self.layers[layer].groups[group].add_chunk();
        if added.is_err() {
            self.index.try_resize(before)?;
        }
        added
    }

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    fn count(&self) -> usize {
        self.layers.iter().map(|layer| layer.count()).sum()
    }

    /// The most bytes that `prune` allocates, also after `grown` gets another chunk. The layers are
    /// pruned one after the other.
    fn index_bytes(&self, grown: Option<[usize; 2]>) -> usize {
        let layers = self.layers.iter().enumerate().map(|(i, layer)| {
            let mut capacities = layer.capacities();
            if let Some([layer, group]) = grown
                && layer == i
            {
                capacities[group] = self.layers[layer].groups[group].next_capacity();
            }
            most_at_once(capacities).saturating_mul(L::INDEX_BYTES)
        });
        layers.max().unwrap_or(0)
    }

    /// The bytes that `advance` frees, because the layer that it returns is not pruned with the others.
    pub fn advance_bytes(&self) -> usize {
        let others = self.layers[1..].iter();
        let index = others.map(|layer| most_at_once(layer.capacities()) * L::INDEX_BYTES);
        self.index.bytes() - index.max().unwrap_or(0)
    }

    /// The sizes of the groups of the layer that `advance` returns next.
    pub fn next_counts(&self) -> [usize; GROUPS] {
        self.layers[0].group_counts()
    }

    pub fn waiting(&self) -> bool {
        self.count() > 0
    }

    /// The depth of the layer that `advance` returns next.
    pub fn next_depth(&self) -> u16 {
        self.next_depth
    }

    pub fn advance(&mut self) -> QueuedLayer<L> {
        let depth = self.next_depth;
        let empty = Layer::new(&self.memory);
        let layer = std::mem::replace(&mut self.layers[0], empty);
        self.layers.rotate_left(1);
        self.next_depth = depth + 1;
        self.pruned_once = false;
        self.shrink_index();
        QueuedLayer { depth, layer }
    }

    pub fn exceeds_limit(&self) -> bool {
        self.count() > self.limit
    }

    /// Keep the labels for which `keep` returns `true`. It also gets the depth. Return the number of
    /// removed labels.
    pub fn retain(&mut self, keep: impl Fn(&L, u16) -> bool + Sync) -> usize {
        let before = self.count();
        for (layer, depth) in self.layers.iter_mut().zip(self.next_depth..) {
            layer.retain(|label| keep(label, depth));
        }
        self.shrink_index();
        before - self.count()
    }

    /// Give back the memory that `prune` does not need any more.
    fn shrink_index(&mut self) {
        let resized = self.index.try_resize(self.index_bytes(None));
        resized.expect("`index` is large enough for all labels");
    }

    /// Prune the labels to free memory. This is refused if it was already done for this depth. A label
    /// waits for at most three depths, so this prunes it at most three times.
    pub fn prune_once(&mut self, rule: L::Rule) -> Result<(), OutOfMemory> {
        if std::mem::replace(&mut self.pruned_once, true) {
            return Err(OutOfMemory);
        }
        self.prune(rule)
    }

    /// The new limit is twice the number of labels that are left, so the total cost of pruning
    /// is in proportion to the number of labels that are added.
    pub fn prune(&mut self, rule: L::Rule) -> Result<(), OutOfMemory> {
        let memory = MemoryBudget::new(self.index.bytes());
        for layer in &mut self.layers {
            layer.prune_in_place(rule, &memory)?;
        }
        debug_assert_eq!(memory.left(), self.index.bytes());
        self.shrink_index();
        self.limit = LARGE_PENDING_LABELS.max(2 * self.count());
        Ok(())
    }
}

#[cfg(test)]
impl<L: PendingLabel + Send> QueuedLayer<L> {
    pub fn new(depth: u16, labels: impl IntoIterator<Item = L>) -> Self {
        let mut layer = Layer::new(&MemoryBudget::unlimited());
        for label in labels {
            let [_, group] = Pending::place(&label);
            layer.groups[group].push_or_grow(label).unwrap();
        }
        Self { depth, layer }
    }
}

#[cfg(test)]
impl<L> Pending<L> {
    /// Take away the memory for pruning.
    pub fn drop_index(&mut self) {
        self.index = Reservation::empty(&self.memory);
    }
}

/// The labels that `PendingLabel::prune` keeps if all `labels` have the same depth. It gets only the
/// memory that `INDEX_BYTES` promises. `Pending` has memory for at least 16 labels.
#[cfg(test)]
pub(super) fn pruned<L: PendingLabel>(labels: Vec<L>, rule: L::Rule) -> Vec<L> {
    let memory = MemoryBudget::unlimited();
    let mut list = ChunkList::new(&memory);
    (labels.iter()).for_each(|&label| list.push_or_grow(label).unwrap());
    let memory = MemoryBudget::new(labels.len().max(16) * L::INDEX_BYTES);
    let kept = L::prune(SameDepth(&list), rule, &memory).unwrap();
    kept.iter().map(|&i| labels[i as usize]).collect()
}
