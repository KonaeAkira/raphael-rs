//! The actions that restore durability. One unit is five points of durability.
use crate::actions::ActionCombo;
use raphael_sim::*;

/// The most units that one use of Manipulation restores.
pub(super) const MANIPULATION_UNITS: i32 = 8;

#[derive(Clone, Copy)]
pub(super) struct Repair {
    pub cp: i32,
    /// The most units that it restores.
    pub units: i32,
    /// `ActionCombo::slow_steps` of the action.
    pub slow: i32,
}

impl Repair {
    pub fn options(sim: &Settings) -> [Option<Self>; 3] {
        let units = i32::from(sim.max_durability.div_ceil(5).saturating_sub(1));
        // `Budget::new` computes both its price and its credit from these numbers. Horizon and
        // `Classes` use them for the constraints on their prices.
        [
            sim.is_action_allowed::<MasterMend>().then_some(Self {
                cp: i32::from(const { MasterMend::CP_COST }),
                units: units.min(6),
                slow: ActionCombo::Single(Action::MasterMend).slow_steps().into(),
            }),
            sim.is_action_allowed::<Manipulation>().then_some(Self {
                cp: i32::from(const { Manipulation::CP_COST }),
                units: MANIPULATION_UNITS,
                slow: ActionCombo::Single(Action::Manipulation)
                    .slow_steps()
                    .into(),
            }),
            sim.is_action_allowed::<ImmaculateMend>().then_some(Self {
                cp: i32::from(const { ImmaculateMend::CP_COST }),
                units,
                slow: ActionCombo::Single(Action::ImmaculateMend)
                    .slow_steps()
                    .into(),
            }),
        ]
    }
}
