//! One pass over increasing primitive lengths. The current labels are
//! removed before expansion. Every child is strictly deeper.
use super::{
    ContourSolver, Label, LabelsByDepth, Statistics, Trace,
    expand::{Expansion, SearchMode},
    frontier::{Frontier, LayerExpansion, Status},
    layers, policy,
};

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

    fn step(mut self, schedule: Schedule<'_>, stats: &mut Statistics) -> (Self, Status) {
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
                queued.push(label);
            }
        }
        let mut sources = layers::into_sources(queued, cut, solver.quality_bound.ceiling());
        self.frontier
            .admit(lines, &mut sources, solver.quality_bound.ceiling());
        let mut sources = sources.into_vec();
        if matches!(schedule.mode, SearchMode::Proposal) {
            policy::propose(&mut sources);
            if self.trace.len().saturating_add(sources.len()) > policy::PROPOSAL_LABELS {
                return (self, Status::ProposalLimit);
            }
        }
        let Some(sources) = self.trace.record(&sources, Label::entry) else {
            return (self, Status::TraceFull);
        };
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
        let status = layer.run(&sources, &self.trace, &mut self.frontier, stats);
        (self, status)
    }

    pub fn exhaust(mut self, schedule: Schedule<'_>, stats: &mut Statistics) -> (Self, Status) {
        while self.waiting() {
            if schedule.solver.query.stop().is_set() {
                return (self, Status::Interrupted);
            }
            let (next, status) = self.step(schedule, stats);
            self = next;
            match status {
                Status::Complete => {}
                status => return (self, status),
            }
            schedule.solver.query.report(stats.expanded_labels);
        }
        (self, Status::Complete)
    }
}
