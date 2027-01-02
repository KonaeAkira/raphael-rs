use super::{
    CheckedSettings, CraftSettings, MAX_HORIZON, NoAnswer, Reason, reward_in_steps::Impossible,
};
use crate::SolverException;
use raphael_sim::{Action, Settings};
use std::ops::Deref;

/// The settings with only the CP and durability that `MAX_HORIZON` steps can use.
#[derive(Clone, Copy)]
pub(super) struct HorizonSettings {
    settings: CheckedSettings,
    budget: Budget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WasteNotRule {
    /// Waste Not prevents Prudent Touch and Prudent Synthesis. Basic Touch and Careful Synthesis
    /// can replace them. They have the same effect, take less CP and, during Waste Not, the same
    /// durability.
    MoreIsBetter,
    Equal,
}

impl WasteNotRule {
    pub(super) fn new(sim: &Settings) -> Self {
        let replaced =
            |prudent, other| !sim.allowed_actions.has(prudent) || sim.allowed_actions.has(other);
        if replaced(Action::PrudentTouch, Action::BasicTouch)
            && replaced(Action::PrudentSynthesis, Action::CarefulSynthesis)
        {
            Self::MoreIsBetter
        } else {
            Self::Equal
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Budget {
    Full,
    /// Less than those of the craft. A macro of more than `MAX_HORIZON` steps can use the rest.
    Lowered,
}

impl HorizonSettings {
    pub(super) fn new(settings: CraftSettings) -> Self {
        let lowered = settings.for_steps(MAX_HORIZON);
        Self {
            settings: lowered,
            budget: if lowered.simulator_settings == settings.simulator_settings {
                Budget::Full
            } else {
                Budget::Lowered
            },
        }
    }

    pub(super) fn waste_not_rule(&self) -> WasteNotRule {
        WasteNotRule::new(&self.simulator_settings)
    }

    pub(super) fn exclude_max_quality(self, _: Impossible) -> NoAnswer {
        match self.budget {
            Budget::Full if self.required_quality() == self.max_quality() => {
                SolverException::NoSolution.into()
            }
            Budget::Full => Reason::MaxQualityOutOfReach.into(),
            Budget::Lowered => Reason::NoLengthLeft.into(),
        }
    }
}

impl Deref for HorizonSettings {
    type Target = CheckedSettings;

    fn deref(&self) -> &CheckedSettings {
        &self.settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::tests::settings;
    use raphael_sim::Action;

    #[test]
    fn a_lowered_budget_is_not_the_full_budget() {
        let mut s = settings(&[Action::BasicSynthesis]);
        for (cp, durability, budget) in [
            (600, 80, Budget::Full),
            (u16::MAX, 80, Budget::Lowered),
            (600, u16::MAX, Budget::Lowered),
        ] {
            s.simulator_settings.max_cp = cp;
            s.simulator_settings.max_durability = durability;
            let s = CraftSettings::new(s).unwrap();
            assert_eq!(HorizonSettings::new(s).budget, budget);
        }
    }
}
