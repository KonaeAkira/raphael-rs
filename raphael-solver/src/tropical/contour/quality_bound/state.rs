//! How a craft looks to this bound.
use crate::tropical::{
    polyfill::{self, Repair},
    template_graph::{Craft, ReducedState},
};
use crate::utils::maximum_muscle_memory_utilization;
use raphael_sim::{ActionImpl, Effects, GreatStrides, Settings};
use std::iter;

/// Half CP in one CP. Most actions spend durability in pairs of 5 points, and prices in half CP can
/// make their costs whole.
const UNITS_PER_CP: i32 = 2;
/// CP for one step of the budget. Steps of 1 CP give a tighter bound but take twice as long to fill.
/// With them, 4,411 crafts that fill a table took 20% longer to solve.
pub(super) const CP_STEP: i32 = 2;
const BUDGET_STEP: i32 = CP_STEP * UNITS_PER_CP;
// CP for each use, because the table does not count the uses. Heart and Soul must cost more than the
// 20 CP that Tricks of the Trade restores. Both were chosen by measurement.
const HEART_AND_SOUL: i32 = 34;
const QUICK_INNOVATION: i32 = 8;
const TRICKS_CP: i32 = polyfill::TRICKS_OF_THE_TRADE_CP as i32;
const _: () = assert!(HEART_AND_SOUL > TRICKS_CP);

/// What 5 points of durability cost if the cheapest repair restores them.
#[derive(Clone, Copy, Debug)]
struct DurabilityPrice {
    /// In half CP, rounded.
    price: i32,
    /// At the rounded price, a repair can restore more than it costs. `extra / per` half CP for each CP
    /// make up for that.
    extra: i32,
    per: i32,
}

impl DurabilityPrice {
    fn new(settings: &Settings) -> Self {
        let repairs = Repair::options(settings);
        let mut cheapest = Repair { cp: 100, units: 1 };
        for repair in repairs.into_iter().flatten() {
            if repair.cp * cheapest.units < cheapest.cp * repair.units {
                cheapest = repair;
            }
        }
        let Repair { cp, units } = cheapest;
        let price = (UNITS_PER_CP * cp + units / 2) / units;
        let (mut extra, mut per) = (0, 1);
        for Repair { cp, units } in repairs.into_iter().flatten() {
            let gain = units * price - UNITS_PER_CP * cp;
            if gain * per > cp * extra {
                (extra, per) = (gain, cp);
            }
        }
        Self { price, extra, per }
    }
}

/// How crafts look to the tables.
#[derive(Clone, Copy)]
pub(super) struct PooledTerms {
    repair: DurabilityPrice,
    /// The most progress that Muscle Memory can add.
    muscle_memory: i32,
}

impl PooledTerms {
    pub(super) fn new(settings: &Settings) -> Self {
        Self {
            repair: DurabilityPrice::new(settings),
            muscle_memory: i32::from(maximum_muscle_memory_utilization(settings)) + 1,
        }
    }

    /// One step of a table's budget, in the unit of `ReducedState::budget`.
    pub(super) fn budget_step(self) -> i32 {
        BUDGET_STEP * self.repair.per
    }

    pub(super) fn reduce(self, craft: &Craft) -> ReducedState {
        let Self {
            repair,
            muscle_memory,
        } = self;
        let mut buffs = craft.buffs;
        let mut durability = craft.durability;
        let mut progress_left = craft.progress_left;
        // Half CP.
        let mut credit = 0;
        let mut tricks = 0;

        // These buffs are worth a fixed amount, so crafts with and without them can share cells.
        if buffs.trained_perfection_available() || buffs.trained_perfection_active() {
            durability += polyfill::PERFECTION_UNITS;
        }
        if buffs.muscle_memory() > 0 {
            progress_left -= muscle_memory;
        }
        if buffs.heart_and_soul_available() {
            credit += UNITS_PER_CP * HEART_AND_SOUL;
        }
        if buffs.quick_innovation_available() {
            credit += UNITS_PER_CP * QUICK_INNOVATION;
        }
        if buffs.heart_and_soul_available() || buffs.heart_and_soul_active() {
            tricks = TRICKS_CP;
        }
        // Most touches spend 10 durability and add a stack, so this keeps their costs on whole steps.
        credit += (2 * repair.price * i32::from(buffs.inner_quiet())) % BUDGET_STEP;

        buffs = buffs
            .with_trained_perfection_available(false)
            .with_trained_perfection_active(false)
            .with_muscle_memory(0)
            .with_heart_and_soul_available(false)
            .with_quick_innovation_available(false);
        // More turns of Great Strides are never worse.
        if buffs.great_strides() > 0 {
            buffs.set_great_strides(GreatStrides::EFFECT_SET_MASK.great_strides());
        }

        let half_cp = UNITS_PER_CP * craft.cp + repair.price * durability + credit;
        ReducedState {
            buffs,
            budget: repair.per * half_cp + repair.extra * (craft.cp + tricks),
            needs: 1000 * progress_left,
            value: craft.quality,
        }
    }

    pub(super) fn buffs_to_play(
        buffs: Effects,
        settings: &Settings,
    ) -> impl Iterator<Item = Effects> + use<> {
        let initial = Effects::initial(settings);
        let all_available = buffs
            .with_heart_and_soul_available(initial.heart_and_soul_available())
            .with_quick_innovation_available(initial.quick_innovation_available());
        let quick_innovation_lost = all_available.with_quick_innovation_available(false);
        let progress_removes_quick_innovation =
            settings.backload_progress && initial.quick_innovation_available();
        iter::once(all_available)
            .chain(progress_removes_quick_innovation.then_some(quick_innovation_lost))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::{template_graph::check_buffs_to_play, tests::settings};
    use raphael_sim::ActionMask;

    #[test]
    fn buffs_to_play_have_the_best_steps() {
        for backload_progress in [false, true] {
            let mut sim = settings(&[]).simulator_settings;
            sim.allowed_actions = ActionMask::all();
            sim.stellar_steady_hand_charges = 1;
            sim.backload_progress = backload_progress;
            let terms = PooledTerms::new(&sim);
            check_buffs_to_play(
                sim,
                |craft| terms.reduce(craft),
                |buffs| PooledTerms::buffs_to_play(buffs, &sim),
            );
        }
    }
}
