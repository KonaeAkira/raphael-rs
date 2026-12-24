//! One pass over increasing primitive lengths. The current labels are
//! removed before expansion. Every child is strictly deeper.
use super::{
    ContourSolver, Label, LabelsByDepth, Statistics, Trace,
    expand::{Expansion, SearchMode},
    frontier::{Frontier, LayerExpansion},
    layers, policy,
};
use crate::SolverException;
use std::ops::ControlFlow::{self, Break};

#[derive(Clone, Copy)]
pub(super) struct Schedule<'a> {
    pub solver: &'a ContourSolver<'a>,
    pub mode: SearchMode<'a>,
    pub floor: u16,
}

pub(super) struct SearchState {
    pub frontier: Frontier,
    pub saved: LabelsByDepth,
    pub trace: Trace,
}

impl SearchState {
    fn waiting(&self) -> bool {
        let pending = &self.frontier.pending;
        self.saved.pending(pending.next_depth()) || pending.waiting()
    }

    /// Expand the next layer. `Break` ends a proposal that reached its work limit.
    fn step(
        &mut self,
        schedule: Schedule<'_>,
        stats: &mut Statistics,
    ) -> Result<ControlFlow<()>, SolverException> {
        let solver = schedule.solver;
        let settings = solver.query.settings();
        let cut = self
            .frontier
            .cut(settings.simulator_settings.max_quality, schedule.floor);
        self.frontier.drop_unused(cut);
        let mut queued = self.frontier.pending.advance();
        let lines = queued.depth();
        for chunk in self.saved.take(lines).chunks {
            for label in chunk {
                queued.push(label)?;
            }
        }
        let mut sources = layers::into_sources(queued, cut, solver.quality_bound.ceiling())?;
        self.frontier
            .admit(lines, &mut sources, solver.quality_bound.ceiling())?;
        let mut sources = sources.into_vec();
        if matches!(schedule.mode, SearchMode::Proposal) {
            policy::propose(&mut sources);
            if self.trace.len().saturating_add(sources.len()) > policy::PROPOSAL_LABELS {
                return Ok(Break(()));
            }
        }
        let sources = self.trace.record(&sources, Label::entry)?;
        let layer = LayerExpansion {
            expansion: Expansion {
                settings,
                lines,
                cut,
            },
            mode: schedule.mode,
            quality_bound: solver.quality_bound,
            stop: solver.query.stop(),
        };
        layer.run(&sources, &self.trace, &mut self.frontier, stats)
    }

    pub fn exhaust(
        mut self,
        schedule: Schedule<'_>,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        while self.waiting() {
            if schedule.solver.query.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            if self.step(schedule, stats)?.is_break() {
                break;
            }
            schedule.solver.query.report(stats.expanded_labels);
        }
        Ok(self)
    }
}
