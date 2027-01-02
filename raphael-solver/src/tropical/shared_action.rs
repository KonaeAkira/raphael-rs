use super::{CheckedSettings, bound_table::BoundTable, polyfill};
use std::num::NonZeroU8;

use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use raphael_sim::{Action, ActionError, Effects, SimulationState};
use tropical_algebra::number::Number;

const MIN_SHARED_RUN: usize = 6;

const PLENTY: u16 = 10_000;

pub(super) struct SharedAction<P> {
    action: ActionCombo,
    steps: NonZeroU8,
    slow_steps: u8,
    change: Option<StateChange<P>>,
}

pub(super) struct StateChange<P> {
    pub cp: i16,
    pub durability: i16,
    pub progress: u16,
    pub quality: QualityChange,
    pub effects: Effects,
    /// What the table of a bound needs besides the states.
    pub frozen: Option<P>,
    min_durability_before: u16,
    pub max_durability_after: u16,
}

/// How an action changes `quality` and `unreliable_quality`.
#[derive(Clone, Copy)]
pub(super) struct QualityChange {
    gain: u16,
    /// `None` without adversarial mode. `unreliable_quality` is then always 0.
    unreliable: Option<UnreliableChange>,
}

/// What adversarial mode adds to a `QualityChange`. `u` is the `unreliable_quality` of the state.
#[derive(Clone, Copy)]
struct UnreliableChange {
    /// The quality also increases by `min(u, most_recovered)`.
    most_recovered: u16,
    /// `u` becomes `loss + earlier * u`, or 0 if that is negative. `loss` is 0 if `earlier` is
    /// `ParetoFront`, so the result fits in `u16`.
    loss: u16,
    earlier: Earlier,
}

/// What an action does with the `unreliable_quality` from before it. The value is the factor of
/// that quality.
#[derive(Clone, Copy)]
#[repr(i8)]
enum Earlier {
    Subtracted = -1,
    Dropped = 0,
    ParetoFront = 1,
}

impl QualityChange {
    /// `without` is the state after the action if `u` and the quality were 0 before. `with_most` is
    /// the same if `u` was `u16::MAX`, or `None` without adversarial mode. Return `None` if these
    /// two states do not fit the form. They are enough, because every action keeps `u`, drops it or
    /// subtracts it from a new loss.
    fn find(without: SimulationState, with_most: Option<SimulationState>) -> Option<Self> {
        let gain = without.quality;
        let Some(with) = with_most else {
            return Some(Self {
                gain,
                unreliable: None,
            });
        };
        let loss = without.unreliable_quality;
        let earlier = match with.unreliable_quality {
            after if after == loss => Earlier::Dropped,
            0 => Earlier::Subtracted,
            u16::MAX if loss == 0 => Earlier::ParetoFront,
            _ => return None,
        };
        Some(Self {
            gain,
            unreliable: Some(UnreliableChange {
                most_recovered: with.quality - gain,
                loss,
                earlier,
            }),
        })
    }

    /// Return the `quality` and the `unreliable_quality` after the action. The quality can be above
    /// `u16::MAX`.
    #[inline]
    pub fn apply<N: Number>(self, quality: N, unreliable: N) -> (N, N) {
        let quality = quality + i32::from(self.gain);
        let Some(change) = self.unreliable else {
            return (quality, unreliable);
        };
        let recovered = unreliable.at_most(change.most_recovered.into());
        let left = unreliable * change.earlier as i32 + i32::from(change.loss);
        (quality + recovered, left.at_least(0))
    }
}

impl<P> SharedAction<P> {
    pub fn action(&self) -> ActionCombo {
        self.action
    }

    pub fn steps(&self) -> NonZeroU8 {
        self.steps
    }

    pub fn duration(&self) -> u16 {
        polyfill::duration(self.steps.get(), self.slow_steps)
    }

    pub fn slow_steps(&self) -> u8 {
        self.slow_steps
    }

    pub fn change(&self) -> Option<&StateChange<P>> {
        self.change.as_ref()
    }

    pub fn frozen(&self) -> Option<&P> {
        self.change()?.frozen.as_ref()
    }

    pub fn all(
        settings: &CheckedSettings,
        effects: Effects,
        run: usize,
        table: impl BoundTable<Frozen = P>,
    ) -> impl Iterator<Item = Self> {
        let share = run >= MIN_SHARED_RUN;
        FULL_SEARCH_ACTIONS.into_iter().filter_map(move |action| {
            let steps = NonZeroU8::new(action.steps())?;
            let change = if share {
                let freeze = |effects| table.freeze(effects, steps);
                StateChange::find(settings, effects, action, freeze).ok()?
            } else {
                None
            };
            Some(Self {
                action,
                steps,
                slow_steps: action.slow_steps(),
                change,
            })
        })
    }

