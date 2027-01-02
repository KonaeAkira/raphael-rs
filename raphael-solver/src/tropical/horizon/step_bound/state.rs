//! How a craft looks to the price tables, and what a state can still spend.
use crate::tropical::{
    horizon::DEFAULT_HORIZON,
    polyfill::PERFECTION_UNITS,
    state_block::States,
    template_graph::{Craft, MergedStep, ReducedState},
};
use crate::utils::maximum_muscle_memory_utilization;
use raphael_sim::{ActionImpl, Effects, GreatStrides, Settings, SimulationState};
use tropical_algebra::{Binomial, Monomial, number::Number};
use wide::i32x8;

/// The deficit that is the demand. The other one is the reward.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Requirement {
    Progress,
    Quality,
}

impl Requirement {
    // Policy only. A horizon of fully traited Basic Synthesis under
    // Veneration supplies 1.8 base units per step before rounding.
    // For larger demands, take the smaller normalized requirement as the demand.
    pub fn select(sim: &Settings) -> Self {
        if 5 * u32::from(sim.max_progress)
            > 9 * u32::from(DEFAULT_HORIZON) * u32::from(sim.base_progress)
            && u32::from(sim.max_quality) * u32::from(sim.base_progress)
                < u32::from(sim.max_progress) * u32::from(sim.base_quality)
        {
            Self::Quality
        } else {
            Self::Progress
        }
    }
}

/// How actions and crafts look to the price tables: steps are the budget. The deficit that
/// `requirement` names is the demand, and the other one is the reward.
#[derive(Clone, Copy)]
pub struct Terms {
    pub requirement: Requirement,
    /// The needs of a reduced state that are one unit of demand.
    pub base: i32,
    /// The most progress that Muscle Memory can add.
    muscle_memory: i32,
}

