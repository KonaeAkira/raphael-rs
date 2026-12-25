//! The labels of one depth that wait for expansion. Both searches sort a layer to remove
//! the dominated labels. `Layer` splits it into groups, so that sorting copies only a part.
use std::collections::TryReserveError;

use raphael_sim::{Effects, SimulationState};
use rayon::prelude::*;

use super::label_list::{LabelList, append};
use crate::actions::ActionCombo;

const GROUPS: usize = 16;
const _: () = assert!(GROUPS.is_power_of_two());

/// Sorting copies a group. The groups have similar sizes, so the extra memory is about a
/// quarter of a layer.
const GROUPS_AT_ONCE: usize = 4;

/// Most layers are small. Giving their groups to other threads would take longer than the work.
const SMALL_LAYER: usize = 1 << 15;

/// Fewer waiting labels than this are not pruned before their layer is taken.
const LARGE_PENDING_LABELS: usize = if cfg!(test) { 8 } else { 4_000_000 };

pub(super) trait PendingLabel: Copy {
    fn state(&self) -> SimulationState;

    fn effects(&self) -> Effects {
        self.state().effects
    }

    /// The action that led to this label, or `None` for the initial state.
    fn action(&self) -> Option<ActionCombo>;

    /// What `prune` needs besides the labels and their depth.
    type Rule: Copy + Sync;

    /// Sort the labels and remove the dominated ones. A label may be compared only with labels
    /// that have the same effects.
    fn prune(labels: &mut Vec<Self>, depth: u16, rule: Self::Rule)
    where
        Self: Sized;
}

/// Different effects have different keys, because the factor is odd. The high bits depend on
/// all effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EffectsKey(u64);

impl EffectsKey {
    pub fn new(effects: Effects) -> Self {
        Self(effects.into_bits().wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    /// The highest bits of the key.
    fn group(self) -> usize {
        (self.0 >> (u64::BITS - GROUPS.ilog2())) as usize
    }
}

/// Labels with the same effects are in the same group. If each group is sorted by
/// `EffectsKey`, the groups joined in order are sorted too.
pub(super) struct Layer<L> {
    depth: u16,
    groups: [LabelList<L>; GROUPS],
}

/// A layer in which each group is sorted and has no dominated labels. A new label could break
/// both, so labels can be added only after `reopen`.
pub(super) struct PrunedLayer<L> {
    depth: u16,
    groups: [Vec<L>; GROUPS],
}

impl<L: PendingLabel + Send> Layer<L> {
    pub fn new(depth: u16) -> Self {
        Self {
            depth,
            groups: Default::default(),
        }
    }

    pub fn depth(&self) -> u16 {
        self.depth
    }

    pub fn push(&mut self, label: L) -> Result<(), TryReserveError> {
        self.groups[EffectsKey::new(label.effects()).group()].push(label)
    }

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    pub fn count(&self) -> usize {
        self.groups.iter().map(|group| group.count()).sum()
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool + Sync) {
        let small = self.count() <= SMALL_LAYER;
        let retain = |group: &mut LabelList<L>| {
            for chunk in &mut group.chunks {
                chunk.retain(&keep);
            }
        };
        if small {
            self.groups.iter_mut().for_each(retain);
        } else {
            self.groups.par_iter_mut().for_each(retain);
        }
    }

    pub fn prune(mut self, rule: L::Rule) -> Result<PrunedLayer<L>, TryReserveError> {
        let small = self.count() <= SMALL_LAYER;
        let depth = self.depth;
        let prune =
            |(group, pruned): (&mut LabelList<L>, &mut Vec<L>)| -> Result<(), TryReserveError> {
                *pruned = std::mem::take(group).into_vec()?;
                L::prune(pruned, depth, rule);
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
        Ok(PrunedLayer { depth, groups })
    }
}

impl<L> PrunedLayer<L> {
    pub fn into_groups(self) -> [Vec<L>; GROUPS] {
        self.groups
    }

    /// Allow new labels again.
    fn reopen(self) -> Layer<L> {
        Layer {
            depth: self.depth,
            groups: self.groups.map(LabelList::from),
        }
    }
}

/// The layers that wait for expansion. An action takes one to three steps. So after
/// `advance` returns the layer of depth d, these are the layers of depths d+1, d+2 and d+3.
pub(super) struct Pending<L> {
    layers: [Layer<L>; 3],
    /// The labels are pruned when there are more than this.
    limit: usize,
}

impl<L: PendingLabel + Send> Pending<L> {
    pub fn new() -> Self {
        Self {
            layers: [0, 1, 2].map(Layer::new),
            limit: LARGE_PENDING_LABELS,
        }
    }

    /// The next `advance` returns a label without an action.
    pub fn push(&mut self, label: L) -> Result<(), TryReserveError> {
        let steps = label.action().map_or(1, ActionCombo::steps);
        self.layers[usize::from(steps) - 1].push(label)
    }

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    pub fn count(&self) -> usize {
        self.layers.iter().map(|layer| layer.count()).sum()
    }

    pub fn waiting(&self) -> bool {
        self.count() > 0
    }

    /// The depth of the layer that `advance` returns next.
    pub fn next_depth(&self) -> u16 {
        self.layers[0].depth
    }

    pub fn advance(&mut self) -> Layer<L> {
        let last = Layer::new(self.next_depth() + 3);
        let next = std::mem::replace(&mut self.layers[0], last);
        self.layers.rotate_left(1);
        next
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
            let labels = std::mem::replace(layer, Layer::new(layer.depth));
            *layer = labels.prune(rule)?.reopen();
        }
        self.limit = LARGE_PENDING_LABELS.max(2 * self.count());
        Ok(())
    }
}