    #[inline]
    pub fn apply(
        &self,
        settings: &CheckedSettings,
        state: SimulationState,
    ) -> Option<SimulationState> {
        let sim = &settings.simulator_settings;
        if let Some(change) = &self.change {
            let cp = i32::from(state.cp) + i32::from(change.cp);
            let cp = u16::try_from(cp.min(sim.max_cp.into())).ok()?;
            let progress = state.progress.saturating_add(change.progress);
            if state.durability >= change.min_durability_before && progress < sim.max_progress {
                let durability = state.durability.saturating_add_signed(change.durability);
                let (quality, unreliable_quality) = (change.quality).apply(
                    i32::from(state.quality),
                    i32::from(state.unreliable_quality),
                );
                let result = SimulationState {
                    cp,
                    durability: durability.min(change.max_durability_after),
                    progress,
                    quality: quality.min(u16::MAX.into()) as u16,
                    unreliable_quality: unreliable_quality as u16,
                    effects: change.effects,
                };
                debug_assert_eq!(use_action_combo(settings, state, self.action), Ok(result));
                return Some(result);
            }
        }
        let result = use_action_combo(settings, state, self.action).ok()?;
        debug_assert!(
            result.is_final(sim)
                || (self.change.as_ref()).is_none_or(|change| change.effects == result.effects),
            "the frozen values are not those of {result:?}"
        );
        Some(result)
    }
}

