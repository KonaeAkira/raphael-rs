//! Destination of one layer's expansion. A buffer records first crossings
//! for the lower interval. If it is dropped that interval must restart.
use super::{
    Candidate, Label, LabelsByDepth, Pending, Statistics, Trace,
    expand::{Cut, Expansion, SearchMode},
    policy,
};

pub(super) struct DeferredLabels {
    floor: u16,
    pub labels: LabelsByDepth,
    count: usize,
}

impl DeferredLabels {
    pub fn new(floor: u16) -> Self {
        Self {
            floor,
            labels: LabelsByDepth::new(),
            count: 0,
        }
    }

    fn save(&mut self, lines: u16, child: Label) {
        self.labels.save(lines, child);
        self.count += 1;
    }
}

pub(super) struct Frontier {
    pub pending: Pending,
    pub incumbent: Option<Candidate>,
    pub deferred: Option<DeferredLabels>,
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
        let min_upper_to_keep = match &self.deferred {
            Some(deferred) => current.max(deferred.floor),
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
            if let Some(deferred) = &mut self.deferred {
                deferred.save(lines, child);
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
        if let Some(deferred) = &self.deferred
            && deferred.count + live > policy::CACHE_PENDING
        {
            self.deferred = None;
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
// absolute trail position, independently of how many labels earlier blocks kept.
pub(super) struct Layer<'a> {
    pub expansion: Expansion,
    pub mode: SearchMode<'a>,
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
            let batches = self
                .expansion
                .block(self.quality_bound, self.mode, block, base + start);
            stats.expanded_labels = stats.expanded_labels.saturating_add(block.len());
            let live = frontier.collect(self.expansion, trace, &batches, stats);
            if matches!(self.mode, SearchMode::Proposal) && live > policy::PROPOSAL_PENDING {
                return Status::ProposalLimit;
            }
            start = end;
        }
        Status::Complete
    }
}

#[test]
fn crossing_the_pending_limit_discards_the_whole_deferred_set() {
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let settings = settings(&[Action::BasicTouch]);
    let cap = settings.max_quality();
    let mut frontier = Frontier {
        pending: Pending::new(),
        incumbent: None,
        deferred: Some(DeferredLabels::new(50)),
    };
    // The limit is expressed in labels. Model an already full cache without
    // allocating the entire production budget in a unit test.
    frontier.deferred.as_mut().unwrap().count = policy::CACHE_PENDING;
    let expansion = Expansion {
        settings,
        lines: 0,
        cut: frontier.cut(cap, 80),
    };
    let trace = Trace::new();
    let mut stats = Statistics::default();
    frontier.collect(expansion, &trace, &[], &mut stats);
    assert_eq!(frontier.cut(cap, 80).min_upper_to_keep, 50);

    let child = Label {
        state: SimulationState::new(&settings.simulator_settings),
        action: super::ActionCombo::Single(Action::BasicTouch),
        duration: 3,
        parent: 0,
        upper: 60,
    };
    frontier.collect(expansion, &trace, &[vec![child]], &mut stats);
    assert!(frontier.deferred.is_none());
    assert_eq!(frontier.cut(cap, 80).min_upper_to_keep, 80);
}
