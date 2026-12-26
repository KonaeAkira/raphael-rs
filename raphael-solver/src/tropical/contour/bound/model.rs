use super::strip::W;
use crate::actions::ActionCombo;
use crate::tropical::CheckedSettings;
use crate::tropical::contour::policy;
use crate::tropical::graph::{NodeId, Outcome, Relaxation, Step};
use crate::tropical::label_list::append;
use crate::tropical::number::{Number, durability_units};
use crate::tropical::repair::Repair;
use raphael_sim::*;
use std::collections::TryReserveError;

#[derive(Clone, Copy)]
pub(super) struct Grid {
    pub(super) cp_step: i32,
    pub(super) progress_scale: i32,
}

/// The values of `Grid::progress_scale` to try. After `policy::WIDTHS`, each one is twice as large
/// as the one before. With the last one, the demand of `max_progress` is below `W`. A strip has at
/// least `W` columns, so wider columns would not make the table smaller.
///
/// The loop ends, because `CheckedSettings` ensures that `base_progress` is positive.
pub(super) fn widths(settings: CheckedSettings) -> Result<Vec<i32>, TryReserveError> {
    let sim = &settings.simulator_settings;
    let mut widths = Vec::new();
    append(&mut widths, &policy::WIDTHS)?;
    let [.., mut width] = policy::WIDTHS;
    // The products are largest at this width. After a doubling they are below
    // `2 * 1000 * max_progress`.
    const {
        let [.., widest] = policy::WIDTHS;
        assert!((W as i64 - 1) * u16::MAX as i64 * widest as i64 <= i32::MAX as i64);
        assert!(2 * 1000 * u16::MAX as i64 <= i32::MAX as i64);
    }
    while (W as i32 - 1) * i32::from(sim.base_progress) * width < 1000 * i32::from(sim.max_progress)
    {
        width *= 2;
        append(&mut widths, &[width])?;
    }
    Ok(widths)
}

/// The width of the progress columns of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tropical) enum ColumnWidth {
    /// One of `policy::WIDTHS`.
    Narrow,
    /// Wider than `policy::WIDTHS`. The table removes fewer labels, and its bound of the initial
    /// state is often the quality cap even if the cap is out of reach.
    Wide,
}

impl Grid {
    pub(super) fn column_width(self) -> ColumnWidth {
        let [.., widest] = policy::WIDTHS;
        if self.progress_scale <= widest {
            ColumnWidth::Narrow
        } else {
            ColumnWidth::Wide
        }
    }
}

/// A state with a budget of `C` units is in layer `floor((C + phase) / m) + offset` of its node,
/// where `m` is the number of units per layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Potential {
    pub(super) phase: i32,
    pub(super) offset: i32,
}

#[derive(Clone, Copy)]
pub(super) struct Budget {
    // Units are five durability points. Extra credit offsets repair overpricing.
    // A state rounds its durability up. Every cost is a multiple of 5, so this keeps
    // each real path and can only raise the progress of a final Groundwork.
    num: i32,
    den: i32,
    pub(super) grid: Grid,
    base: i32,
    pub(super) specialists: Specialists,
    credit: Credit,
}

impl Repair {
    fn cheaper(self, other: Option<Self>) -> Self {
        if let Some(r) = other
            && r.units > 0
            && r.cp * self.units < r.units * self.cp
        {
            return r;
        }
        self
    }
}

#[derive(Clone, Copy)]
struct Credit {
    extra: i32,
    refund: i32,
}

impl Credit {
    const NONE: Self = Self {
        extra: 0,
        refund: 1,
    };

    // Bound the excess per repair by extra / refund per spent CP.
    fn cover(self, other: Option<Repair>, num: i32, den: i32) -> Self {
        let Some(r) = other else {
            return self;
        };
        let delta = r.units * num - r.cp * den;
        if delta * self.refund > r.cp * self.extra {
            Self {
                extra: delta,
                refund: r.cp,
            }
        } else {
            self
        }
    }
}

impl Budget {
    pub(super) fn new(sim: &Settings, grid: Grid, specialists: Specialists) -> Self {
        let repairs = Repair::options(sim);
        let mut best = Repair {
            cp: 100,
            units: 1,
            slow: 0,
        };
        for r in repairs {
            best = best.cheaper(r);
        }
        let (num, den) = policy::price(best.cp, best.units);
        assert!(num >= 0 && den > 0 && grid.cp_step > 0 && grid.progress_scale > 0);
        let mut credit = Credit::NONE;
        for r in repairs {
            credit = credit.cover(r, num, den);
        }
        Self {
            num,
            den,
            credit,
            grid,
            base: i32::from(sim.base_progress),
            specialists,
        }
    }
    // With m scaled units per cell, store floor((C + phi_i) / m).
    // Subtract floor((cost + phi_i - phi_j) / m) on each edge.
    // The difference is at least floor((C - cost + phi_j) / m),
    // also for signed refunds. Nonnegative phases cover a terminal
    // step that spends the last unit. An integer offset is added later.
    pub(super) fn cost(self, cp: i32, d: i32, shift: i32) -> i32 {
        (cp * self.den + d * self.num + shift).div_euclid(self.grid.cp_step * self.den)
    }
    /// The least layer of a state with positive durability, before the offset. The durability is at
    /// least one unit, and `account` adds one for a final step that overdraws.
    pub(super) fn min_live_cost(self, phase: i32) -> i32 {
        self.cost(0, 2, phase)
    }
    pub(super) fn phase(self, effects: Effects) -> i32 {
        policy::phase(self.num, effects.inner_quiet()).rem_euclid(self.grid.cp_step * self.den)
    }
    #[inline(always)]
    pub(super) fn demand<N: Number>(self, p: N) -> N {
        let column = self.base * self.grid.progress_scale;
        (p.at_least(0) * 1000 + (column - 1)).quotient(column)
    }