impl<P> StateChange<P> {
    /// Return an error if no state with `effects` can use the action, and `None` if only the
    /// simulator can apply it.
    fn find(
        settings: &CheckedSettings,
        effects: Effects,
        action: ActionCombo,
        freeze: impl Fn(Effects) -> Option<P>,
    ) -> Result<Option<Self>, ActionError> {
        let max_durability = settings.simulator_settings.max_durability;
        let mut roomy = **settings;
        roomy.simulator_settings.max_cp = 2 * PLENTY;
        roomy.simulator_settings.max_durability = 2 * PLENTY;
        roomy.simulator_settings.max_progress = u16::MAX;
        let before = SimulationState {
            cp: PLENTY,
            durability: PLENTY,
            progress: 0,
            quality: 0,
            unreliable_quality: 0,
            effects,
        };
        let after = use_action_combo(&roomy, before, action)?;
        let adds_missing_quality = action == ActionCombo::Single(Action::TrainedEye);
        // Immaculate Mend restores only `PLENTY` here, which is too little for a larger maximum.
        if adds_missing_quality || max_durability > PLENTY {
            return Ok(None);
        }
        roomy.simulator_settings.max_durability = max_durability;
        let before_full = SimulationState {
            durability: max_durability,
            ..before
        };
        let after_full = match use_action_combo(&roomy, before_full, action) {
            Ok(state) if !state.is_final(&roomy.simulator_settings) => state,
            _ => return Ok(None),
        };
        let with_most = if settings.simulator_settings.adversarial {
            let with_most = SimulationState {
                unreliable_quality: u16::MAX,
                ..before
            };
            match use_action_combo(&roomy, with_most, action) {
                Ok(state) => Some(state),
                Err(_) => return Ok(None),
            }
        } else {
            None
        };
        let Some(quality) = QualityChange::find(after, with_most) else {
            return Ok(None);
        };
        let durability = after.durability.wrapping_sub(PLENTY).cast_signed();
        let restored_by_manipulation = if effects.manipulation() == 0 {
            0
        } else {
            polyfill::MANIPULATION_DURABILITY * u16::from(action.steps())
        };
        let durability_cost = restored_by_manipulation.saturating_add_signed(-durability);
        Ok(Some(Self {
            cp: after.cp.wrapping_sub(PLENTY).cast_signed(),
            durability,
            progress: after.progress,
            quality,
            effects: after.effects,
            frozen: freeze(after.effects),
            min_durability_before: durability_cost + 1,
            max_durability_after: after_full.durability,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SolverSettings;
    use crate::tropical::{
        bound_table::{Finished, FrozenBound},
        state_block::States,
    };
    use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
    use raphael_sim::{ActionMask, Settings, StellarSteadyHand};
    use std::convert::Infallible;
    use wide::i32x8;

    #[derive(Clone, Copy)]
    struct NoTable;

    impl BoundTable for NoTable {
        type Frozen = Infallible;

        fn freeze(self, _: Effects, _: NonZeroU8) -> Option<Infallible> {
            None
        }
    }

    impl FrozenBound for Infallible {
        const FINISHED: Finished = Finished::Keep;

        fn upper(&self, _: States) -> i32x8 {
            match *self {}
        }
    }

    fn random_settings(rng: &mut StdRng) -> CheckedSettings {
        let largest_durability = *[100, u16::MAX].choose(rng).unwrap();
        let max_durability = rng.random_range(1..=largest_durability);
        let mut sim = Settings {
            max_cp: rng.random_range(0..=u16::MAX),
            max_durability,
            max_progress: *[3000, u16::MAX].choose(rng).unwrap(),
            max_quality: rng.random_range(0..u16::MAX),
            base_progress: rng.random_range(1..=u16::MAX),
            base_quality: rng.random_range(1..=14_316),
            job_level: *[1, 10, 11, 60, 90, 100, 100, 100].choose(rng).unwrap(),
            allowed_actions: ActionMask::all(),
            adversarial: rng.random(),
            backload_progress: rng.random(),
            stellar_steady_hand_charges: 0,
        };
        if sim.is_action_allowed::<StellarSteadyHand>() {
            sim.stellar_steady_hand_charges = rng.random_range(0..=3);
        }
        CheckedSettings::new(SolverSettings {
            simulator_settings: sim,
            allow_non_max_quality_solutions: true,
        })
        .unwrap()
    }

    fn random_state(
        rng: &mut StdRng,
        settings: &CheckedSettings,
        effects: Effects,
    ) -> SimulationState {
        let sim = &settings.simulator_settings;
        SimulationState {
            cp: rng.random_range(0..=sim.max_cp),
            durability: rng.random_range(1..=sim.max_durability),
            progress: rng.random_range(0..sim.max_progress),
            quality: rng.random(),
            unreliable_quality: if sim.adversarial {
                let most = *[500, u16::MAX].choose(rng).unwrap();
                rng.random_range(0..=most)
            } else {
                0
            },
            effects,
        }
    }

    #[test]
    fn shared_actions_match_the_simulator() {
        let mut rng = StdRng::seed_from_u64(0);
        let (mut subtracted, mut dropped, mut kept) = (0, 0, 0);
        for _ in 0..1000 {
            let settings = random_settings(&mut rng);
            let sim = &settings.simulator_settings;
            let mut effects = Effects::initial(sim);
            for _ in 0..20 {
                let actions: Vec<_> =
                    SharedAction::all(&settings, effects, MIN_SHARED_RUN, NoTable).collect();
                let mut states: Vec<_> = (0..10)
                    .map(|_| random_state(&mut rng, &settings, effects))
                    .collect();
                for change in actions.iter().filter_map(|a| a.change.as_ref()) {
                    match change.quality.unreliable.map(|change| change.earlier) {
                        Some(Earlier::Subtracted) => subtracted += 1,
                        Some(Earlier::Dropped) => dropped += 1,
                        Some(Earlier::ParetoFront) => kept += 1,
                        None => {}
                    }
                    let limit = sim.max_progress.saturating_sub(change.progress);
                    let enough = change.min_durability_before;
                    for progress in [limit.saturating_sub(1), limit] {
                        for durability in [enough - 1, enough] {
                            states.push(SimulationState {
                                cp: change.cp.unsigned_abs().min(sim.max_cp),
                                durability: durability.clamp(1, sim.max_durability),
                                progress: progress.min(sim.max_progress - 1),
                                ..states[0]
                            });
                        }
                    }
                }
                for &state in &states {
                    let expected: Vec<_> = FULL_SEARCH_ACTIONS
                        .into_iter()
                        .filter_map(|a| Some((a, use_action_combo(&settings, state, a).ok()?)))
                        .collect();
                    let result: Vec<_> = actions
                        .iter()
                        .filter_map(|a| Some((a.action, a.apply(&settings, state)?)))
                        .collect();
                    assert_eq!(result, expected, "{sim:?} {state:?}");
                }
                let next = |a| {
                    let state = SimulationState {
                        effects,
                        ..SimulationState::new(sim)
                    };
                    let child = use_action_combo(&settings, state, a).ok()?;
                    (!child.is_final(sim)).then_some(child.effects)
                };
                let children: Vec<_> = FULL_SEARCH_ACTIONS.into_iter().filter_map(next).collect();
                let Some(&child) = children.choose(&mut rng) else {
                    break;
                };
                effects = child;
            }
        }
        // Without a `StateChange` the simulator gives the same states, only slower.
        assert!(
            subtracted > 0 && dropped > 0 && kept > 0,
            "{subtracted} {dropped} {kept}"
        );
    }
}