impl Terms {
    pub fn new(sim: &Settings, requirement: Requirement) -> Self {
        let base = match requirement {
            Requirement::Progress => sim.base_progress,
            Requirement::Quality => sim.base_quality,
        };
        Self {
            requirement,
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

    pub fn buffs_to_play(buffs: Effects, initial: Effects) -> Effects {
        debug_assert!(!initial.trained_perfection_available());
        buffs
            .with_heart_and_soul_available(initial.heart_and_soul_available())
            .with_quick_innovation_available(initial.quick_innovation_available())
            .with_stellar_steady_hand_charges(initial.stellar_steady_hand_charges())
    }

    /// The needs of a reduced state and the reward for an amount of progress and quality.
    #[inline]
    pub fn needs_and_reward<N: Number>(self, progress: N, quality: N) -> (N, N) {
        let (amount, reward) = match self.requirement {
            Requirement::Progress => (progress, quality),
            Requirement::Quality => (quality, progress),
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

/// What a step changes besides the reduced state. Spent amounts are negative, unlike in the
/// `ResourceUsage` of the stock solver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResourceChange {
    pub(super) reward: i32,
    pub(super) cp: i16,
    /// In units of 5 points.
    pub(super) durability: i16,
    /// 1 for a step without an action. It pays for repairs and Trained Perfection.
    pub(super) waits: i8,
    pub(super) heart_and_soul: i8,
    pub(super) quick_innovation: i8,
    pub(super) charges: i16,
}

impl ResourceChange {
    /// One step in which only turns go down. This also stands for every action that does no more, such
    /// as a repair.
    pub(super) const WAIT: Self = Self {
        reward: 0,
        cp: 0,
        durability: 0,
        waits: 1,
        heart_and_soul: 0,
        quick_innovation: 0,
        charges: 0,
    };

    pub(super) fn new(step: &MergedStep, terms: Terms) -> Self {
        // The quality of the first outcome.
        let change = &step.changes[0];
        let more = |amount: fn(Effects) -> i16| amount(step.after) - amount(step.before);
        let progress = terms.muscle_memory(step.after) - change.progress_left;
        let (_, reward) = terms.needs_and_reward(progress, change.quality);
        // With `backload_progress`, progress also takes Quick Innovation away. That is not a use.
        let quick_innovation = if change.progress_left < 0 {
            0
        } else {
            more(|e| e.quick_innovation_available().into())
        };
        Self {
            reward,
            cp: change.cp as i16,
            durability: change.durability as i16,
            waits: 0,
            heart_and_soul: more(|e| e.heart_and_soul_available().into()) as i8,
            quick_innovation: quick_innovation as i8,
            charges: more(|e| e.stellar_steady_hand_charges().into()),
        }
    }

    /// What the step spends and earns.
    pub(super) fn term(self) -> Term {
        let powers = [
            self.cp.into(),
            self.durability.into(),
            self.waits.into(),
            self.heart_and_soul.into(),
        ];
        Term::new(self.reward, powers)
    }
}

/// The final action can overdraw this many units of durability.
const OVERDRAWN_UNITS: i32 = 1;

// Powers are signed balances of CP, five-point durability units, waits
// and uses of Heart and Soul.
pub(super) type Term<N = i32> = Monomial<4, N>;
pub(super) const CP: Term = Term::variable(0);
pub(super) const DURABILITY: Term = Term::variable(1);
pub(super) const WAIT: Term = Term::variable(2);
pub(super) const HEART_AND_SOUL: Term = Term::variable(3);

pub(super) fn optional_perfection() -> Binomial<4> {
    Term::ONE + DURABILITY.powi(PERFECTION_UNITS) / WAIT
}

pub(super) fn perfection_index(effects: Effects) -> usize {
    usize::from(effects.trained_perfection_available())
        | usize::from(effects.trained_perfection_active()) << 1
}

/// The part of `budget` that differs between states with the same effects.
#[derive(Clone, Copy)]
pub(super) struct Resources<N> {
    pub(super) cp: N,
    pub(super) units: N,
}

/// `durability.div_ceil(5)`. This can be 1 too high from 43688, which only loosens a bound.
#[inline]
pub(super) fn durability_units<N: Number>(durability: N) -> N {
    ((durability + 4) * 26215) >> 17
}

impl From<SimulationState> for Resources<i32> {
    fn from(state: SimulationState) -> Self {
        Self {
            cp: state.cp.into(),
            units: durability_units(state.durability.into()),
        }
    }
}

impl From<States> for Resources<i32x8> {
    #[inline]
    fn from(states: States) -> Self {
        Self {
            cp: states.cp,
            units: durability_units(states.durability),
        }
    }
}

impl<N: Number> Resources<N> {
    #[inline]
    pub(super) fn term(self) -> Term<N> {
        let zero = N::splat(0);
        Monomial {
            coefficient: zero,
            powers: [self.cp, self.units, zero, zero],
        }
    }
}

/// The part of `budget` that states with the same effects have in common.
pub(super) fn held(effects: Effects, k: u8) -> Term {
    // Manipulation cannot restore durability on the last action.
    let ticks = effects.manipulation().min(k.saturating_sub(1));
    DURABILITY.powi(OVERDRAWN_UNITS + i32::from(ticks))
        * HEART_AND_SOUL.powi(effects.heart_and_soul_available().into())
}

/// What a state can spend in `k` steps.
pub(super) fn budget(state: SimulationState, k: u8) -> Term {
    Resources::from(state).term() * held(state.effects, k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::{template_graph::check_buffs_to_play, tests::settings};
    use raphael_sim::{Action, ActionMask};

    #[test]
    fn buffs_to_play_have_the_best_steps() {
        for requirement in [Requirement::Progress, Requirement::Quality] {
            for backload_progress in [false, true] {
                let mut sim = settings(&[]).simulator_settings;
                sim.allowed_actions = ActionMask::all().remove(Action::TrainedPerfection);
                sim.stellar_steady_hand_charges = 1;
                sim.backload_progress = backload_progress;
                let terms = Terms::new(&sim, requirement);
                let initial = Effects::initial(&sim);
                check_buffs_to_play(
                    sim,
                    |craft| terms.reduce(craft),
                    |buffs| [Terms::buffs_to_play(buffs, initial)],
                );
            }
        }
    }

    #[test]
    fn projection_matches_integer_division() {
        for requirement in [Requirement::Progress, Requirement::Quality] {
            for base in [1, 7, 100, 333, 1999, 2000] {
                let mut sim = settings(&[Action::BasicSynthesis]).simulator_settings;
                (sim.base_progress, sim.base_quality) = (base, base);
                let terms = Terms::new(&sim, requirement);
                for amount in 0..=2 * u32::from(u16::MAX) {
                    let expected = (amount * 20).div_ceil(3 * u32::from(base)) as i32;
                    let (demand, reward) = match requirement {
                        Requirement::Progress => terms.project(amount as i32, 5),
                        Requirement::Quality => terms.project(5, amount as i32),
                    };
                    assert_eq!((demand, reward), (expected, 5));
                }
            }
        }
    }

    #[test]
    fn durability_units_round_up() {
        for durability in 0..=i32::from(u16::MAX) {
            let expected = (durability as u32).div_ceil(5) as i32;
            let units = durability_units(durability);
            assert!(units == expected || (durability >= 43_688 && units == expected + 1));
        }
    }
}
