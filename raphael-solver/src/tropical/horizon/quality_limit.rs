//! An upper bound on the quality of any macro, from a table that holds for all crafts.
//!
//! Every resource has a price in quarters of a CP, and each amount of progress has a least cost. Only
//! the rest of the budget can go into quality. `tests` computes the most quality for each budget from
//! the simulator and chooses two lines that are never below it.
//!
//! In adversarial mode a touch gains at most as much as with Normal, so the bound holds there too.
mod table;

use super::{CraftSettings, bound::Verdict};
use crate::tropical::repair::Repair;
use raphael_sim::{HeartAndSoul, QuickInnovation, Settings, TrainedEye};
use table::LIMITS;

/// The lines are checked up to this budget.
const MAX_BUDGET: u64 = 4700;

/// The prices and the lines for the crafters that have the same actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limit {
    first_level: u8,
    last_level: u8,
    heart_and_soul: bool,
    quick_innovation: bool,
    /// The price of one unit of durability. See `repair_price`.
    durability: u16,
    /// What Muscle Memory, Trained Perfection and Heart and Soul can save.
    savings: u16,
    /// `progress_cost` buys at most `progress` thousandths of the base progress.
    progress_cost: u16,
    progress: u16,
    lines: [Line; 2],
}

/// The quality in 400ths of the base quality: `slope * budget - offset`, and at least 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line {
    slope: u16,
    offset: u16,
}

impl Line {
    fn at(self, budget: u64) -> u64 {
        (u64::from(self.slope) * budget).saturating_sub(self.offset.into())
    }
}

/// The least price of a unit of durability among the repairs of the crafter.
fn repair_price(sim: &Settings) -> Option<u16> {
    let repairs = Repair::options(sim).into_iter().flatten();
    let price = repairs.filter_map(|repair| (4 * repair.cp).checked_div(repair.units));
    price.min()?.try_into().ok()
}

/// `Excluded` if no macro of any length finishes the craft and reaches the quality cap. This includes
/// crafts that no macro finishes.
pub(super) fn check_cap(settings: &CraftSettings) -> Verdict {
    let sim = &settings.simulator_settings;
    // The table has no prices for these actions.
    if sim.is_action_allowed::<TrainedEye>() || sim.stellar_steady_hand_charges > 0 {
        return Verdict::Unknown;
    }
    let price = repair_price(sim);
    let heart_and_soul = sim.is_action_allowed::<HeartAndSoul>();
    let quick_innovation = sim.is_action_allowed::<QuickInnovation>();
    let limit = LIMITS.iter().find(|limit| {
        (limit.first_level..=limit.last_level).contains(&sim.job_level)
            && limit.heart_and_soul == heart_and_soul
            && limit.quick_innovation == quick_innovation
            && Some(limit.durability) == price
    });
    let Some(limit) = limit else {
        return Verdict::Unknown;
    };
    // The final action can overdraw one unit of durability.
    let units = sim.max_durability.div_ceil(5) + 1;
    let budget = 4 * u64::from(sim.max_cp)
        + u64::from(limit.durability) * u64::from(units)
        + u64::from(limit.savings);
    let progress_cost = (1000 * u64::from(sim.max_progress) * u64::from(limit.progress_cost))
        .div_ceil(u64::from(sim.base_progress) * u64::from(limit.progress));
    let budget = budget.saturating_sub(progress_cost);
    if budget > MAX_BUDGET {
        return Verdict::Unknown;
    }
    let quality = limit.lines.map(|line| line.at(budget));
    if 400 * u64::from(sim.max_quality) > u64::from(sim.base_quality) * quality[0].max(quality[1]) {
        Verdict::Excluded
    } else {
        Verdict::Unknown
    }
}

#[cfg(test)]
mod tests;
