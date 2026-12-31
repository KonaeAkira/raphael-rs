//! The labels of one depth that wait for expansion. Both searches sort a layer to remove
//! the dominated labels. `Layer` splits it into groups, so that sorting copies only a part.
use std::collections::TryReserveError;

use raphael_sim::{Effects, SimulationState};
use rayon::prelude::*;

use crate::actions::ActionCombo;
use dp_tables::label_list::{LabelList, append};

pub(super) const GROUPS: usize = 16;
const _: () = assert!(GROUPS.is_power_of_two());

/// Sorting copies a group. The groups have similar sizes, so the extra memory is about a
/// quarter of a layer.
const GROUPS_AT_ONCE: usize = 4;

/// Most layers are small. Giving their groups to other threads would take longer than the work.
pub(super) const SMALL_LAYER: usize = 1 << 15;

/// Fewer waiting labels than this are not pruned before their layer is taken.
const LARGE_PENDING_LABELS: usize = if cfg!(test) { 8 } else { 4_000_000 };

pub(super) trait PendingLabel: Copy {
    fn state(&self) -> SimulationState;

    fn effects(&self) -> Effects {
        self.state().effects
    }

    /// The action that led to this label, or `None` for the initial state.
    fn action(&self) -> Option<ActionCombo>;

    /// What `prune` needs besides the labels.
    type Rule: Copy + Sync;

    /// Sort the labels and remove the dominated ones. A label may be compared only with labels
    /// that have the same effects.
    fn prune(labels: &mut SameDepth<Self>, rule: Self::Rule);
}

/// Labels of one depth. Only this module creates one, so `PendingLabel::prune` can compare the
/// labels without their depth.
pub(super) struct SameDepth<L>(Vec<L>);

impl<L> SameDepth<L> {
    pub fn as_mut_slice(&mut self) -> &mut [L] {
        &mut self.0
    }

    pub fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }
}

const KEY_FACTOR: u64 = 0x9e37_79b9_7f4a_7c15;
const _: () = assert!(KEY_FACTOR % 2 == 1);

/// Different effects have different keys, because the factor is odd. The high bits depend on
/// all effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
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
        self.groups[EffectsKey::new(label.effects()).group()].push(label)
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
        let small = self.count() <= SMALL_LAYER;
        let retain = |group: &mut LabelList<L>| group.retain(&keep);
        if small {
            self.groups.iter_mut().for_each(retain);
        } else {
            self.groups.par_iter_mut().for_each(retain);
        }
    }

    pub fn prune(mut self, rule: L::Rule) -> Result<PrunedLayer<L>, TryReserveError> {
        let small = self.count() <= SMALL_LAYER;
        let prune =
            |(group, pruned): (&mut LabelList<L>, &mut Vec<L>)| -> Result<(), TryReserveError> {
                let mut labels = SameDepth(std::mem::take(group).into_vec()?);
                L::prune(&mut labels, rule);
                *pruned = labels.0;
                // `prune` often removes more than half of the labels. Free that memory before the
                // same thread copies the next group, unless there is no memory for the copy.
                let mut kept = Vec::new();
                if pruned.len() < pruned.capacity() && append(&mut kept, pruned).is_ok() {
                    *pruned = kept;
                }
                Ok(())
            };
        let mut groups: [Vec<L>; GROUPS] = Default::default();
        for (from, to) in self
            .groups
            .chunks_mut(GROUPS_AT_ONCE)
            .zip(groups.chunks_mut(GROUPS_AT_ONCE))
        {
            if small {
                from.iter_mut().zip(to).try_for_each(prune)?;
            } else {
                from.par_iter_mut().zip(to).try_for_each(prune)?;
            }
        }
        Ok(PrunedLayer { groups })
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
    let mut labels = SameDepth(labels);
    L::prune(&mut labels, rule);
    labels.0
}
