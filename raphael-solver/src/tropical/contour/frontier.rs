//! Destination of one layer's expansion. A buffer records first crossings
//! for each lower interval. If a band is dropped, its interval restarts at the root.
use std::{collections::VecDeque, num::NonZeroU16};

use super::{
    Candidate, Label, LabelsByDepth, Pending, Recorded, Score, Statistics, Trace,
    expand::{Cut, Expansion, SearchMode},
    layers::{Expanded, SortedLabels},
    policy,
    quality_bound::Ceiling,
};

/// How a sweep divides the qualities below its floor. `limit` applies to the pending and
/// saved labels together, and separately to the remembered labels.
#[derive(Clone, Copy)]
pub(super) struct BandPlan {
    pub span: NonZeroU16,
    pub limit: usize,
}

/// What a pass keeps so that a lower quality band can resume from it.
///
/// `bands` holds the labels cut by the floor `top`, in one list per lower band. Band `k`
/// holds upper bounds from `top - (k + 1) * span` up to but excluding `top - k * span`.
/// `expanded` is valid only together with `bands`: it holds labels whose cut children
/// are saved for every band that is still kept.
pub(super) struct LowerBands {
    top: u16,
    plan: BandPlan,
    bands: VecDeque<LabelsByDepth>,
    saved: usize,
    expanded: Expanded,
}

impl LowerBands {
    pub fn new(top: u16, plan: BandPlan) -> Self {
        let bands = top.div_ceil(plan.span.get());
        Self {
            top,
            plan,
            bands: (0..bands).map(|_| LabelsByDepth::new()).collect(),
            saved: 0,
            expanded: Expanded::new(),
        }
    }

    /// Lowest upper bound that is still saved. Equal to `top` when no band is left.
    fn floor(&self) -> u16 {
        (0..self.bands.len()).fold(self.top, |floor, _| {
            floor.saturating_sub(self.plan.span.get())
        })
    }

    fn save(&mut self, lines: u16, child: Label) {
        debug_assert!(child.upper < self.top);
        let band = (self.top - 1 - child.upper) / self.plan.span;
        // A block can hold children of a band that was dropped after its cut was taken.
        if let Some(labels) = self.bands.get_mut(usize::from(band)) {
            labels.save(lines, child);
            self.saved += 1;
        }
    }

    /// Drop the lowest bands until the saved and the `live` labels fit in the limit.
    fn shrink(&mut self, live: usize) {
        while self.saved + live > self.plan.limit
            && let Some(labels) = self.bands.pop_back()
        {
            self.saved -= labels.count();
        }
    }

    fn drop_bands(&mut self) {
        self.bands.clear();
        self.saved = 0;
    }

    /// Remove the sources that an expanded label dominates. Remember the rest if a lower
    /// band can still use them and they fit in the limit.
    fn admit(&mut self, lines: u16, sources: &mut SortedLabels, ceiling: Ceiling) {
        self.expanded.remove_dominated(lines, sources, ceiling);
        if self.bands.is_empty() {
            // The next interval restarts at the root with a new history.
            self.expanded.free(lines);
        } else if self.expanded.count() + sources.len() <= self.plan.limit {
            self.expanded.add(lines, sources);
        }
    }

    /// Take the labels of the highest band. The rest covers the bands below it.
    pub fn next_band(mut self) -> Option<(LabelsByDepth, Self)> {
        let labels = self.bands.pop_front()?;
        self.top = self.top.saturating_sub(self.plan.span.get());
        self.saved -= labels.count();
        Some((labels, self))
    }
}

pub(super) struct Frontier {
    pub pending: Pending<Label>,
    pub incumbent: Option<Candidate>,
    pub lower: Option<LowerBands>,
}

impl Frontier {
    // Once the incumbent reaches the floor, no lower interval follows.
    pub fn drop_unused(&mut self, cut: Cut) {
        if !cut.saves()
            && let Some(lower) = &mut self.lower
        {
            lower.drop_bands();
        }
    }

    pub fn admit(&mut self, lines: u16, sources: &mut SortedLabels, ceiling: Ceiling) {
        if let Some(lower) = &mut self.lower {
            lower.admit(lines, sources, ceiling);
        }
    }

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
        let lowest = self.lower.as_ref().map_or(floor, LowerBands::floor);
        Cut::new(current, best_length, floor, lowest)
    }

    fn accept(&mut self, expansion: Expansion, trace: &Trace, child: Label) {
        let sim = &expansion.settings.simulator_settings;
        let steps = child.action.steps();
        let lines = expansion.lines + u16::from(steps);
        if child.progress >= sim.max_progress {
            let score = Score {
                quality: child.quality,
                steps: lines,
                duration: child.duration,
            };
            trace.consider(&mut self.incumbent, sim.max_quality, score, child.entry());
        } else if expansion.cut.defers(child.upper) {
            if let Some(lower) = &mut self.lower {
                lower.save(lines, child);
            }
        } else {
            self.pending.push(child);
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
        if let Some(lower) = &mut self.lower {
            lower.shrink(live);
        }
        live
    }
}

pub(super) enum Status {
    Complete,
    ProposalLimit,
    Interrupted,
    /// `Trace` has no index left for the next layer.
    TraceFull,
}

// Immutable for every worker in this layer. A block reads its source's
// absolute trail position, independently of how many labels earlier blocks kept.
pub(super) struct LayerExpansion<'a> {
    pub expansion: Expansion,
    pub mode: SearchMode<'a>,
    pub quality_bound: &'a super::PooledQualityBound,
    pub stop: &'a crate::AtomicFlag,
}

impl LayerExpansion<'_> {
    pub fn run(
        self,
        sources: &Recorded<'_, Label>,
        trace: &Trace,
        frontier: &mut Frontier,
        stats: &mut Statistics,
    ) -> Status {
        for block in sources.chunks(32_768) {
            if self.stop.is_set() {
                return Status::Interrupted;
            }
            let batches = self.expansion.block(self.quality_bound, self.mode, &block);
            stats.expanded_labels = stats.expanded_labels.saturating_add(block.labels().len());
            let live = frontier.collect(self.expansion, trace, &batches, stats);
            if matches!(self.mode, SearchMode::Proposal) && live > policy::PROPOSAL_PENDING {
                return Status::ProposalLimit;
            }
            if frontier.pending.exceeds_limit() {
                // A label that is dominated now cannot lead to a better result than the label
                // that dominates it, so it does not have to wait until its layer is taken.
                frontier.pending.prune(self.quality_bound.ceiling());
            }
        }
        Status::Complete
    }
}

#[test]
fn shrink_drops_the_lowest_bands() {
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let settings = settings(&[Action::BasicTouch]);
    let state = SimulationState::new(&settings.simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
    let label = |upper| Label::new(state, 3, action, 0, upper);
    // Bands 50..80, 20..50 and 0..20.
    let plan = BandPlan {
        span: NonZeroU16::new(30).unwrap(),
        limit: 9,
    };
    let mut lower = LowerBands::new(80, plan);
    for upper in [79, 50, 49, 20, 19, 0] {
        lower.save(1, label(upper));
    }
    lower.shrink(3);
    assert_eq!((lower.floor(), lower.saved), (0, 6));
    lower.shrink(4);
    assert_eq!((lower.floor(), lower.saved), (20, 4));
    lower.save(1, label(19));
    assert_eq!(lower.saved, 4);
    let (labels, rest) = lower.next_band().unwrap();
    assert!(labels.has_labels());
    assert_eq!((rest.top, rest.floor(), rest.saved), (50, 20, 2));
    let (_, rest) = rest.next_band().unwrap();
    assert!(rest.next_band().is_none());
}
