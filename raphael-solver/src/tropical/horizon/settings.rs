//! The settings of Horizon, and what a proof for them shows about the craft.
use super::{CheckedSettings, CraftSettings, MAX_HORIZON, bound::Excluded};
use std::ops::Deref;

/// The settings with only the CP and durability that `MAX_HORIZON` steps can use. The search
/// and the bounds that it builds must agree on them.
#[derive(Clone, Copy)]
pub(super) struct HorizonSettings {
    settings: CheckedSettings,
    budget: Budget,
}

/// The CP and the durability of `HorizonSettings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Budget {
    /// The same as those of the craft. A proof about macros of any length holds for the craft.
    Full,
    /// Less than those of the craft. A macro of more than `MAX_HORIZON` steps can use the rest.
    Lowered,
}

/// A proof that no macro of any length reaches the progress and the quality cap of the craft.
///
/// The private field makes formal verification easier, because only `HorizonSettings::exclude_cap`
/// can create this proof.
#[derive(Debug)]
pub(super) struct CapExcluded(());

impl HorizonSettings {
    pub(super) fn new(settings: CraftSettings) -> Self {
        let lowered = settings.for_steps(MAX_HORIZON);
        Self {
            settings: lowered,
            budget: if lowered == *settings {
                Budget::Full
            } else {
                Budget::Lowered
            },
        }
    }

    /// Turn a proof for the graph of these settings into one for the craft. Return `None` if the
    /// craft has more CP or durability than the graph.
    pub(super) fn exclude_cap(self, _: Excluded) -> Option<CapExcluded> {
        match self.budget {
            Budget::Full => Some(CapExcluded(())),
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
