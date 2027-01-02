//! A table of bounds from one function, which says what the table sees when it looks at a craft.
//! `dp_tables` knows no game. This layer plays the actions, merges the crafts with equal reduced states
//! and builds the graph.
mod actions;
mod buffs;
mod explore;
mod pooled;

use crate::actions::finish_combo;
pub(super) use actions::MergedStep;
pub(super) use buffs::Representative;
pub(super) use explore::{Edge, Explorer, Setup};
pub(super) use pooled::{PooledEdge, pooled_graph};
use raphael_sim::{
    Action, ActionImpl, Combo, Condition, Effects, Settings, SimulationState, SpecialQualityState,
    StellarSteadyHand,
};
use tropical_algebra::number::Number;

/// What a table sees when it looks at a craft.
///
/// The function can use `if` on the buffs. The other quantities of a craft can only be added with
/// weights that are the same for all crafts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReducedState {
    /// Crafts with equal `buffs` share their cells.
    pub buffs: Effects,
    /// What the craft can still spend.
    pub budget: i32,
    /// What the craft must still reach. At most 0 at the end.
    pub needs: i32,
    /// What the craft has. For a `ContourTable`, this must be in points of quality, and at the end at
    /// least the quality of the craft.
    pub value: i32,
}

/// The one set of buffs that represents a reduced state in Horizon's graph. Choosing the wrong set
/// can invalidate the bounds. Contour searches for its own representatives.
pub type RepresentativeOf<'a> = &'a (dyn Fn(Effects) -> Effects + Sync);

/// Larger steps make the table smaller and the bounds looser.
#[derive(Clone, Copy, Debug)]
pub struct Rounding {
    pub budget: i32,
    pub needs: i32,
}

/// The weights of each quantity in the budget, the needs and the value.
pub(super) type Weights = Amounts<[i32; 3]>;

pub(super) fn numbers(reduced: ReducedState) -> [i32; 3] {
    [reduced.budget, reduced.needs, reduced.value]
}

/// What the amounts add to the budget, the needs and the value.
#[inline]
pub(super) fn weigh<N: Number>(weights: &Weights, amounts: Amounts<N>) -> [N; 3] {
    let weights = weights.to_array();
    let amounts = amounts.to_array();
    std::array::from_fn(|k| {
        let weighed = amounts.iter().zip(&weights);
        weighed.fold(N::splat(0), |sum, (&amount, weight)| {
            sum + amount * weight[k]
        })
    })
}

fn weights_at(reduce: &impl Fn(&Craft) -> ReducedState, buffs: Effects) -> Weights {
    let constant = numbers(reduce(&Craft::empty(buffs)));
    Amounts::from_array(std::array::from_fn(|i| {
        let mut amounts = [0; 6];
        amounts[i] = 1;
        let one = numbers(reduce(&Craft::new(buffs, Amounts::from_array(amounts))));
        std::array::from_fn(|k| one[k] - constant[k])
    }))
}

pub(super) fn round_up(amount: i32, step: i32) -> i32 {
    (amount.max(0) + step - 1).div_euclid(step)
}

/// A number for each quantity of a `Craft`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Amounts<T> {
    pub cp: T,
    pub durability: T,
    pub progress_left: T,
    pub quality: T,
    pub quality_left: T,
    pub steps_left: T,
}

impl<T: Copy> Amounts<T> {
    fn from_array(
        [
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        ]: [T; 6],
    ) -> Self {
        Self {
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        }
    }

