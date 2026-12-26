//! A pooled table and the quality target used for its construction.
use super::{
    Effects, SimulationState, Statistics,
    bound::{BuiltBound, Frozen, PlannedBound, Refusals},
};
use crate::tropical::bound_table::BoundTable;
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use std::num::NonZeroU8;

pub(in crate::tropical) struct PooledQualityBound {
    ceiling: Ceiling,
    bound: BuiltBound,
    /// Why better tables were not built.
    refusals: Refusals,
}

#[derive(Clone, Copy)]
pub(super) struct Ceiling {
    target: u16,
    upper: u16,
}

impl Ceiling {
    /// The ceiling from the bound of the initial state. Return `None` if the bound is `None`,
    /// which means that the craft cannot finish.
    ///
    /// A missing table has its own function, `without_table`. This makes formal verification
    /// easier, because `without_table` cannot report that there is no solution.
    pub(super) fn from_root(target: u16, bound: Option<u32>) -> Option<Self> {
        let upper = bound?.min(u32::from(target)) as u16;
        Some(Self { target, upper })
    }

    /// The ceiling if there is no table. The craft might not be able to finish.
    pub(super) fn without_table(target: u16) -> Self {
        Self {
            target,
            upper: target,
        }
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

/// This only writes to the log. Formal verification treats it as a function without a body, so
/// keep the logging out of `PooledQualityBound::build`.
fn warn_unavailable(refusals: &Refusals) {
    log::warn!("Searching without a pooled bound: {refusals:?}");
}

impl PooledQualityBound {
    /// Return `NoSolution` if the bound shows that the craft cannot finish.
    pub(in crate::tropical) fn build(
        planned: PlannedBound,
        stop: &AtomicFlag,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        let _timer = ScopedTimer::new("Tropical / Pooled Bound");
        let sim = planned.settings().simulator_settings;
        let (bound, refusals) = planned.build(stop, stats)?;
        let target = sim.max_quality;
        let ceiling = match &bound {
            BuiltBound::Table(bound) => {
                let root = bound.upper(SimulationState::new(&sim));
                Ceiling::from_root(target, root).ok_or(SolverException::NoSolution)?
            }
            BuiltBound::SearchWithoutTable => {
                warn_unavailable(&refusals);
                Ceiling::without_table(target)
            }
        };
        Ok(Self {
            ceiling,
            bound,
            refusals,
        })
    }

    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.refusals.out_of_memory()
    }

    #[cfg(test)]
    pub(in crate::tropical) fn unavailable(target: u16) -> Self {
        Self {
            ceiling: Ceiling::without_table(target),
            bound: BuiltBound::SearchWithoutTable,
            refusals: Refusals::table_too_large(),
        }
    }

    #[cfg(test)]
    pub(super) fn table(&self) -> &super::bound::Bound {
        match &self.bound {
            BuiltBound::Table(bound) => bound,
            BuiltBound::SearchWithoutTable => panic!("test requires a pooled table"),
        }
    }

    pub(in crate::tropical) fn has_table(&self) -> bool {
        matches!(self.bound, BuiltBound::Table(_))
    }

    pub(super) fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// Return `None` if the state cannot finish.
    #[inline]
    pub(super) fn upper(&self, state: SimulationState) -> Option<u32> {
        match &self.bound {
            BuiltBound::Table(bound) => bound.upper(state),
            BuiltBound::SearchWithoutTable => Some(u32::from(self.ceiling.target)),
        }
    }

    pub(in crate::tropical) fn root_may_reach_cap(&self) -> bool {
        !self.ceiling().below_cap()
    }

    #[inline]
    pub(in crate::tropical) fn may_reach_cap(&self, state: SimulationState) -> bool {
        self.upper(state) >= Some(u32::from(self.ceiling.target))
    }
}

impl<'a> BoundTable for &'a PooledQualityBound {
    type Frozen = Frozen<'a>;

    fn freeze(self, effects: Effects, _: NonZeroU8) -> Option<Frozen<'a>> {
        match &self.bound {
            BuiltBound::Table(bound) => bound.freeze(effects),
            BuiltBound::SearchWithoutTable => None,
        }
    }
}
