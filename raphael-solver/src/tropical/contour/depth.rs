//! One pass over increasing primitive lengths. The current labels are
//! removed before expansion. Every child is strictly deeper.
use super::{
    Levels, PooledQualityBound, Statistics, Trace, compact,
    expand::{Expansion, Projection},
    layers,
    pass::{Frontier, Layer, Status},
    policy,
};
use crate::{AtomicFlag, SolverSettings};

pub(super) trait Report {
    fn report(&self, processed: usize);
}

#[derive(Clone, Copy)]
pub(super) struct Schedule<'a> {
    pub settings: SolverSettings,
    pub quality_bound: &'a PooledQualityBound,
    pub projection: &'a Projection,
    pub stop: &'a AtomicFlag,
    pub floor: u16,
}

pub(super) struct SearchState {
    pub frontier: Frontier,
    pub saved: Levels,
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
        let settings = schedule.settings;
        let cut = self
            .frontier
            .cut(settings.simulator_settings.max_quality, schedule.floor);
        let (mut sources, remaining) = self.frontier.pending.advance();
        self.frontier.pending = remaining;
        self.saved.drain(lines, &mut sources);
        layers::filter(&mut sources, lines, cut);
        compact(&mut sources, schedule.quality_bound.ceiling());
        let offset = self.trace.len();
        if matches!(schedule.projection, Projection::Exact) {
            policy::propose(&mut sources);
            if offset.saturating_add(sources.len()) > policy::PROPOSAL_LABELS {
                return (self, Status::ProposalLimit);
            }
        }
        self.trace.record(&sources);
        let layer = Layer {
            expansion: Expansion {
                settings,
                lines,
                cut,
            },
            projection: schedule.projection,
            quality_bound: schedule.quality_bound,
            stop: schedule.stop,
        };
        let status = layer.run(&sources, &self.trace, offset, &mut self.frontier, stats);
        (self, status)
    }

    pub fn exhaust<R: Report>(
        mut self,
        schedule: Schedule<'_>,
        reporter: &R,
        stats: &mut Statistics,
    ) -> (Self, Status) {
        let mut lines = 0;
        while self.waiting(lines) {
            if schedule.stop.is_set() {
                return (self, Status::Interrupted);
            }
            let (next, status) = self.step(lines, schedule, stats);
            self = next;
            match status {
                Status::Complete => {}
                Status::ProposalLimit => return (self, Status::ProposalLimit),
                Status::Interrupted => return (self, Status::Interrupted),
            }
            reporter.report(stats.expanded_labels);
            lines += 1;
        }
        (self, Status::Complete)
    }
}