    /// In the order of `from_array`.
    #[inline]
    fn to_array(self) -> [T; 6] {
        let Self {
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        } = self;
        [
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Craft {
    /// Without Manipulation, which is part of `durability`.
    pub buffs: Effects,
    pub cp: i32,
    /// What the craft can still spend without another repair, in units of 5 points. This counts the
    /// turns of Manipulation that are left, and what the last action can overdraw.
    pub durability: i32,
    pub progress_left: i32,
    pub quality: i32,
    /// The part of max quality that is missing.
    pub quality_left: i32,
    pub steps_left: i32,
}

/// More steps than any craft takes, for a table that does not count them.
pub const UNCOUNTED: i32 = 1000;

impl Craft {
    fn new(buffs: Effects, amounts: Amounts<i32>) -> Self {
        let Amounts {
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        } = amounts;
        Self {
            buffs,
            cp,
            durability,
            progress_left,
            quality,
            quality_left,
            steps_left,
        }
    }

    pub fn empty(buffs: Effects) -> Self {
        Self::new(buffs, Amounts::default())
    }

    /// `steps_left` counts only for a table that counts steps.
    pub fn from_simulation(settings: &Settings, state: &SimulationState, steps_left: i32) -> Self {
        // Manipulation cannot restore durability on the last step.
        let turns = i32::from(state.effects.manipulation()).min((steps_left - 1).max(0));
        Self {
            buffs: state.effects.with_manipulation(0),
            cp: state.cp.into(),
            durability: i32::from(state.durability.div_ceil(5)) + 1 + turns,
            progress_left: i32::from(settings.max_progress) - i32::from(state.progress),
            quality: state.quality.into(),
            quality_left: i32::from(settings.max_quality) - i32::from(state.quality),
            steps_left,
        }
    }
}

/// The buffs, and how much quality the craft lacks if its last touch was Poor. This is an index into
/// `Setup::unreliable_levels`. A table takes the worse one of the two levels next to that of a craft.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Template {
    pub buffs: Effects,
    pub unreliable_level: u8,
}

impl Template {
    /// A move that costs nothing or gives budget back uses up a turn, a combo, unreliable quality
    /// or a charge of Stellar Steady Hand. A charge counts as more than the three turns that it
    /// gives.
    pub fn turns_left(&self) -> u16 {
        let buffs = self.buffs;
        let guard = match buffs.special_quality_state() {
            SpecialQualityState::AdversarialGuard2 => 2,
            SpecialQualityState::AdversarialGuard => 1,
            SpecialQualityState::Normal | SpecialQualityState::Forbidden => 0,
        };
        let turns = (buffs.waste_not())
            .max(buffs.innovation())
            .max(buffs.veneration())
            .max(buffs.stellar_steady_hand());
        u16::from(turns)
            + u16::from(buffs.combo() != Combo::None)
            + guard
            + u16::from(self.unreliable_level > 0)
            + (1 + u16::from(StellarSteadyHand::EFFECT_SET_MASK.stellar_steady_hand()))
                * u16::from(buffs.stellar_steady_hand_charges())
    }
}

const CP: i32 = 2000;
const DURABILITY: i32 = 100;

/// The most amounts of `unreliable_quality` that a table can tell apart.
pub(super) const MOST_UNRELIABLE_LEVELS: usize = 5;

/// The amounts of `unreliable_quality` that a table tells apart. The first one is 0. In adversarial
/// mode the last one is `u16::MAX`, so every amount is one of them or between two of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnreliableLevels {
    /// In ascending order. The places from `count` on are `u16::MAX`.
    pub values: [u16; MOST_UNRELIABLE_LEVELS],
    pub count: usize,
}

impl UnreliableLevels {
    /// The amounts without adversarial mode.
    pub const NONE: Self = Self {
        values: [0, u16::MAX, u16::MAX, u16::MAX, u16::MAX],
        count: 1,
    };

    pub const NONE_AND_ANY: Self = Self {
        values: [0, u16::MAX, u16::MAX, u16::MAX, u16::MAX],
        count: 2,
    };

    /// Tell `unreliable` apart too.
    ///
    /// # Panics
    ///
    /// Panics if there are already `MOST_UNRELIABLE_LEVELS` others.
    #[must_use]
    pub fn with(mut self, unreliable: u16) -> Self {
        let level = self.values().partition_point(|&p| p < unreliable);
        if self.values[level] != unreliable {
            assert!(self.count < MOST_UNRELIABLE_LEVELS, "too many levels");
            self.values[level..].rotate_right(1);
            self.values[level] = unreliable;
            self.count += 1;
        }
        self
    }

    pub fn values(&self) -> &[u16] {
        &self.values[..self.count]
    }

    /// The first level that is at least `unreliable`. A search would be hard to predict.
    #[inline]
    pub fn level(&self, unreliable: i32) -> usize {
        let lower = self
            .values
            .map(|other| usize::from(i32::from(other) < unreliable));
        lower.into_iter().sum()
    }

    /// The one or two levels next to `unreliable`, and the quality of each case above that of the
    /// craft.
    #[inline]
    pub fn cases(&self, unreliable: u16) -> [(u8, i32); 2] {
        let level = self.level(unreliable.into());
        if self.values[level] == unreliable {
            return [(level as u8, 0); 2];
        }
        let more = i32::from(unreliable - self.values[level - 1]);
        [(level as u8 - 1, more), (level as u8, 0)]
    }
}

fn play(
    settings: &Settings,
    mut state: SimulationState,
    combo: &[Action],
) -> Option<SimulationState> {
    for &action in combo {
        state = state.use_action(action, Condition::Normal, settings).ok()?;
    }
    Some(finish_combo(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_are_sorted_and_keep_both_ends() {
        let levels = UnreliableLevels::NONE_AND_ANY;
        assert_eq!(levels.values(), [0, u16::MAX]);
        assert_eq!(levels.with(0).with(u16::MAX), levels);
        let levels = levels.with(20).with(10).with(20).with(30);
        assert_eq!(levels.values(), [0, 10, 20, 30, u16::MAX]);
        assert_eq!(levels.with(10), levels);
        assert_eq!(levels.cases(20), [(2, 0); 2]);
        assert_eq!(levels.cases(25), [(2, 5), (3, 0)]);
        assert_eq!(levels.cases(40), [(3, 10), (4, 0)]);
    }
}
