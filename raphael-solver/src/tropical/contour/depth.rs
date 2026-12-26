//! One pass over increasing primitive lengths. The current labels are
//! removed before expansion. Every child is strictly deeper.
use super::{
    ContourSolver, LabelsByDepth, Statistics, Trace,
    expand::{Expansion, SearchMode},
    frontier::{Frontier, LayerExpansion},
    layers, policy,
};
use crate::SolverException;
use std::ops::ControlFlow::{self, Break};

/// The duration of a macro with more steps might not fit in a `u16`. No action takes more
/// than 3 seconds.
const MAX_STEPS: u16 = u16::MAX / 3;

#[derive(Clone, Copy)]
pub(super) struct Pass<'a> {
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
        self.saved.reaches(pending.next_depth()) || pending.waiting()
    }

    /// Expand the next layer. `Break` ends a proposal that reached its work limit.
    fn step(
        &mut self,
        pass: Pass<'_>,
        stats: &mut Statistics,
    ) -> Result<ControlFlow<()>, SolverException> {
        let solver = pass.solver;
        let settings = *solver.query.settings();
        let cut = self
            .frontier
            .cut(settings.simulator_settings.max_quality, pass.floor);
        self.frontier.drop_unused(cut);
        let depth = self.frontier.pending.next_depth();
        // The longest action combo has 3 steps. Keep this check before `advance`. It makes formal
        // verification easier, because the depth then cannot overflow in `advance`.
        if depth > MAX_STEPS - 3 {
            return Err(SolverException::SearchQueueCapacityExceeded);
        }
        let mut queued = self.frontier.pending.advance();
        queued.layer.push_list(self.saved.take(depth))?;
        let mut sources = layers::into_sources(queued, cut, solver.quality_bound.ceiling())?;
        self.frontier
            .admit(depth, &mut sources, solver.quality_bound.ceiling())?;
        let mut sources = sources.into_vec();
        if matches!(pass.mode, SearchMode::Proposal) {
            policy::propose(&mut sources);
            if self.trace.len().saturating_add(sources.len()) > policy::PROPOSAL_LABELS {
                return Ok(Break(()));
            }
        }
        // The closure makes formal verification easier than a method path does.
        #[expect(clippy::redundant_closure_for_method_calls)]
        let sources = self.trace.record(&sources, |label| label.entry())?;
        let layer = LayerExpansion {
            expansion: Expansion {
                settings,
                depth,
                cut,
            },
            mode: pass.mode,
            quality_bound: solver.quality_bound,
            stop: solver.query.stop(),
        };
        layer.run(&sources, &self.trace, &mut self.frontier, stats)
    }

    pub fn exhaust(
        mut self,
        pass: Pass<'_>,
        stats: &mut Statistics,
    ) -> Result<Self, SolverException> {
        while self.waiting() {
            if pass.solver.query.stop().is_set() {
                return Err(SolverException::Interrupted);
            }
            match self.step(pass, stats) {
                // A proposal only looks for an incumbent, so keep the one found so far.
                Err(
                    SolverException::OutOfMemory | SolverException::SearchQueueCapacityExceeded,
                ) if matches!(pass.mode, SearchMode::Proposal) => {
                    break;
                }
                result => {
                    if result?.is_break() {
                        break;
                    }
                }
            }
            pass.solver.query.report(stats.expanded_labels);
        }
        Ok(self)
    }
}
