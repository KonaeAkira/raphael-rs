//! The labels of one depth that wait for expansion. Both searches sort a layer to remove
//! the dominated labels. `Layer` splits it into groups, so that sorting copies only a part.
use raphael_sim::Effects;
use rayon::prelude::*;

use super::label_list::LabelList;

const GROUPS: usize = 16;
const _: () = assert!(GROUPS.is_power_of_two());

/// Sorting copies a group. The groups have similar sizes, so the extra memory is about a
/// quarter of a layer.
const GROUPS_AT_ONCE: usize = 4;

/// Most layers are small. Giving their groups to other threads would take longer than the work.
const SMALL_LAYER: usize = 1 << 15;

pub(super) trait HasEffects {
    fn effects(&self) -> Effects;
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
    groups: [LabelList<L>; GROUPS],
}

impl<L> Default for Layer<L> {
    fn default() -> Self {
        Self {
            groups: Default::default(),
        }
    }
}

impl<L: HasEffects + Send> Layer<L> {
    pub fn push(&mut self, label: L) {
        self.groups[EffectsKey::new(label.effects()).group()].push(label);
    }

    pub fn count(&self) -> usize {
        self.groups.iter().map(LabelList::count).sum()
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool + Sync) {
        self.for_each_group(|group| {
            for chunk in &mut group.chunks {
                chunk.retain(&keep);
            }
        });
    }

    /// Call `prune` for each group. `prune` may only reorder and remove labels, and may
    /// compare only labels with the same effects.
    pub fn prune(&mut self, prune: impl Fn(&mut Vec<L>) + Sync) {
        self.for_each_group(|group| {
            let mut labels = std::mem::take(group).into_vec();
            prune(&mut labels);
            // `prune` often removes more than half of the labels. Free that memory before the
            // same thread copies the next group.
            labels.shrink_to_fit();
            *group = labels.into();
        });
    }

    fn for_each_group(&mut self, change: impl Fn(&mut LabelList<L>) + Sync) {
        let small = self.count() <= SMALL_LAYER;
        for groups in self.groups.chunks_mut(GROUPS_AT_ONCE) {
            if small {
                groups.iter_mut().for_each(&change);
            } else {
                groups.par_iter_mut().for_each(&change);
            }
        }
    }

    pub fn into_groups(self) -> [Vec<L>; GROUPS] {
        self.groups.map(LabelList::into_vec)
    }
}
