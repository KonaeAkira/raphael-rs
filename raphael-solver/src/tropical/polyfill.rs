//! What Tropical needs that belongs in `raphael-sim` or in the code that both solvers share.
use crate::actions::ActionCombo;
use raphael_sim::*;

pub const TRICKS_OF_THE_TRADE_CP: u16 = 20;
pub const MASTER_MEND_DURABILITY: u16 = 30;
/// For each turn.
pub const MANIPULATION_DURABILITY: u16 = 5;
pub const MOST_INNER_QUIET: u8 = 10;
/// The most CP and durability that one step can use.
pub const MAX_STEP_CP: u16 = 250;
pub const MAX_STEP_DURABILITY: u16 = 20;

/// Every step costs or restores a multiple of this.
pub const DURABILITY_UNIT: u16 = 5;
/// The most units that Trained Perfection saves.
pub const PERFECTION_UNITS: i32 = (MAX_STEP_DURABILITY / DURABILITY_UNIT) as i32;

pub type SolutionCallback<'a> = dyn Fn(&[Action]) + 'a;
pub type ProgressCallback<'a> = dyn Fn(usize) + 'a;

impl ActionCombo {
    /// The number of steps that take 3 seconds. The others take 2.
    pub(super) fn slow_steps(self) -> u8 {
        self.duration() - 2 * self.steps()
    }
}

/// The seconds that `steps` steps take if `slow_steps` of them take 3 seconds.
pub fn duration(steps: u8, slow_steps: u8) -> u16 {
    2 * u16::from(steps) + u16::from(slow_steps)
}

/// The most units that a repair can restore. The units of a craft are rounded up, so this is from 1
/// point to the maximum.
pub fn most_restored_units(settings: &Settings) -> u16 {
    (settings.max_durability.div_ceil(DURABILITY_UNIT)).saturating_sub(1)
}

#[derive(Clone, Copy)]
pub struct Repair {
    pub cp: i32,
    /// The most units that it restores, at least 1.
    pub units: i32,
}

impl Repair {
    pub fn options(sim: &Settings) -> [Option<Self>; 3] {
        let most_units = most_restored_units(sim);
        let repair = |is_allowed: bool, cp: u16, units: u16| {
            (is_allowed && units > 0).then_some(Self {
                cp: cp.into(),
                units: units.into(),
            })
        };
        let turns = u16::from(Manipulation::EFFECT_SET_MASK.manipulation());
        // `view::contour::Durability` has a price and a credit from these numbers. Horizon and
        // `Classes` use them for the constraints on their prices.
        [
            repair(
                sim.is_action_allowed::<MasterMend>(),
                MasterMend::CP_COST,
                most_units.min(MASTER_MEND_DURABILITY / DURABILITY_UNIT),
            ),
            repair(
                sim.is_action_allowed::<Manipulation>(),
                Manipulation::CP_COST,
                turns * (MANIPULATION_DURABILITY / DURABILITY_UNIT),
            ),
            repair(
                sim.is_action_allowed::<ImmaculateMend>(),
                ImmaculateMend::CP_COST,
                most_units,
            ),
        ]
    }
}

#[test]
fn constants_match_the_simulator() {
    let mut settings = super::tests::settings(&[]).simulator_settings;
    settings.allowed_actions = ActionMask::all();
    (settings.max_cp, settings.max_durability) = (1000, 1000);
    let mut state = SimulationState::new(&settings);
    (state.cp, state.durability) = (500, 500);
    state.effects.set_heart_and_soul_active(true);
    state.effects.set_inner_quiet(MOST_INNER_QUIET - 1);
    let play = |state: SimulationState, action| {
        (state.use_action(action, Condition::Normal, &settings)).unwrap()
    };
    let tricks = play(state, Action::TricksOfTheTrade);
    assert_eq!(tricks.cp, state.cp + TRICKS_OF_THE_TRADE_CP);
    let mend = play(state, Action::MasterMend);
    assert_eq!(mend.durability, state.durability + MASTER_MEND_DURABILITY);
    let manipulation = play(state, Action::Manipulation);
    let observe = play(manipulation, Action::Observe);
    assert_eq!(
        observe.durability,
        state.durability + MANIPULATION_DURABILITY
    );
    let touch = play(state, Action::BasicTouch);
    assert_eq!(touch.effects.inner_quiet(), MOST_INNER_QUIET);
    let touch = play(touch, Action::BasicTouch);
    assert_eq!(touch.effects.inner_quiet(), MOST_INNER_QUIET);
}

#[test]
fn no_action_uses_more_than_the_most_of_each_step() {
    use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
    let mut settings = super::tests::settings(&[]);
    let sim = &mut settings.simulator_settings;
    sim.allowed_actions = ActionMask::all();
    sim.max_cp = 1000;
    sim.max_durability = 1000;
    let start = SimulationState::new(sim);
    let mut later = start;
    later.effects = later
        .effects
        .with_combo(Combo::None)
        .with_inner_quiet(MOST_INNER_QUIET)
        .with_heart_and_soul_active(true);
    let mut used = 0;
    for action in FULL_SEARCH_ACTIONS {
        for before in [start, later] {
            if let Ok(after) = use_action_combo(&settings, before, action) {
                let steps = u16::from(action.steps());
                assert!(before.cp - after.cp <= steps * MAX_STEP_CP, "{action:?}");
                let durability = before.durability - after.durability;
                assert!(durability <= steps * MAX_STEP_DURABILITY, "{action:?}");
                used += 1;
            }
        }
    }
    assert!(used > FULL_SEARCH_ACTIONS.len());
}
