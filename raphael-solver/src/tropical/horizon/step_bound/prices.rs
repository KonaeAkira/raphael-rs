//! The prices of a table, and how the next prices follow from the cuts of the tables so far.
use super::state::{
    CP, DURABILITY, HEART_AND_SOUL, ResourceChange, Resources, Term, WAIT, durability_units, held,
    optional_perfection,
};
use crate::tropical::{
    horizon::MAX_HORIZON,
    polyfill::{PERFECTION_UNITS, Repair},
};
use raphael_sim::{ActionImpl, Effects, HeartAndSoul, Manipulation, Settings};
use tropical_algebra::{
    MaxPlus,
    number::Number,
    simplex::{Simplex, Solution, Unsolved},
};

/// Less than the value of every walk. It stays negative with every credit.
pub(super) const NO_WALK: i32 = -1_000_000_000;
pub(super) const UNIT: i32 = 64;
/// A credit of this size keeps `NO_WALK` negative.
pub(super) const LARGEST_CREDIT: i32 = -NO_WALK / 4;

// Prices in units of 1/UNIT reward points. All pruning uses integers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) struct Prices {
    pub(super) cp: i32,
    pub(super) durability: i32,
    pub(super) wait: i32,
    pub(super) heart_and_soul: i32,
}

impl Prices {
    pub(super) fn coordinates(self) -> [i32; 4] {
        [self.cp, self.durability, self.wait, self.heart_and_soul]
    }

    #[inline]
    pub(super) fn value<N: Number>(self, term: Term<N>) -> MaxPlus<N> {
        term.eval(self.coordinates(), UNIT)
    }

    pub(super) fn perfection(self, effects: Effects) -> MaxPlus<i32> {
        if effects.trained_perfection_active() {
            self.value(DURABILITY.powi(PERFECTION_UNITS))
        } else if effects.trained_perfection_available() {
            // Spending the unused ability consumes one credited wait.
            optional_perfection().eval(self.coordinates(), UNIT)
        } else {
            MaxPlus(0)
        }
    }
}

impl Prices {
    pub(super) fn worth(self, change: ResourceChange) -> i32 {
        self.value(change.term()).0
    }
}

pub(super) struct PriceDomain {
    /// The constraints that hold for the prices of every table.
    constraints: Simplex<4>,
    repairs: [Option<Repair>; 3],
    /// The most CP and durability units that `PriceTable::credit` counts.
    largest_budget: [i64; 2],
}

impl PriceDomain {
    pub(super) fn new(sim: &Settings) -> Result<Self, Unsolved> {
        let repairs = Repair::options(sim);
        let mut constraints = Simplex::new();
        // A repair that restores at most m units for c CP requires
        // wait >= m * durability - c * cp. All prices are nonnegative.
        for r in repairs.into_iter().flatten() {
            constraints.forbid(DURABILITY.powi(r.units) / (CP.powi(r.cp) * WAIT))?;
        }
        if !sim.is_action_allowed::<HeartAndSoul>() {
            constraints.forbid(HEART_AND_SOUL)?;
        }
        let full = Resources {
            cp: sim.max_cp.into(),
            units: durability_units(sim.max_durability.into()),
        };
        let most_held = held(Manipulation::EFFECT_SET_MASK, MAX_HORIZON);
        let largest = full.term() * most_held * DURABILITY.powi(PERFECTION_UNITS);
        let [cp, units, ..] = largest.powers;
        Ok(Self {
            constraints,
            repairs,
            largest_budget: [cp.into(), units.into()],
        })
    }

