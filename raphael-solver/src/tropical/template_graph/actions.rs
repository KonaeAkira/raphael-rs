//! What each action does to a craft with some buffs.
use super::{Amounts, CP, Craft, DURABILITY, ReducedState, Template, explore::Explorer, play};
use crate::tropical::polyfill;
use raphael_sim::{Action, Effects, SimulationState};

#[derive(Clone, Copy)]
pub struct MergedStep {
    pub before: Effects,
    pub(super) from: ReducedState,
    pub to: ReducedState,
    pub after: Effects,
    pub unreliable_levels: [u8; 2],
    pub changes: [Amounts<i32>; 2],
    pub can_end: bool,
}

impl MergedStep {
    pub(super) fn is_pair(&self) -> bool {
        self.unreliable_levels[0] != self.unreliable_levels[1]
    }

    /// Groundwork then makes half the progress and spends the durability that is left.
    fn without_enough_durability(mut self) -> Self {
        for change in &mut self.changes {
            change.durability = -2;
            // `u16::MAX` can stand for more progress.
            if change.progress_left != -i32::from(u16::MAX) {
                change.progress_left /= 2;
            }
        }
        self
    }
}

impl<V: Fn(&Craft) -> ReducedState + Sync> Explorer<'_, V> {
    pub fn each_step(&self, node: Template, buffs: Effects, mut add: impl FnMut(&MergedStep)) {
        let from = self.constant(buffs);
        debug_assert_eq!(from.buffs, node.buffs);
        for combo in &self.setup.actions {
            self.play(node, buffs, from, combo, &mut add);
        }
    }

    fn play(
        &self,
        node: Template,
        buffs: Effects,
        from: ReducedState,
        combo: &[Action],
        mut add: impl FnMut(&MergedStep),
    ) {
        let before = SimulationState {
            cp: CP as u16,
            durability: DURABILITY as u16,
            progress: 0,
            quality: 0,
            unreliable_quality: self.setup.unreliable_levels.values()
                [usize::from(node.unreliable_level)],
            effects: buffs,
        };
        let Some(after) = play(&self.roomy, before, combo) else {
            return;
        };
        let after_buffs = after.effects.with_manipulation(0);
        let cases = self.setup.unreliable_levels.cases(after.unreliable_quality);
        let progress = i32::from(after.progress);
        // `roomy` can have less room than the real craft, because its durability must fit in `u16`.
        let restored = if after.durability == self.roomy.max_durability {
            polyfill::most_restored_units(&self.setup.settings).into()
        } else {
            (i32::from(after.durability) - DURABILITY) / 5
        };
        let units = restored + i32::from(after.effects.manipulation());
        let step = MergedStep {
            before: buffs,
            from,
            to: self.constant(after_buffs),
            after: after_buffs,
            unreliable_levels: cases.map(|(unreliable_level, _)| unreliable_level),
            changes: cases.map(|(_, more)| {
                let quality = (i32::from(after.quality) + more).min(u16::MAX.into());
                let cp = i32::from(after.cp) - CP;
                Amounts {
                    cp,
                    durability: units,
                    progress_left: -progress,
                    quality,
                    quality_left: -quality,
                    steps_left: -(combo.len() as i32),
                }
            }),
            can_end: after.progress > 0,
        };
        add(&step);
        if combo[..] == [Action::Groundwork] && buffs.waste_not() == 0 {
            add(&step.without_enough_durability());
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        actions::{ActionCombo, FULL_SEARCH_ACTIONS},
        tropical::template_graph::{Setup, UNCOUNTED, UnreliableLevels},
    };
    use raphael_sim::Settings;
    use std::collections::{HashSet, VecDeque};

    pub fn check_buffs_to_play<R: IntoIterator<Item = Effects>>(
        mut settings: Settings,
        reduce: impl Fn(&Craft) -> ReducedState + Sync,
        buffs_to_play: impl Fn(Effects) -> R,
    ) {
        // Fewer turns of Great Strides can lead to another node.
        settings.allowed_actions = settings.allowed_actions.remove(Action::GreatStrides);
        let setup = Setup {
            settings,
            actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
            unreliable_levels: UnreliableLevels::NONE,
        };
        let explorer = Explorer::new(&setup, reduce);
        let mut seen = HashSet::from([explorer.initial]);
        let mut crafts = VecDeque::from([explorer.initial]);
        for _ in 0..1000 {
            let craft = crafts.pop_front().unwrap();
            let node = Template {
                buffs: explorer.constant(craft).buffs,
                unreliable_level: 0,
            };
            let mut known = Vec::new();
            for buffs in buffs_to_play(node.buffs) {
                explorer.each_step(node, buffs, |step| {
                    known.push((step.to.buffs, explorer.edges(step)[0]));
                });
            }
            explorer.each_step(node, craft, |step| {
                let edge = explorer.edges(step)[0];
                let is_covered = known.iter().any(|&(to, better)| {
                    to == step.to.buffs
                        && better.cost <= edge.cost
                        && better.cover >= edge.cover
                        && better.earns >= edge.earns
                        && better.can_end >= edge.can_end
                });
                let starts_perfection = step.after.trained_perfection_active()
                    && !step.before.trained_perfection_active();
                assert!(
                    is_covered || starts_perfection,
                    "{:?} {:?}",
                    step.before,
                    step.after
                );
                if seen.insert(step.after) {
                    crafts.push_back(step.after);
                }
            });
        }
    }

    #[test]
    fn a_step_restores_as_many_units_as_the_simulator() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        settings.allowed_actions = raphael_sim::ActionMask::all();
        settings.max_cp = 1000;
        for max_durability in (1..=80).chain([65_435, 65_440, 65_441, u16::MAX]) {
            settings.max_durability = max_durability;
            let setup = Setup {
                settings,
                actions: Vec::new(),
                unreliable_levels: UnreliableLevels::NONE_AND_ANY,
            };
            let reduce = |craft: &Craft| ReducedState {
                buffs: craft.buffs,
                budget: craft.durability,
                needs: 0,
                value: 0,
            };
            let explorer = Explorer::new(&setup, reduce);
            let units = |state: &SimulationState| {
                reduce(&Craft::from_simulation(&settings, state, UNCOUNTED)).budget
            };
            for durability in (1..=max_durability).take(40) {
                let mut state = SimulationState::new(&settings);
                state.durability = durability;
                for action in [MasterMend, ImmaculateMend, Manipulation, Observe] {
                    let after = play(&settings, state, &[action]).unwrap();
                    let mut found = None;
                    let node = explorer.root();
                    let from = explorer.constant(state.effects);
                    explorer.play(node, state.effects, from, &[action], |step| {
                        found = Some(step.changes[0].durability);
                    });
                    let restored = units(&after) - units(&state);
                    assert!(found.unwrap() >= restored, "{action:?} {state:?}");
                }
            }
        }
    }
}
