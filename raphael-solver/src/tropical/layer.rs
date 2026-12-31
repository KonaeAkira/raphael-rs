//! The labels of one depth that wait for expansion. Both searches sort a layer to remove
//! the dominated labels. `Layer` splits it into groups, so that sorting copies only a part.
use std::{collections::TryReserveError, hash::Hash, ops::Range, sync::Mutex};

use raphael_sim::{Effects, SimulationState};
use rayon::prelude::*;
use rustc_hash::FxHashMap;

use crate::actions::ActionCombo;
use dp_tables::label_list::{LabelList, append};

pub(super) const GROUPS: usize = 16;
const _: () = assert!(GROUPS.is_power_of_two());

/// Pruning a group copies its labels and what is sorted, so this limits the extra memory. The
/// groups can have different sizes, above all in Horizon.
const GROUPS_AT_ONCE: usize = 4;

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

    /// Sort the labels and remove the dominated ones. A label may be compared only with labels
    /// that have the same `group_effects`.
    fn prune(labels: SameDepth<Self>, rule: Self::Rule) -> Result<Vec<Self>, TryReserveError>;
}

/// Labels of one depth. Only this module creates one, so `PendingLabel::prune` can compare the
/// labels without their depth.
pub(super) struct SameDepth<L>(Vec<L>);

