use super::{CheckedSettings, bound_table::BoundTable};
use std::num::NonZeroU8;

use crate::actions::{ActionCombo, FULL_SEARCH_ACTIONS, use_action_combo};
use raphael_sim::{Action, ActionError, Effects, SimulationState};

const MIN_SHARED_RUN: usize = 6;

const PLENTY: u16 = 10_000;

pub(super) struct SharedAction<P> {
    action: ActionCombo,
    steps: NonZeroU8,
    duration: u16,
    change: Option<StateChange<P>>,
}

pub(super) struct StateChange<P> {
    pub cp: i16,
    pub durability: i16,
    pub progress: u16,
    pub quality: u16,
    pub effects: Effects,
    /// What the table of a bound needs besides the states.
    pub frozen: Option<P>,
    min_durability_before: u16,
    pub max_durability_after: u16,
}

/// A state after an action and, if they are known, the frozen values of the action.
pub(super) struct Child<'a, P> {
    state: SimulationState,
    frozen: Option<&'a P>,
}

impl<'a, P> Child<'a, P> {
    pub fn state(&self) -> SimulationState {
        self.state
    }

    pub fn frozen(&self) -> Option<&'a P> {
        self.frozen
    }
}

impl<P> From<SimulationState> for Child<'_, P> {
    fn from(state: SimulationState) -> Self {
        Self {
            state,
            frozen: None,
        }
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
        self.duration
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
        let has_unreliable_quality = settings.simulator_settings.adversarial;
        let share = run >= MIN_SHARED_RUN && !has_unreliable_quality;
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
                duration: u16::from(action.duration()),
                change,
            })
        })
    }

    #[inline]
    pub fn apply(
        &self,
        settings: &CheckedSettings,
        state: SimulationState,
    ) -> Option<Child<'_, P>> {
        let sim = &settings.simulator_settings;
        if let Some(change) = &self.change {
            let cp = i32::from(state.cp) + i32::from(change.cp);
            let cp = u16::try_from(cp.min(sim.max_cp.into())).ok()?;
            let progress = state.progress.saturating_add(change.progress);
            if state.durability >= change.min_durability_before && progress < sim.max_progress {
                let durability = state.durability.saturating_add_signed(change.durability);
                let result = SimulationState {
                    cp,
                    durability: durability.min(change.max_durability_after),
                    progress,
                    quality: state.quality.saturating_add(change.quality),
                    unreliable_quality: state.unreliable_quality,
                    effects: change.effects,
                };
                debug_assert_eq!(use_action_combo(settings, state, self.action), Ok(result));
                return Some(Child {
                    state: result,
                    frozen: change.frozen.as_ref(),
                });
            }
        }
        use_action_combo(settings, state, self.action)
            .ok()
            .map(Child::from)
    }
}

impl<P> StateChange<P> {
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
        let durability = after.durability.wrapping_sub(PLENTY).cast_signed();
        let restored_by_manipulation = if effects.manipulation() == 0 {
            0
        } else {
            5 * u16::from(action.steps())
        };
        let durability_cost = restored_by_manipulation.saturating_add_signed(-durability);
        Ok(Some(Self {
            cp: after.cp.wrapping_sub(PLENTY).cast_signed(),
            durability,
            progress: after.progress,
            quality: after.quality,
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
        state_block::StatesAfter,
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

        fn upper(&self, _: StatesAfter) -> i32x8 {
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
            adversarial: rng.random_ratio(1, 10),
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
                rng.random_range(0..500)
            } else {
                0
            },
            effects,
        }
    }

    #[test]
    fn shared_actions_match_the_simulator() {
        let mut rng = StdRng::seed_from_u64(0);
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
                        .filter_map(|a| Some((a.action, a.apply(&settings, state)?.state())))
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
    }
}
