//! The settings of Horizon, and what a proof for them shows about the craft.
use super::{CheckedSettings, CraftSettings, MAX_HORIZON, step_bound::Excluded};
use raphael_sim::{Action, Settings};
use std::ops::Deref;

/// The settings with only the CP and durability that `MAX_HORIZON` steps can use. The search
/// and the bounds that it builds must agree on them.
#[derive(Clone, Copy)]
pub(super) struct HorizonSettings {
    settings: CheckedSettings,
    budget: Budget,
}

/// Whether a label with more turns of Waste Not can dominate one with fewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WasteNotRule {
    /// Waste Not prevents Prudent Touch and Prudent Synthesis. Basic Touch and Careful Synthesis
    /// can replace them. They have the same effect, take less CP and, during Waste Not, the same
    /// durability.
    MoreIsBetter,
    /// An action that would replace a prudent one is not allowed.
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

/// The CP and the durability of `HorizonSettings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Budget {
    /// The same as those of the craft. A proof about macros of any length holds for the craft.
    Full,
    /// Less than those of the craft. A macro of more than `MAX_HORIZON` steps can use the rest.
    Lowered,
}

/// A proof that no macro of any length reaches the required progress and max quality of the craft.
///
/// The private field makes formal verification easier, because only
/// `HorizonSettings::exclude_max_quality` can create this proof.
#[derive(Debug)]
pub(super) struct MaxQualityExcluded(());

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

    /// Turn a proof for the graph of these settings into one for the craft. Return `None` if the
    /// craft has more CP or durability than the graph.
    pub(super) fn exclude_max_quality(self, _: Excluded) -> Option<MaxQualityExcluded> {
        match self.budget {
            Budget::Full => Some(MaxQualityExcluded(())),
            Budget::Lowered => None,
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
