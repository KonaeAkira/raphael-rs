//! Expand labels and check eight children at a time against a table of upper bounds.
use super::{
    CheckedSettings,
    layer::PendingLabel,
    shared_action::{SharedAction, StateChange},
    state_block::{StateBlock, States},
    trace::Recorded,
};
use crate::actions::FULL_SEARCH_ACTIONS;
use dp_tables::memory::OutOfMemory;
use raphael_sim::Effects;
use std::num::NonZeroU8;
use wide::{CmpLt, i32x8};

/// The most bytes that the children of `labels` labels take. A `Vec` that grows gets up to twice the
/// memory that it needs.
pub(super) const fn most_child_bytes<L>(labels: usize) -> usize {
    2 * labels * FULL_SEARCH_ACTIONS.len() * size_of::<L>()
}

pub(super) trait BoundTable: Copy {
    type Frozen: FrozenBound;

    /// `effects` are the effects after an action of `steps` steps. Return `None` if the table has
    /// no bound for them.
    fn freeze(self, effects: Effects, steps: NonZeroU8) -> Option<Self::Frozen>;
}

/// A `BoundTable` with everything that is the same for all states after one action.
pub(super) trait FrozenBound {
    /// What `expand` does with a child that finishes the craft. `Drop` is correct only if `freeze`
    /// returns `None` when no steps are left. This is a constant of the table, not an argument, so
    /// formal verification proves that once for each table.
    const FINISHED: Finished;

    /// An upper bound for each state that is neither unpaid nor finished. The other states must be
    /// accepted, but their values are not used. The unit depends on the table.
    fn upper(&self, states: States) -> i32x8;
}

/// What to do with a child that finishes the craft.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Finished {
    Keep,
    Drop,
}

/// Call `child` for each label and each action that the table does not exclude. The table excludes
/// an unfinished child if its upper bound is below `min_upper`, which has the unit of the table.
/// `T::Frozen::FINISHED` decides what happens to a finished child. The arguments of `child` are
/// the label, the index of the label in the trace, the action, and the upper bound if the table
/// has one.
pub(super) fn expand<L: PendingLabel + Sync, T: BoundTable>(
    settings: &CheckedSettings,
    labels: &Recorded<'_, L>,
    table: T,
    min_upper: i32,
    child: impl Fn(&L, u32, &SharedAction<T::Frozen>, Option<i32>) -> Option<L>,
) -> Result<Vec<L>, OutOfMemory> {
    let mut out = Vec::new();
    let mut parent = labels.first();
    let mut actions = Vec::new();
    let mut blocks = Vec::new();
    // The upper bounds of all blocks for the first action, then for the second, ...
    let mut uppers = Vec::new();
    for run in labels.labels().chunk_by(|a, b| a.effects() == b.effects()) {
        let effects = run[0].effects();
        actions.clear();
        actions.extend(SharedAction::all(settings, effects, run.len(), table));
        StateBlock::fill(&mut blocks, run, L::state, &actions);
        uppers.resize(actions.len() * blocks.len(), i32x8::ZERO);
        for (index, (shared, uppers)) in (actions.iter())
            .zip(uppers.chunks_mut(blocks.len()))
            .enumerate()
        {
            if let Some(change) = shared.change()
                && let Some(frozen) = &change.frozen
            {
                check(
                    settings,
                    &mut blocks,
                    index,
                    change,
                    frozen,
                    uppers,
                    min_upper,
                );
            }
        }
        for (n, (label, kept)) in (run.iter())
            .zip(StateBlock::kept_actions(&blocks))
            .enumerate()
        {
            // An action has at most one child.
            out.try_reserve(actions.len())?;
            // This loop makes formal verification easier than `extend` with a closure does.
            for i in kept {
                let shared = &actions[i];
                let upper = shared.frozen().map(|_| {
                    uppers[i * blocks.len() + n / StateBlock::LEN].as_array()[n % StateBlock::LEN]
                });
                if let Some(child) = child(label, parent, shared, upper) {
                    out.push(child);
                }
            }
            parent += 1;
        }
    }
    Ok(out)
}

