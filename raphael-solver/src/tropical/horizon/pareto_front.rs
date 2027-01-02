//! The labels of Horizon, and the removal of those that another label dominates.
use super::settings::WasteNotRule;
use crate::{
    actions::ActionCombo,
    tropical::{
        best_quality,
        layer::{PendingLabel, SameDepth, group_by_effects},
        reversed, sort_key,
        trace::Entry,
    },
};
use dp_tables::memory::{Buffer, ChunkList, MemoryBudget, OutOfMemory};
use raphael_sim::{Effects, SimulationState};
use rustc_hash::FxBuildHasher;
use std::{cmp::Reverse, hash::BuildHasher};
use tropical_algebra::Monomial;

#[derive(Clone, Copy)]
pub(super) struct Label {
    pub(super) state: SimulationState,
    /// The number of steps so far that take 3 seconds. The others take 2.
    pub(super) slow_steps: u8,
    pub(super) parent: u32,
    /// `None` for the initial state, which has no parent.
    pub(super) action: Option<ActionCombo>,
}

impl PendingLabel for Label {
    fn state(&self) -> SimulationState {
        self.state
    }

    fn action(&self) -> Option<ActionCombo> {
        self.action
    }

    fn group_effects(&self) -> Effects {
        split_timers(self.state.effects).0
    }

    type Rule = WasteNotRule;

    /// `remove_shorter_timers` needs the most. It has four lists: three of `u32` and one of `bool`.
    /// Its hash table has fewer than 16/7 places for each label, of 9 bytes each. `Pending` has memory
    /// for at least 16 labels, so the rounding in `CountedMap` does not matter.
    const INDEX_BYTES: usize = 3 * size_of::<u32>() + 1 + (16 * 9_usize).div_ceil(7);

    fn prune(
        labels: SameDepth<'_, Self>,
        rule: WasteNotRule,
        memory: &MemoryBudget,
    ) -> Result<Buffer<u32>, OutOfMemory> {
        prune(labels.labels(), rule, memory)
    }
}

/// The turns that are left of the effects that need not be equal in `Label::dominates`.
struct Timers {
    manipulation: u8,
    waste_not: u8,
    great_strides: u8,
    innovation: u8,
    stellar_steady_hand: u8,
}

fn split_timers(effects: Effects) -> (Effects, Timers) {
    let timers = Timers {
        manipulation: effects.manipulation(),
        waste_not: effects.waste_not(),
        great_strides: effects.great_strides(),
        innovation: effects.innovation(),
        stellar_steady_hand: effects.stellar_steady_hand(),
    };
    let others = effects
        .with_manipulation(0)
        .with_waste_not(0)
        .with_great_strides(0)
        .with_innovation(0)
        .with_stellar_steady_hand(0);
    (others, timers)
}

impl Label {
    // A larger progress value can force premature completion. Keep it exact.
    #[cfg(test)]
    fn key(&self) -> (u64, u16, u16) {
        (
            self.state.effects.into_bits(),
            self.state.progress,
            self.state.durability,
        )
    }
    pub(super) fn entry(&self) -> Entry {
        self.action.map(|action| (self.parent, action))
    }
    /// A label is not needed if the term of another label with the same key dominates its term.
    fn term(&self) -> Monomial<3> {
        let best = best_quality(self.state);
        term(self.state.quality, best, self.state.cp, self.slow_steps)
    }
    /// Whether every finish of `other` also works from this label and is not slower. More
    /// durability and more turns of these effects never make a later action worse, but Waste Not
    /// and Innovation can prevent one (see `WasteNotRule` and below). Veneration and Muscle Memory
    /// must be equal, because more progress can finish the craft too early.
    fn dominates(&self, other: &Self, rule: WasteNotRule) -> bool {
        let (effects, timers) = split_timers(self.state.effects);
        let (other_effects, other_timers) = split_timers(other.state.effects);
        // This names every timer, so that none is left out below.
        let Timers {
            manipulation,
            waste_not,
            great_strides,
            innovation,
            stellar_steady_hand,
        } = timers;
        effects == other_effects
            && self.state.progress == other.state.progress
            && self.state.durability >= other.state.durability
            && self.term().dominates(other.term())
            && manipulation >= other_timers.manipulation
            && great_strides >= other_timers.great_strides
            && stellar_steady_hand >= other_timers.stellar_steady_hand
            && waste_not >= other_timers.waste_not
            && (rule == WasteNotRule::MoreIsBetter || waste_not == other_timers.waste_not)
            && innovation >= other_timers.innovation
            // Quick Innovation can be used only without Innovation.
            && (!effects.quick_innovation_available() || innovation == other_timers.innovation)
    }
    /// Whether this unfinished macro can still be better than the finished macro `best`, which has
    /// the same length. It still needs a final synthesis, which is a slow step.
    pub(super) fn may_improve(&self, best: &Self) -> bool {
        self.slow_steps < best.slow_steps
    }
    /// Whether this finished macro is better than `other`, which has the same length.
    pub(super) fn faster_than(&self, other: &Self) -> bool {
        let score = |v: &Self| (v.slow_steps, Reverse(v.state.quality));
        score(self) < score(other)
    }
}

fn term(quality: u16, best_quality: u32, cp: u16, slow_steps: u8) -> Monomial<3> {
    let powers = [cp.into(), best_quality as i32, -i32::from(slow_steps)];
    Monomial::new(quality.into(), powers)
}

