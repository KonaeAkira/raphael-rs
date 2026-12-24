//! A pooled table and the quality target used for its construction.
use super::{
    CheckedSettings, Effects, Query, SimulationState, Statistics,
    bound::{self, Place},
};
use crate::SolverException;
use crate::tropical::graph::Node;
use crate::utils::ScopedTimer;

pub(in crate::tropical) struct PooledQualityBound {
    ceiling: Ceiling,
    table: Option<bound::Bound>,
}

#[derive(Clone, Copy)]
pub(super) struct Ceiling {
    target: u16,
    upper: u16,
}

impl Ceiling {
    pub(super) fn from_root(target: u16, bound: Option<u32>) -> Self {
        let upper = bound.map_or(0, |bound| bound.min(u32::from(target)) as u16);
        Self { target, upper }
    }

    pub(super) fn upper(self) -> u16 {
        self.upper
    }

    // Only an upper bound below the cap guarantees that additional quality
    // will survive saturation. User permission to finish below the cap cannot.
    pub(super) fn below_cap(self) -> bool {
        self.upper < self.target
    }
}

impl PooledQualityBound {
    pub(in crate::tropical) fn build(
        query: &Query<'_>,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound");
        Self::construct(query.settings(), query.stop(), stats)
    }

    fn construct(
        settings: CheckedSettings,
        stop: &crate::AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        let sim = settings.simulator_settings;
        let table = match bound::Bound::construct(settings, stop, stats)? {
            Ok(bound) => Some(bound),
            Err(reason) => {
                log::warn!("Searching without a pooled bound: {reason:?}");
                None
            }
        };
        let target = sim.max_quality;
        let root = match &table {
            Some(bound) => bound.upper(SimulationState::new(&sim)),
            None => Some(u32::from(target)),
        };
        Ok(Self {
            ceiling: Ceiling::from_root(target, root),
            table,
        })
    }

    #[cfg(test)]
    pub(in crate::tropical) fn unavailable(target: u16) -> Self {
        Self {
            ceiling: Ceiling::from_root(target, Some(u32::from(target))),
            table: None,
        }
    }

    #[cfg(test)]
    pub(super) fn table(&self) -> &bound::Bound {
        self.table.as_ref().expect("test requires a pooled table")
    }

    pub(super) fn has_table(&self) -> bool {
        self.table.is_some()
    }

    pub(super) fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// Return `None` if the state cannot finish.
    #[inline]
    pub(super) fn upper(&self, state: SimulationState) -> Option<u32> {
        match &self.table {
            Some(bound) => bound.upper(state),
            None => Some(u32::from(self.ceiling.target)),
        }
    }

    pub(super) fn locate(&self, effects: Effects) -> Option<Place> {
        self.table.as_ref()?.locate(Node {
            effects,
            after_poor: false,
        })
    }

    #[inline]
    pub(super) fn upper_at(&self, place: Option<Place>, state: SimulationState) -> Option<u32> {
        let (Some(bound), Some(place)) = (&self.table, place) else {
            return self.upper(state);
        };
        debug_assert_eq!(self.locate(state.effects), Some(place));
        debug_assert_eq!(state.unreliable_quality, 0);
        bound.upper_at(place, state, u32::from(state.quality))
    }

    pub(in crate::tropical) fn root_may_reach_cap(&self) -> bool {
        !self.ceiling().below_cap()
    }

    #[inline]
    pub(in crate::tropical) fn may_reach_cap(&self, state: SimulationState) -> bool {
        self.upper(state) >= Some(u32::from(self.ceiling.target))
    }
}
