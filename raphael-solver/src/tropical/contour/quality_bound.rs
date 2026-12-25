//! A pooled table and the quality target used for its construction.
use super::{
    CheckedSettings, Effects, Query, SimulationState, Statistics,
    bound::{self, Frozen, Refusal},
};
use crate::SolverException;
use crate::tropical::bound_table::BoundTable;
use crate::utils::ScopedTimer;
use std::num::NonZeroU8;

pub(in crate::tropical) struct PooledQualityBound {
    ceiling: Ceiling,
    table: Option<bound::Bound>,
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

impl PooledQualityBound {
    /// Return `NoSolution` if the bound shows that the craft cannot finish.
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
        let (table, refusals) = bound::Bound::construct(settings, stop, stats)?;
        if table.is_none() {
            log::warn!("Searching without a pooled bound: {refusals:?}");
        }
        let target = sim.max_quality;
        let ceiling = match &table {
            Some(bound) => {
                let root = bound.upper(SimulationState::new(&sim));
                Ceiling::from_root(target, root).ok_or(SolverException::NoSolution)?
            }
            None => Ceiling::without_table(target),
        };
        Ok(Self {
            ceiling,
            table,
            refusals,
        })
    }

    /// Whether a better table may fit once other memory is free.
    pub(in crate::tropical) fn ran_out_of_memory(&self) -> bool {
        self.refusals.contains(&Refusal::OutOfMemory)
    }

    #[cfg(test)]
    pub(in crate::tropical) fn unavailable(target: u16) -> Self {
        Self {
            ceiling: Ceiling::without_table(target),
            table: None,
            refusals: vec![Refusal::TableTooLarge],
        }
    }

    #[cfg(test)]
    pub(in crate::tropical) fn out_of_memory(target: u16) -> Self {
        Self {
            refusals: vec![Refusal::OutOfMemory, Refusal::GraphTooLarge],
            ..Self::unavailable(target)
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
        self.table.as_ref()?.freeze(effects)
    }
}