// In each key group all earlier labels have at least as much CP.
// At equal CP, fewer slow steps win first, then greater quality.
// No later label can strictly dominate an earlier one.
fn prune(
    labels: &ChunkList<Label>,
    rule: WasteNotRule,
    memory: &MemoryBudget,
) -> Result<Buffer<u32>, OutOfMemory> {
    let (mut entries, effects) =
        group_by_effects(labels, |effects| effects, SortEntry::new, memory)?;
    // The loops are faster with a slice, because the address of a slice stays in a register.
    let order = &mut *entries;
    let slowest = order.iter().map(|x| x.slow_steps()).max();
    let slowest = usize::from(slowest.unwrap_or(0));
    // best[t] is one more than the greatest quality of the earlier labels of this group with at
    // most t slow steps, or zero if there are none.
    let mut best = [0u32; u8::MAX as usize + 1];
    let mut used = 0;
    let mut fingerprints = memory.buffer(order.len())?;
    for (effects, range) in effects {
        order[range.clone()].sort_unstable();
        let first = used;
        let mut group = used;
        for i in range {
            let x = order[i];
            if used == group
                || order[used - 1].progress_and_durability() != x.progress_and_durability()
            {
                group = used;
                best[..=slowest].fill(0);
            }
            let t = usize::from(x.slow_steps());
            let q = 1 + u32::from(x.quality());
            // `best` holds only `quality`, which is enough to dominate a label without
            // `unreliable_quality`. For the others, look for one label that dominates both.
            if best[t] >= q
                && (x.unreliable_quality() == 0
                    || (order[group..used].iter().rev()).any(|y| y.term().dominates(x.term())))
            {
                continue;
            }
            for y in &mut best[t..=slowest] {
                if *y >= q {
                    break;
                }
                *y = q;
            }
            order[used] = x;
            used += 1;
        }
        fingerprints.extend(order[first..used].iter().map(|x| x.fingerprint(effects)));
    }
    let mut kept = memory.collect(order[..used].iter().map(|x| x.index()))?;
    // Free this memory before the next step allocates.
    drop(entries);
    // Without memory for this step, all labels stay.
    let _ = remove_shorter_timers(labels, &mut kept, &fingerprints, rule, memory);
    Ok(kept)
}

/// The fields of a label that `prune` compares, in the order of the sort, and the index of the
/// label. `prune` reads these numbers instead of the labels, which are twice as large.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct SortEntry(u128);

impl SortEntry {
    fn new(label: &Label, index: u32) -> Self {
        let state = &label.state;
        let key = sort_key([
            state.progress,
            state.durability,
            reversed(state.cp),
            label.slow_steps.into(),
        ]);
        let quality = [state.quality, state.unreliable_quality].map(reversed);
        let quality = sort_key([0, 0, quality[0], quality[1]]);
        Self(u128::from(key) << 64 | u128::from(quality) << 32 | u128::from(index))
    }

    /// See `Label::term`.
    fn term(self) -> Monomial<3> {
        let best = u32::from(self.quality()) + u32::from(self.unreliable_quality());
        term(self.quality(), best, self.cp(), self.slow_steps())
    }

    fn progress_and_durability(self) -> u32 {
        (self.0 >> 96) as u32
    }

    fn cp(self) -> u16 {
        reversed((self.0 >> 80) as u16)
    }

    fn slow_steps(self) -> u8 {
        (self.0 >> 64) as u8
    }

    fn quality(self) -> u16 {
        reversed((self.0 >> 48) as u16)
    }

    fn unreliable_quality(self) -> u16 {
        reversed((self.0 >> 32) as u16)
    }

    fn index(self) -> u32 {
        self.0 as u32
    }

    /// Labels that differ only in their durability and timers have the same fingerprint. `effects`
    /// are those of the label.
    fn fingerprint(self, effects: Effects) -> u32 {
        const DURABILITY: u128 = 0xffff << 96;
        let effects = split_timers(effects).0.into_bits();
        let numbers = (self.0 & !DURABILITY) >> 32;
        FxBuildHasher.hash_one((effects, (numbers >> 32) as u64, numbers as u32)) as u32
    }
}

/// Remove the index of each label that differs from another one of `kept` only in durability and
/// timers and is dominated by it. Comparing labels with different CP or quality too would take much
/// longer and remove few more. If there is no memory, `kept` does not change.
///
/// The labels of `kept` must be different, and sorted by effects and then by durability. Labels
/// with more turns have greater effects, so only a later label can dominate an earlier one.
fn remove_shorter_timers(
    labels: &ChunkList<Label>,
    kept: &mut Buffer<u32>,
    fingerprints: &[u32],
    rule: WasteNotRule,
    memory: &MemoryBudget,
) -> Result<(), OutOfMemory> {
    const NONE: u32 = u32::MAX;
    let len = kept.len();
    debug_assert_eq!(len, fingerprints.len());
    // The last label with each fingerprint, and for each label the one before it. Dominated labels
    // are left out.
    let mut last = memory.map(len)?;
    let mut previous = memory.buffer(len)?;
    let mut dominated = memory.buffer(len)?;
    previous.resize(len, NONE);
    dominated.resize(len, false);
    let (previous, dominated, indices) = (&mut *previous, &mut *dominated, &**kept);
    let label = |i: u32| labels.get(indices[i as usize] as usize);
    for (&fingerprint, i) in fingerprints.iter().zip(0..) {
        let (mut newer, mut other) = (i, last.insert(fingerprint, i)?.unwrap_or(NONE));
        previous[i as usize] = other;
        while other != NONE {
            let (x, y) = (label(i), label(other));
            let older = previous[other as usize];
            debug_assert!(y.term() != x.term() || !y.dominates(x, rule));
            if x.dominates(y, rule) {
                dominated[other as usize] = true;
                previous[newer as usize] = older;
            } else {
                newer = other;
            }
            other = older;
        }
    }
    let mut used = 0;
    for i in 0..len {
        if !dominated[i] {
            kept[used] = kept[i];
            used += 1;
        }
    }
    kept.truncate(used);
    Ok(())
}

#[cfg(test)]
mod tests;
