//! The function of Horizon's tables, and the parts of it that a lookup needs without a reduced state.
use super::{Craft, ReducedState};
use crate::utils::maximum_muscle_memory_utilization;
use raphael_sim::{ActionImpl, Effects, GreatStrides, Settings};
use tropical_algebra::number::Number;

/// The deficit that is the demand. The other one is the reward.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Axis {
    Progress,
    Quality,
}

/// How actions and crafts look to the price tables: steps are the budget. The deficit on one axis is
/// the demand, and the other one is the reward.
#[derive(Clone, Copy)]
pub struct Terms {
    pub axis: Axis,
    /// The needs of a reduced state that are one unit of demand.
    pub base: i32,
    /// The most progress that Muscle Memory can add.
    muscle_memory: i32,
}

impl Terms {
    pub fn new(sim: &Settings, axis: Axis) -> Self {
        let base = match axis {
            Axis::Progress => sim.base_progress,
            Axis::Quality => sim.base_quality,
        };
        Self {
            axis,
            base: 3 * i32::from(base),
            muscle_memory: i32::from(maximum_muscle_memory_utilization(sim)) + 1,
        }
    }

    /// CP, durability and unused actions have prices, which differ from table to table. A lookup adds
    /// what they are worth, so the value here is only the quality or the progress.
    pub fn reduce(self, craft: &Craft) -> ReducedState {
        let mut buffs = craft.buffs;
        let progress_left = craft.progress_left - self.muscle_memory(buffs);
        buffs = buffs
            .with_heart_and_soul_available(false)
            .with_quick_innovation_available(false)
            .with_trained_perfection_active(false)
            .with_trained_perfection_available(false)
            .with_muscle_memory(0)
            .with_stellar_steady_hand_charges(0);
        // More turns of Great Strides are never worse.
        if buffs.great_strides() > 0 {
            buffs.set_great_strides(GreatStrides::EFFECT_SET_MASK.great_strides());
        }
        let (needs, reward) = self.needs_and_reward(progress_left, craft.quality_left);
        ReducedState {
            buffs,
            budget: craft.steps_left,
            needs,
            value: -reward,
        }
    }

    /// The `Source` of `reduce` for a craft that starts with `initial`. A craft that can still use
    /// Heart and Soul, Quick Innovation and all charges has every move of one that cannot. The
    /// reduced state already pays for Muscle Memory, and Trained Perfection must not be allowed.
    pub fn source(buffs: Effects, initial: Effects) -> Effects {
        buffs
            .with_heart_and_soul_available(initial.heart_and_soul_available())
            .with_quick_innovation_available(initial.quick_innovation_available())
            .with_stellar_steady_hand_charges(initial.stellar_steady_hand_charges())
    }

    /// The needs of a reduced state and the reward for an amount of progress and quality.
    #[inline]
    pub fn needs_and_reward<N: Number>(self, progress: N, quality: N) -> (N, N) {
        let (amount, reward) = match self.axis {
            Axis::Progress => (progress, quality),
            Axis::Quality => (quality, progress),
        };
        (amount * 20, reward)
    }

    /// The demand and the reward of an amount of progress and quality.
    ///
    /// A demand is rounded up. The sum of the rounded gains of a macro covers the rounded sum, so no
    /// demand is too high.
    #[inline]
    pub fn project<N: Number>(self, progress: N, quality: N) -> (N, N) {
        let (needs, reward) = self.needs_and_reward(progress, quality);
        ((needs + (self.base - 1)).quotient(self.base), reward)
    }

    /// The demand and the reward of the whole craft.
    pub fn root(self, sim: &Settings) -> (i32, i32) {
        self.project(sim.max_progress.into(), sim.max_quality.into())
    }

    /// Credit for the progress that an active Muscle Memory can still add.
    #[inline]
    pub fn muscle_memory(self, effects: Effects) -> i32 {
        if effects.muscle_memory() > 0 {
            self.muscle_memory
        } else {
            0
        }
    }
}