/// Clear the bit of the action in `kept` for each state that cannot pay for the action or that
/// the table excludes.
#[inline]
fn check<F: FrozenBound>(
    settings: &CheckedSettings,
    blocks: &mut [StateBlock],
    index: usize,
    change: &StateChange<F>,
    frozen: &F,
    uppers: &mut [i32x8],
    min_upper: i32,
) {
    let max_cp = i32::from(settings.max_cp());
    let max_progress = i32x8::splat(settings.max_progress().into());
    let keep_finished = i32x8::splat(match F::FINISHED {
        Finished::Keep => -1,
        Finished::Drop => 0,
    });
    for (block, uppers) in blocks.iter_mut().zip(uppers) {
        let states = block.after(change, max_cp);
        *uppers = frozen.upper(states);
        let unpaid = states.cp.simd_lt(i32x8::ZERO);
        let unfinished = states.progress.simd_lt(max_progress);
        let below = uppers.simd_lt(i32x8::splat(min_upper));
        let dropped = unpaid | unfinished.blend(below, !keep_finished);
        for (kept, dropped) in block.kept.iter_mut().zip(dropped.to_array()) {
            *kept &= !(u64::from(dropped != 0) << index);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SolverSettings, actions::ActionCombo};
    use raphael_sim::{Action, ActionMask, Settings, SimulationState};

    macro_rules! constant_table {
        ($name:ident, $finished:expr) => {
            #[derive(Clone, Copy)]
            struct $name(i32);

            impl BoundTable for $name {
                type Frozen = Self;

                fn freeze(self, _: Effects, _: NonZeroU8) -> Option<Self> {
                    Some(self)
                }
            }

            impl FrozenBound for $name {
                const FINISHED: Finished = $finished;

                fn upper(&self, _: States) -> i32x8 {
                    i32x8::splat(self.0)
                }
            }
        };
    }

    constant_table!(KeepFinished, Finished::Keep);
    constant_table!(DropFinished, Finished::Drop);

    #[test]
    fn check_drops_at_the_exact_limits() {
        check_limits(KeepFinished);
        check_limits(DropFinished);
    }

    fn check_limits<T: BoundTable>(table: impl Fn(i32) -> T) {
        let settings = CheckedSettings::new(SolverSettings {
            simulator_settings: Settings {
                max_cp: 100,
                max_durability: 70,
                max_progress: 1000,
                max_quality: 1000,
                base_progress: 100,
                base_quality: 100,
                job_level: 100,
                allowed_actions: ActionMask::all(),
                adversarial: false,
                backload_progress: false,
                stellar_steady_hand_charges: 0,
            },
            allow_non_max_quality_solutions: true,
        })
        .unwrap();
        let initial = SimulationState::new(&settings.simulator_settings);
        let action = ActionCombo::Single(Action::CarefulSynthesis);
        let (cost, gain) = (7, 180);
        const MIN_UPPER: i32 = 50;
        for upper in [MIN_UPPER - 1, MIN_UPPER] {
            let actions: Vec<_> =
                SharedAction::all(&settings, initial.effects, StateBlock::LEN, table(upper))
                    .collect();
            let index = actions.iter().position(|a| a.action() == action).unwrap();
            let change = actions[index].change().unwrap();
            assert_eq!((change.cp, change.progress), (-cost, gain));
            let cases = [
                (cost - 1, 0),
                (cost, 0),
                (cost, 999 - gain),
                (cost, 1000 - gain),
            ];
            let run = cases.map(|(cp, progress)| SimulationState {
                cp: cp as u16,
                progress,
                ..initial
            });
            let mut blocks = Vec::new();
            StateBlock::fill(&mut blocks, &run, |state| *state, &actions);
            let before = blocks[0].kept;
            let frozen = change.frozen.as_ref().unwrap();
            let mut uppers = [i32x8::ZERO];
            check(
                &settings,
                &mut blocks,
                index,
                change,
                frozen,
                &mut uppers,
                MIN_UPPER,
            );
            let high = upper >= MIN_UPPER;
            let expected = [false, high, high, T::Frozen::FINISHED == Finished::Keep];
            for (i, expected) in expected.into_iter().enumerate() {
                let dropped = u64::from(!expected) << index;
                assert_eq!(blocks[0].kept[i], before[i] & !dropped, "{upper} {i}");
            }
        }
    }
}
