//! The actions that restore durability. One unit is five points of durability.
use raphael_sim::*;
use tropical_algebra::number::Number;

/// The most units that one use of Manipulation restores.
pub(super) const MANIPULATION_UNITS: i32 = 8;

#[derive(Clone, Copy)]
pub(super) struct Repair {
    pub cp: i32,
    /// The most units that it restores.
    pub units: i32,
}

impl Repair {
    pub fn options(sim: &Settings) -> [Option<Self>; 3] {
        let units = i32::from(sim.max_durability.div_ceil(5).saturating_sub(1));
        // `view::contour::Durability` has a price and a credit from these numbers. Horizon and
        // `Classes` use them for the constraints on their prices.
        [
            sim.is_action_allowed::<MasterMend>().then_some(Self {
                cp: i32::from(const { MasterMend::CP_COST }),
                units: units.min(6),
            }),
            sim.is_action_allowed::<Manipulation>().then_some(Self {
                cp: i32::from(const { Manipulation::CP_COST }),
                units: MANIPULATION_UNITS,
            }),
            sim.is_action_allowed::<ImmaculateMend>().then_some(Self {
                cp: i32::from(const { ImmaculateMend::CP_COST }),
                units,
            }),
        ]
    }
}

/// `durability.div_ceil(5)`. This can be 1 too high from 43688, which only loosens a bound.
#[inline]
pub(super) fn durability_units<N: Number>(durability: N) -> N {
    ((durability + 4) * 26215) >> 17
}

#[test]
fn durability_units_round_up() {
    for durability in 0..=i32::from(u16::MAX) {
        let expected = (durability as u32).div_ceil(5) as i32;
        let units = durability_units(durability);
        assert!(units == expected || (durability >= 43_688 && units == expected + 1));
    }
}
