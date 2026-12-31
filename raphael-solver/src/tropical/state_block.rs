//! Check an action for several states at once.
use super::shared_action::{SharedAction, StateChange};
use crate::actions::FULL_SEARCH_ACTIONS;
use raphael_sim::SimulationState;
use tropical_algebra::number::Number;
use wide::i32x8;

// `StateBlock::kept` has one bit for each action.
const _: () = assert!(FULL_SEARCH_ACTIONS.len() < 64);

/// Up to `LEN` states with the same effects, and the actions kept for each state.
pub(super) struct StateBlock {
    states: States,
    pub kept: [u64; Self::LEN],
}

/// Up to `StateBlock::LEN` states with the same effects, one array per field.
#[derive(Clone, Copy)]
pub(super) struct States {
    /// After an action, this is negative for a state that cannot pay for it.
    pub cp: i32x8,
    pub durability: i32x8,
    pub progress: i32x8,
    pub quality: i32x8,
    pub unreliable_quality: i32x8,
}

impl States {
    /// The fields of the lanes after the last state are zero.
    pub fn new(states: impl Iterator<Item = SimulationState>) -> Self {
        let mut result = Self {
            cp: i32x8::ZERO,
            durability: i32x8::ZERO,
            progress: i32x8::ZERO,
            quality: i32x8::ZERO,
            unreliable_quality: i32x8::ZERO,
        };
        for (i, state) in states.enumerate() {
            result.cp.as_mut_array()[i] = i32::from(state.cp);
            result.durability.as_mut_array()[i] = i32::from(state.durability);
            result.progress.as_mut_array()[i] = i32::from(state.progress);
            result.quality.as_mut_array()[i] = i32::from(state.quality);
            result.unreliable_quality.as_mut_array()[i] = i32::from(state.unreliable_quality);
        }
        result
    }
}

impl StateBlock {
    pub const LEN: usize = 8;

    /// Replace `blocks` with the states of `run`. All of `actions` are kept at first.
    pub fn fill<L, P>(
        blocks: &mut Vec<Self>,
        run: &[L],
        state: impl Fn(&L) -> SimulationState,
        actions: &[SharedAction<P>],
    ) {
        blocks.clear();
        blocks.extend(run.chunks(Self::LEN).map(|labels| Self {
            states: States::new(labels.iter().map(&state)),
            kept: [(1 << actions.len()) - 1; Self::LEN],
        }));
    }

    #[inline]
    pub fn after<P>(&self, change: &StateChange<P>, max_cp: i32) -> States {
        let durability = self.states.durability + i32::from(change.durability);
        let max_durability = i32x8::splat(change.max_durability_after.into());
        let (quality, unreliable_quality) =
            (change.quality).apply(self.states.quality, self.states.unreliable_quality);
        States {
            cp: (self.states.cp + i32::from(change.cp)).min(i32x8::splat(max_cp)),
            durability: durability.min(max_durability).at_least(0),
            progress: self.states.progress + i32::from(change.progress),
            quality,
            unreliable_quality,
        }
    }

    /// The indices of the kept actions for each state.
    pub fn kept_actions(blocks: &[Self]) -> impl Iterator<Item = impl Iterator<Item = usize>> {
        blocks.iter().flat_map(|block| block.kept).map(|mut kept| {
            std::iter::from_fn(move || {
                let action = (kept != 0).then(|| kept.trailing_zeros() as usize)?;
                kept &= kept - 1;
                Some(action)
            })
        })
    }
}