    /// The prices of `solution`, rounded to `1 / UNIT`, or `None` if they are too large.
    pub(super) fn prices(&self, solution: Solution<4>) -> Option<Prices> {
        let x = solution.prices;
        // `v * UNIT` always fits in `i128`, which makes formal verification easier.
        let den = i128::from(solution.denominator);
        let round = |v: i64| i32::try_from((i128::from(v) * i128::from(UNIT) + den / 2) / den).ok();
        let cp = round(x[0])?;
        let durability = round(x[1])?;
        let mut wait = round(x[2])?;
        let heart_and_soul = round(x[3])?;
        if cp > 100_000 || durability > 1_000_000 || heart_and_soul > 9_000_000 {
            return None;
        }
        let [max_cp, max_units] = self.largest_budget;
        let credit = i64::from(cp) * max_cp + i64::from(durability) * max_units;
        if credit > i64::from(LARGEST_CREDIT) {
            return None;
        }
        for r in self.repairs.into_iter().flatten() {
            let gain = i64::from(r.units) * i64::from(durability) - i64::from(r.cp) * i64::from(cp);
            wait = wait.max(i32::try_from(gain).ok()?);
        }
        if wait > 9_000_000 {
            return None;
        }
        Some(Prices {
            cp,
            durability,
            wait,
            heart_and_soul,
        })
    }

    /// The least level that satisfies `constraints` and all `cuts`, and the prices that attain it.
    /// Outside adversarial mode, each cut is a lower bound on the reward.
    pub(super) fn lower(&self, cuts: &[Term]) -> Result<Solution<4>, Unsolved> {
        let mut simplex = self.constraints.clone();
        for &cut in cuts {
            simplex.bound(cut)?;
        }
        Ok(simplex.solution())
    }
}

/// The cuts of the root at one length, also those of tables that were dropped since.
pub(super) struct RootCuts {
    pub(super) length: u8,
    pub(super) terms: Vec<Term>,
}

impl RootCuts {
    pub(super) fn new(length: u8) -> Self {
        Self {
            length,
            terms: Vec::new(),
        }
    }
}

/// The prices that attain `lower`, the least level that the cuts at `length` allow.
pub(super) struct Proposal {
    pub(super) length: u8,
    pub(super) price: Prices,
    pub(super) lower: Solution<4>,
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::tropical::tests::settings;
    use raphael_sim::Action;

    pub(in crate::tropical::horizon::step_bound) fn solution(
        prices: [i64; 4],
        denominator: i32,
    ) -> Solution<4> {
        Solution {
            level: 0,
            prices,
            denominator: denominator.into(),
        }
    }

    #[test]
    fn prices_keep_the_largest_credit() {
        let mut s = settings(&[]);
        s.simulator_settings.max_cp = 15_000;
        let domain = PriceDomain::new(&s.simulator_settings).unwrap();
        let largest = i64::from(LARGEST_CREDIT) / 15_000;
        assert!(domain.prices(solution([largest, 0, 0, 0], UNIT)).is_some());
        assert!(
            domain
                .prices(solution([largest + 1, 0, 0, 0], UNIT))
                .is_none()
        );
    }

    #[test]
    fn kink_between_opposite_marginal_costs() {
        let s = settings(&[]);
        let domain = PriceDomain::new(&s.simulator_settings).unwrap();
        let lower = domain
            .lower(&[Term::new(100, [-2, 0, 0, 0]), Term::new(80, [1, 0, 0, 0])])
            .unwrap();
        assert_eq!(3 * lower.level, 260 * lower.denominator);
        assert_eq!(domain.prices(lower).unwrap().cp, (20 * UNIT + 1) / 3);
    }

    #[test]
    fn kink_between_reuse_and_the_unused_credit() {
        let s = settings(&[Action::HeartAndSoul]);
        let domain = PriceDomain::new(&s.simulator_settings).unwrap();
        // One walk uses Heart and Soul three times, and one never does.
        let lower = domain
            .lower(&[Term::new(100, [0, 0, 0, -2]), Term::new(40, [0, 0, 0, 1])])
            .unwrap();
        assert_eq!(lower.level, 60 * lower.denominator);
        assert_eq!(domain.prices(lower).unwrap().heart_and_soul, 20 * UNIT);
    }
}
