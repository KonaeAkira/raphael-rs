//! A pooled table and the quality target used for its construction.
use super::{
    Effects, SimulationState, Statistics,
    bound::{BuiltBound, PlannedBound},
};
use crate::tropical::bound_table::BoundTable;
use crate::tropical::view::{BoxedView, Frozen};
use crate::utils::ScopedTimer;
use crate::{AtomicFlag, SolverException};
use dp_tables::Refusal;
use std::num::NonZeroU8;

pub(in crate::tropical) struct PooledQualityBound {
    ceiling: Ceiling,
    bound: BuiltBound,
    /// Why better tables were not built.
    refusals: Vec<Refusal>,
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
fn warn_unavailable(refusals: &[Refusal]) {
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
            BuiltBound::Table(table) => {
                let root = u32::try_from(table.upper(SimulationState::new(&sim))).ok();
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
        self.refusals.contains(&Refusal::OutOfMemory)
    }

    #[cfg(test)]
    pub(in crate::tropical) fn unavailable(target: u16) -> Self {
        Self {
            ceiling: Ceiling::without_table(target),
            bound: BuiltBound::SearchWithoutTable,
            refusals: vec![Refusal::TooLarge],
        }
    }

    #[cfg(test)]
    pub(super) fn table(&self) -> &crate::tropical::view::ContourTable {
        match &self.bound {
            BuiltBound::Table(table) => table,
            BuiltBound::SearchWithoutTable => panic!("test requires a pooled table"),
        }
    }

    pub(in crate::tropical) fn has_table(&self) -> bool {
        matches!(self.bound, BuiltBound::Table(_))
    }

    pub(in crate::tropical) fn bytes(&self) -> usize {
        match &self.bound {
            BuiltBound::Table(table) => table.bytes(),
            BuiltBound::SearchWithoutTable => 0,
        }
    }

    pub(super) fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// Return `None` if the state cannot finish.
    #[inline]
    pub(super) fn upper(&self, state: SimulationState) -> Option<u32> {
        match &self.bound {
            BuiltBound::Table(table) => u32::try_from(table.upper(state)).ok(),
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
    type Frozen = Frozen<'a, BoxedView>;

    fn freeze(self, effects: Effects, _: NonZeroU8) -> Option<Frozen<'a, BoxedView>> {
        match &self.bound {
            BuiltBound::Table(table) => table.freeze(effects),
            BuiltBound::SearchWithoutTable => None,
        }
    }
}