impl<L> SameDepth<L> {
    pub fn into_vec(self) -> Vec<L> {
        self.0
    }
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
pub(super) type ByEffects<E, K> = (Vec<E>, Vec<(K, Range<usize>)>);

/// Create an entry from each label and its index. Group the entries by the effects of the labels,
/// in the order of `key`, which must differ for different effects.
///
/// The number of different effects is much lower than the number of labels, so a hash table groups
/// the labels faster than a sort does.
pub(super) fn group_by_effects<L: PendingLabel, E: Copy + Default, K: Copy + Ord + Hash>(
    labels: &[L],
    key: impl Fn(Effects) -> K,
    entry: impl Fn(&L, u32) -> E,
) -> Result<ByEffects<E, K>, TryReserveError> {
    let mut found: FxHashMap<K, u32> = FxHashMap::default();
    let mut counts: Vec<(K, usize)> = Vec::new();
    let mut class_of: Vec<u32> = Vec::new();
    class_of.try_reserve_exact(labels.len())?;
    for label in labels {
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
    let mut entries = Vec::new();
    entries.try_reserve_exact(labels.len())?;
    entries.resize(labels.len(), E::default());
    for ((i, label), class) in (0..).zip(labels).zip(class_of) {
        let next = &mut next[class as usize];
        entries[*next] = entry(label, i);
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
    groups: [LabelList<L>; GROUPS],
}

impl<L> Default for Layer<L> {
    fn default() -> Self {
        Self {
            groups: Default::default(),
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
/// both, so labels can be added only after `reopen`.
pub(super) struct PrunedLayer<L> {
    groups: [Vec<L>; GROUPS],
}

impl<L: PendingLabel + Send> Layer<L> {
    fn push(&mut self, label: L) -> Result<(), TryReserveError> {
        self.groups[EffectsKey::new(label.group_effects()).group()].push(label)
    }

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    pub fn count(&self) -> usize {
        self.groups.iter().map(|group| group.count()).sum()
    }

    fn bytes(&self) -> usize {
        self.groups.iter().map(LabelList::bytes).sum()
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool + Sync) {
        let threads = Threads::for_labels(self.count());
        let retain = |group: &mut LabelList<L>| group.retain(&keep);
        match threads {
            Threads::One => self.groups.iter_mut().for_each(retain),
            Threads::All => self.groups.par_iter_mut().for_each(retain),
        }
    }

    pub fn prune(self, rule: L::Rule) -> Result<PrunedLayer<L>, TryReserveError> {
        let threads = Threads::for_labels(self.count());
        let groups = self.prune_with([(); GROUPS], threads, |labels, ()| L::prune(labels, rule))?;
        Ok(PrunedLayer { groups })
    }

    /// Call `prune` with the labels and the item of `with` for each group.
    pub fn prune_with<T: Copy + Send>(
        mut self,
        with: [T; GROUPS],
        threads: Threads,
        prune: impl Fn(SameDepth<L>, T) -> Result<Vec<L>, TryReserveError> + Sync,
    ) -> Result<[Vec<L>; GROUPS], TryReserveError> {
        let prune =
            |((group, with), pruned): ((&mut LabelList<L>, T), &mut Vec<L>)|
             -> Result<(), TryReserveError> {
                *pruned = prune(SameDepth(std::mem::take(group).into_vec()?), with)?;
                // `prune` often removes more than half of the labels. Free that memory before the
                // same thread copies the next group, unless there is no memory for the copy.
                let mut kept = Vec::new();
                if pruned.len() < pruned.capacity() && append(&mut kept, pruned).is_ok() {
                    *pruned = kept;
                }
                Ok(())
            };
        let mut groups: [Vec<L>; GROUPS] = Default::default();
        let mut rest = self.groups.iter_mut().zip(with).zip(&mut groups);
        match threads {
            Threads::One => rest.try_for_each(prune)?,
            Threads::All => {
                // Each task takes the next group when it finishes one, because the groups can have
                // different sizes.
                let rest = Mutex::new(rest);
                let next = || rest.lock().unwrap().next();
                (0..GROUPS_AT_ONCE)
                    .into_par_iter()
                    .try_for_each(|_| std::iter::from_fn(next).try_for_each(prune))?;
            }
        }
        Ok(groups)
    }
}

impl<L> PrunedLayer<L> {
    pub fn into_groups(self) -> [Vec<L>; GROUPS] {
        self.groups
    }

    /// Allow new labels again.
    fn reopen(self) -> Layer<L> {
        Layer {
            groups: self.groups.map(LabelList::from),
        }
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
}

impl<L: PendingLabel + Send> Pending<L> {
    pub fn new() -> Self {
        Self {
            next_depth: 0,
            layers: Default::default(),
            limit: LARGE_PENDING_LABELS,
        }
    }

    /// `label` must be the initial label, or a child of a label that has the depth of the layer that
    /// `advance` returned last. The next `advance` returns a label without an action.
    pub fn push(&mut self, label: L) -> Result<(), TryReserveError> {
        let steps = label.action().map_or(1, ActionCombo::steps);
        self.layers[usize::from(steps) - 1].push(label)
    }

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    fn count(&self) -> usize {
        self.layers.iter().map(|layer| layer.count()).sum()
    }

    pub fn bytes(&self) -> usize {
        self.layers.iter().map(Layer::bytes).sum()
    }

    /// The size of the layer that `advance` returns next.
    pub fn next_bytes(&self) -> usize {
        self.layers[0].bytes()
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
        let layer = std::mem::take(&mut self.layers[0]);
        self.layers.rotate_left(1);
        self.next_depth = depth + 1;
        QueuedLayer { depth, layer }
    }

    pub fn exceeds_limit(&self) -> bool {
        self.count() > self.limit
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool + Sync) {
        for layer in &mut self.layers {
            layer.retain(&keep);
        }
    }

    /// The new limit is twice the number of labels that are left, so the total cost of pruning
    /// is in proportion to the number of labels that are added.
    pub fn prune(&mut self, rule: L::Rule) -> Result<(), TryReserveError> {
        for layer in &mut self.layers {
            *layer = std::mem::take(layer).prune(rule)?.reopen();
        }
        self.limit = LARGE_PENDING_LABELS.max(2 * self.count());
        Ok(())
    }
}

#[cfg(test)]
impl<L: PendingLabel + Send> QueuedLayer<L> {
    pub fn new(depth: u16, labels: impl IntoIterator<Item = L>) -> Self {
        let mut layer = Layer::default();
        for label in labels {
            layer.push(label).unwrap();
        }
        Self { depth, layer }
    }
}

/// The labels that `PendingLabel::prune` keeps if all `labels` have the same depth.
#[cfg(test)]
pub(super) fn pruned<L: PendingLabel>(labels: Vec<L>, rule: L::Rule) -> Vec<L> {
    L::prune(SameDepth(labels), rule).unwrap()
}
