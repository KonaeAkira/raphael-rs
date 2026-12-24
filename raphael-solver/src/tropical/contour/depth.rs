//! One pass over increasing primitive lengths. The current labels are
//! removed before expansion. Every child is strictly deeper.
use super::{
    ContourSolver, LabelsByDepth, Statistics, Trace, compact,
    expand::{Expansion, SearchMode},
    frontier::{Frontier, Layer, Status},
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
    fn waiting(&self, lines: u16) -> bool {
        self.saved.pending(lines) || self.frontier.pending.waiting()
    }

    fn step(
        mut self,
        lines: u16,
        schedule: Schedule<'_>,
        stats: &mut Statistics,
    ) -> (Self, Status) {
        let solver = schedule.solver;
        let settings = solver.query.settings();
        let cut = self
            .frontier
            .cut(settings.simulator_settings.max_quality, schedule.floor);
        self.frontier.drop_unused(cut);
        let (queued, remaining) = self.frontier.pending.advance();
        self.frontier.pending = remaining;
        let mut sources = layers::gather([queued, self.saved.take(lines)], lines, cut);
        compact(&mut sources, solver.quality_bound.ceiling());
        // `compact` often removes more than half of the labels.
        sources.shrink_to_fit();
        self.frontier
            .admit(lines, &mut sources, solver.quality_bound.ceiling());
        if matches!(schedule.mode, SearchMode::Proposal) {
            policy::propose(&mut sources);
            if self.trace.len().saturating_add(sources.len()) > policy::PROPOSAL_LABELS {
                return (self, Status::ProposalLimit);
            }
        }
        let base = self.trace.record(&sources);
        let layer = Layer {
            expansion: Expansion {
                settings,
                lines,
                cut,
            },
            mode: schedule.mode,
            quality_bound: solver.quality_bound,
            stop: solver.query.stop(),
        };
        let status = layer.run(&sources, &self.trace, base, &mut self.frontier, stats);
        (self, status)
    }

    pub fn exhaust(mut self, schedule: Schedule<'_>, stats: &mut Statistics) -> (Self, Status) {
        let mut lines = 0;
        while self.waiting(lines) {
            if schedule.solver.query.stop().is_set() {
                return (self, Status::Interrupted);
            }
            let (next, status) = self.step(lines, schedule, stats);
            self = next;
            match status {
                Status::Complete => {}
                Status::ProposalLimit => return (self, Status::ProposalLimit),
                Status::Interrupted => return (self, Status::Interrupted),
            }
            schedule.solver.query.report(stats.expanded_labels);
            lines += 1;
        }
        (self, Status::Complete)
    }
}
