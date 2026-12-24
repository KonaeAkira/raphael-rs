//! Check an action for several states at once.
use super::shared_action::SharedAction;
use crate::actions::FULL_SEARCH_ACTIONS;
use raphael_sim::SimulationState;

// `StateBlock::kept` has one bit for each action.
const _: () = assert!(FULL_SEARCH_ACTIONS.len() < 64);

/// Up to `LEN` states with the same effects, one array per field, and the actions kept
/// for each state.
pub(super) struct StateBlock {
    pub cp: [i32; Self::LEN],
    pub durability: [i32; Self::LEN],
    pub progress: [i32; Self::LEN],
    pub quality: [i32; Self::LEN],
    pub kept: [u64; Self::LEN],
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
        blocks.extend(run.chunks(Self::LEN).map(|labels| {
            let mut block = Self {
                cp: [0; Self::LEN],
                durability: [0; Self::LEN],
                progress: [0; Self::LEN],
                quality: [0; Self::LEN],
                kept: [(1 << actions.len()) - 1; Self::LEN],
            };
            for (i, state) in labels.iter().map(&state).enumerate() {
                block.cp[i] = i32::from(state.cp);
                block.durability[i] = i32::from(state.durability);
                block.progress[i] = i32::from(state.progress);
                block.quality[i] = i32::from(state.quality);
            }
            block
        }));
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

/// `durability.div_ceil(5)`. WebAssembly has no vector division for `/ 5`.
#[inline(always)]
pub(super) fn durability_units(durability: i32) -> i32 {
    ((durability + 4) * 205) >> 10
}

#[test]
fn durability_units_round_up() {
    for durability in 0..=100_i32 {
        let expected = (durability as u32).div_ceil(5) as i32;
        assert_eq!(durability_units(durability), expected);
    }
}
