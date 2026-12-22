//! Destination of one layer's expansion. A buffer records first crossings
//! for the lower interval. If it is dropped that interval must restart.
use super::{
    Candidate, Label, Levels, Pending, Statistics, Trace,
    expand::{Cut, Expansion},
    policy,
};

pub(super) struct Buffer {
    pub lower: u16,
    pub levels: Levels,
    count: usize,
}

impl Buffer {
    pub fn new(lower: u16) -> Self {
        Self {
            lower,
            levels: Levels::new(),
            count: 0,
        }
    }

    fn save(&mut self, lines: u16, child: Label) {
        self.levels.save(lines, child);
        self.count += 1;
    }
}

pub(super) struct Frontier {
    pub pending: Pending,
    pub incumbent: Option<Candidate>,
    pub buffer: Option<Buffer>,
}

impl Frontier {
    // All blocks of a layer use this snapshot, even if an earlier block
    // has already supplied a better incumbent.
    pub fn cut(&self, cap: u16, floor: u16) -> Cut {
        let (current, best_length) = match &self.incumbent {
            Some(best) => {
                let value = best.score.quality.min(cap);
                // A shorter word below the floor cannot exclude longer winners.
                let length = if value >= floor {
                    best.score.steps
                } else {
                    u16::MAX
                };
                (value, length)
            }
            None => (0, u16::MAX),
        };
        let threshold = current.max(floor);
        let min_upper_to_keep = match &self.buffer {
            Some(buffer) => current.max(buffer.lower),
            None => threshold,
        };
        Cut {
            threshold,
            best_length,
            min_upper_to_keep,
        }
    }

    fn accept(&mut self, expansion: Expansion, trace: &Trace, child: Label) {
        let sim = &expansion.settings.simulator_settings;
        let steps = child.action.steps();
        let lines = expansion.lines + u16::from(steps);
        if child.state.progress >= sim.max_progress {
            trace.consider(&mut self.incumbent, sim.max_quality, child, lines);
        } else if child.upper < expansion.cut.threshold {
            if let Some(buffer) = &mut self.buffer {
                buffer.save(lines, child);
            }
        } else {
            self.pending.queue(steps, child);
        }
    }

    fn merge(&mut self, expansion: Expansion, trace: &Trace, batch: &[Label]) {
        for child in batch {
            self.accept(expansion, trace, *child);
        }
    }

    pub fn collect(
        &mut self,
        expansion: Expansion,
        trace: &Trace,
        batches: &[Vec<Label>],
        stats: &mut Statistics,
    ) -> usize {
        for batch in batches {
            stats.generated_labels = stats.generated_labels.saturating_add(batch.len());
            self.merge(expansion, trace, batch);
        }
        let live = self.pending.count();
        if let Some(buffer) = &self.buffer
            && buffer.count + live > policy::CACHE_PENDING
        {
            self.buffer = None;
        }
        live
    }
}

pub(super) enum Status {
    Complete,
    ProposalLimit,
    Interrupted,
}

// Immutable for every worker in this layer. A block reads its source's
// absolute trace position, independently of how many labels earlier blocks kept.
pub(super) struct Layer<'a> {
    pub expansion: Expansion,
    pub projection: &'a super::expand::Projection,
    pub quality_bound: &'a super::PooledQualityBound,
    pub stop: &'a crate::AtomicFlag,
}

impl Layer<'_> {
    pub fn run(
        self,
        sources: &[Label],
        trace: &Trace,
        base: usize,
        frontier: &mut Frontier,
        stats: &mut Statistics,
    ) -> Status {
        let mut start = 0;
        while start < sources.len() {
            if self.stop.is_set() {
                return Status::Interrupted;
            }
            let limit = start + 32_768;
            let end = if limit < sources.len() {
                limit
            } else {
                sources.len()
            };
            let block = &sources[start..end];
            let batches =
                self.expansion
                    .block(self.quality_bound, self.projection, block, base + start);
            stats.expanded_labels = stats.expanded_labels.saturating_add(block.len());
            let live = frontier.collect(self.expansion, trace, &batches, stats);
            if matches!(self.projection, super::expand::Projection::Exact)
                && live > policy::PROPOSAL_PENDING
            {
                return Status::ProposalLimit;
            }
            start = end;
        }
        Status::Complete
    }
}
