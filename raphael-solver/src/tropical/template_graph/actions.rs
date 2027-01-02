//! What each action does to a craft with some buffs.
use super::{
    Amounts, CP, Craft, DURABILITY, ReducedState, Template,
    buffs::{MUSCLE_MEMORY, PERFECTION, Representative},
    explore::Explorer,
    play,
};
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
    /// Calls `add` for the steps of the crafts that `representatives` stands for. It leaves out
    /// some that are the same as a step of the first representative.
    pub fn each_step(
        &self,
        node: Template,
        representatives: &[Representative],
        mut add: impl FnMut(&MergedStep),
    ) {
        let first = representatives[0].buffs;
        // The representatives that differ from the first one only in Trained Perfection and Muscle
        // Memory.
        let [perfection, muscle_memory] = [PERFECTION, MUSCLE_MEMORY].map(|i| self.buffs[i].fewer);
        let like_first = |buffs: Effects| {
            let same = buffs.with_muscle_memory(first.muscle_memory());
            let same = same
                .with_trained_perfection_active(first.trained_perfection_active())
                .with_trained_perfection_available(first.trained_perfection_available());
            same == first
                && (perfection || Self::perfection(buffs) == Self::perfection(first))
                && (muscle_memory || buffs.muscle_memory() == first.muscle_memory())
        };
        for combo in &self.setup.actions {
            // Whether the combo reads Trained Perfection and Muscle Memory.
            let mut reads = [true; 2];
            for (i, &Representative { buffs, reduced }) in representatives.iter().enumerate() {
                if i > 0
                    && like_first(buffs)
                    && (!reads[0] || Self::perfection(buffs) == Self::perfection(first))
                    && (!reads[1] || buffs.muscle_memory() == first.muscle_memory())
                {
                    continue;
                }
                let after = self.play(node, buffs, reduced, combo, &mut add);
                if let (0, Some(after)) = (i, after)
                    && representatives.len() > 1
                {
                    reads = [
                        combo.contains(&Action::TrainedPerfection)
                            || i32::from(after.durability) < DURABILITY,
                        after.progress > 0 || combo.contains(&Action::MuscleMemory),
                    ];
                }
            }
        }
    }

    fn perfection(buffs: Effects) -> (bool, bool) {
        (
            buffs.trained_perfection_available(),
            buffs.trained_perfection_active(),
        )
    }

    fn play(
        &self,
        node: Template,
        buffs: Effects,
        from: ReducedState,
        combo: &[Action],
        mut add: impl FnMut(&MergedStep),
    ) -> Option<SimulationState> {
        let before = SimulationState {
            cp: CP as u16,
            durability: DURABILITY as u16,
            progress: 0,
            quality: 0,
            unreliable_quality: self.setup.unreliable_levels.values()
                [usize::from(node.unreliable_level)],
            effects: buffs,
        };
        let after = play(&self.roomy, before, combo)?;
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
        Some(after)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::template_graph::{Setup, UNCOUNTED, UnreliableLevels};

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