    /// The part of `state` that does not depend on CP or durability.
    pub(super) fn account(self, effects: Effects, potential: Potential) -> Account {
        let units = i32::from(effects.manipulation())
            + if effects.trained_perfection_available() || effects.trained_perfection_active() {
                5
            } else {
                1
            };
        Account {
            // Tricks of the Trade restores 20 CP and needs an active Heart and Soul. The search
            // never reads the bound of a state where it is active, but counting it here makes
            // formal verification easier, because the bound is then correct for every state that
            // the simulator can reach.
            heart_cp: i32::from(TricksOfTheTrade::CP_RESTORE)
                * i32::from(effects.heart_and_soul_available() || effects.heart_and_soul_active()),
            scaled: self.specialists.credit(effects) * self.den
                + units * self.num
                + potential.phase,
            offset: potential.offset,
        }
    }

    #[inline(always)]
    pub(super) fn layer<N: Number>(self, cp: N, durability: N, account: Account) -> N {
        let Credit { extra, refund } = self.credit;
        let extra = ((cp + account.heart_cp) * extra).quotient(refund);
        let scaled =
            cp * self.den + durability_units(durability) * self.num + extra + account.scaled;
        scaled.quotient(self.grid.cp_step * self.den) + account.offset
    }

    #[inline(always)]
    pub(super) fn state(self, s: SimulationState, potential: Potential) -> i32 {
        let account = self.account(s.effects, potential);
        self.layer(i32::from(s.cp), i32::from(s.durability), account)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Account {
    heart_cp: i32,
    scaled: i32,
    offset: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Specialists {
    Exact,
    Priced {
        heart_and_soul: bool,
        quick_innovation: bool,
    },
}

impl Specialists {
    pub(super) fn priced(sim: &Settings) -> Option<Self> {
        let initial = Effects::initial(sim);
        let heart_and_soul = initial.heart_and_soul_available();
        let quick_innovation = initial.quick_innovation_available();
        (heart_and_soul || quick_innovation).then_some(Self::Priced {
            heart_and_soul,
            quick_innovation,
        })
    }

    // Add credit for each unused action and charge the same amount on its
    // transition. The extra credit stays nonnegative along every legal suffix.
    fn credit(self, effects: Effects) -> i32 {
        match self {
            Self::Exact => 0,
            Self::Priced { .. } => {
                policy::HEART_PRICE * i32::from(effects.heart_and_soul_available())
                    + policy::INNOVATION_PRICE * i32::from(effects.quick_innovation_available())
            }
        }
    }

    fn charge(self, action: ActionCombo) -> i32 {
        if self == Self::Exact {
            return 0;
        }
        // Backloaded progress clears Quick Innovation without using it.
        // Only the activating action incurs a charge.
        action
            .actions()
            .iter()
            .map(|a| match a {
                Action::HeartAndSoul => policy::HEART_PRICE,
                Action::QuickInnovation => policy::INNOVATION_PRICE,
                _ => 0,
            })
            .sum()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialOrd, Ord, PartialEq, Eq)]
pub(super) struct Edge {
    pub(super) child: NodeId,
    pub(super) cp: i32,
    pub(super) progress: i32,
    pub(super) dur: i32,
    pub(super) quality: i32,
}

impl Relaxation for Specialists {
    type Edge = Edge;

    fn key(self, mut e: Effects) -> Effects {
        if let Self::Priced {
            heart_and_soul,
            quick_innovation,
        } = self
        {
            e.set_heart_and_soul_available(heart_and_soul);
            e.set_quick_innovation_available(quick_innovation);
        }
        e
    }

    fn edge(self, step: Step, outcome: Outcome<NodeId>) -> Edge {
        Edge {
            child: outcome.child,
            cp: step.cp + self.charge(step.action),
            progress: step.progress,
            dur: step.dur,
            quality: i32::from(outcome.quality),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    #[test]
    fn shifted_budget_covers_refunds_and_zero_balance() {
        for step in [1, 2] {
            let b = Budget {
                num: 17,
                den: 2,
                grid: Grid {
                    cp_step: step,
                    progress_scale: 300,
                },
                base: 100,
                credit: Credit::NONE,
                specialists: Specialists::Exact,
            };
            let m = step * b.den;
            for i in 0..m {
                for j in 0..m {
                    for cp in [-20, 0, 7, 18, 25] {
                        for d in 0..=4 {
                            let raw = cp * b.den + d * b.num;
                            for c in raw.max(0)..=raw.max(0) + m {
                                let next = (c + i) / m - b.cost(cp, d, i - j);
                                assert!(next >= (c - raw + j) / m);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_widths_double_until_the_columns_fit_in_one_block() {
        let mut s = settings(&[Action::BasicSynthesis]);
        for base in [1, 7, 300, u16::MAX] {
            for max in [1, 6_600, u16::MAX] {
                let sim = &mut s.simulator_settings;
                (sim.base_progress, sim.max_progress) = (base, max);
                let widths = widths(CheckedSettings::new(s).unwrap()).unwrap();
                let columns =
                    |width: i32| (1000 * u64::from(max)).div_ceil(u64::from(base) * width as u64);
                let (first, wider) = widths.split_at(policy::WIDTHS.len());
                assert_eq!(first, policy::WIDTHS);
                assert!(columns(widths[widths.len() - 1]) < W as u64);
                for (before, &width) in widths[first.len() - 1..].iter().zip(wider) {
                    assert!(width == 2 * before && columns(*before) >= W as u64);
                }
                for &progress_scale in &widths {
                    let grid = Grid {
                        cp_step: 1,
                        progress_scale,
                    };
                    let narrow = grid.column_width() == ColumnWidth::Narrow;
                    assert_eq!(narrow, first.contains(&progress_scale));
                }
            }
        }
    }

    #[test]
    fn budget_and_demand_match_integer_division() {
        let mut rng = StdRng::seed_from_u64(0);
        let mut sim = settings(&[]).simulator_settings;
        for actions in [
            ActionMask::all(),
            ActionMask::all().remove(Action::ImmaculateMend),
            ActionMask::all().remove(Action::Manipulation),
            ActionMask::none().add(Action::MasterMend),
            ActionMask::none(),
        ] {
            sim.allowed_actions = actions;
            for max_durability in [1, 10, 37, 100] {
                sim.max_durability = max_durability;
                sim.base_progress = rng.random_range(1..=9999);
                let mut s = settings(&[]);
                s.simulator_settings = sim;
                s.simulator_settings.max_progress = u16::MAX;
                let widths = widths(CheckedSettings::new(s).unwrap()).unwrap();
                for (cp_step, progress_scale) in policy::QUANTA
                    .into_iter()
                    .flat_map(|q| widths.iter().map(move |&w| (q, w)))
                {
                    let grid = Grid {
                        cp_step,
                        progress_scale,
                    };
                    let specialists = Specialists::priced(&sim).unwrap_or(Specialists::Exact);
                    for specialists in [Specialists::Exact, specialists] {
                        let budget = Budget::new(&sim, grid, specialists);
                        for _ in 0..1000 {
                            let effects = Effects::new()
                                .with_inner_quiet(rng.random_range(0..=10))
                                .with_manipulation(rng.random_range(0..=8))
                                .with_trained_perfection_available(rng.random())
                                .with_heart_and_soul_available(rng.random())
                                .with_heart_and_soul_active(rng.random())
                                .with_quick_innovation_available(rng.random());
                            let state = SimulationState {
                                cp: rng.random_range(0..=2000),
                                durability: rng.random_range(0..=max_durability),
                                effects,
                                ..SimulationState::new(&sim)
                            };
                            let phase = budget.phase(effects);
                            let offset = rng.random_range(0..100);
                            let perfection = 4 * i32::from(effects.trained_perfection_available());
                            let units = i32::from(state.durability.div_ceil(5) + 1)
                                + i32::from(effects.manipulation())
                                + perfection;
                            let cp = i32::from(state.cp);
                            let heart = effects.heart_and_soul_available()
                                || effects.heart_and_soul_active();
                            let all = cp + 20 * i32::from(heart);
                            let expected = budget.cost(
                                cp + specialists.credit(effects),
                                units,
                                all * budget.credit.extra / budget.credit.refund + phase,
                            );
                            let potential = Potential { phase, offset };
                            let layer = budget.state(state, potential);
                            assert_eq!(layer, expected + offset, "{state:?}");
                            let least = SimulationState {
                                cp: 0,
                                durability: 1,
                                effects: Effects::new().with_inner_quiet(effects.inner_quiet()),
                                ..state
                            };
                            assert_eq!(
                                budget.state(least, potential),
                                budget.min_live_cost(phase) + offset
                            );
                        }
                        let column = u32::from(sim.base_progress) * progress_scale as u32;
                        for progress in 0..=u16::MAX {
                            let expected = (u32::from(progress) * 1000).div_ceil(column);
                            assert_eq!(budget.demand(i32::from(progress)), expected as i32);
                        }
                    }
                }
            }
        }
    }
}
