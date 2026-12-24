//! Expand one live label. The upper bound is queried before progress
//! normalization. Every retained child carries the tighter of its
//! parent's bound and its own, except that a finish has an exact score.
use super::{CheckedSettings, Label, PooledQualityBound, bound::Place, progress::Breakpoints};
use crate::tropical::shared_action::SharedAction;

/// Labels that one task expands.
const BATCH: usize = 128;

#[derive(Clone, Copy)]
pub(super) struct Cut {
    threshold: u16,
    best_length: u16,
    min_upper_to_keep: u16,
}

impl Cut {
    /// `lowest` is the lowest upper bound that is saved for a lower interval, or `floor`
    /// when none is saved.
    pub fn new(incumbent: u16, best_length: u16, floor: u16, lowest: u16) -> Self {
        debug_assert!(lowest <= floor);
        Self {
            threshold: incumbent.max(floor),
            best_length,
            min_upper_to_keep: incumbent.max(lowest),
        }
    }

    /// Whether a live child can be saved for a lower interval.
    pub fn saves(self) -> bool {
        self.min_upper_to_keep < self.threshold
    }

    /// Live children with this upper bound wait for a lower interval.
    pub fn defers(self, upper: u16) -> bool {
        upper < self.threshold
    }

    pub fn eligible(self, upper: u16, lines: u16) -> bool {
        upper >= self.threshold && (upper > self.threshold || lines < self.best_length)
    }

    // Live children below the threshold can still seed a lower interval.
    fn retain(self, upper: u16, lines: u16) -> bool {
        upper >= self.min_upper_to_keep && (upper != self.threshold || lines < self.best_length)
    }
}

#[derive(Clone, Copy)]
pub(super) enum SearchMode<'a> {
    /// Use exact progress but allow truncation to find an incumbent quickly.
    Proposal,
    /// Preserve all completions, rounding progress to equivalent breakpoints.
    Exhaustive(&'a Breakpoints),
}

#[derive(Clone, Copy)]
pub(super) struct Expansion {
    pub settings: CheckedSettings,
    pub lines: u16,
    pub cut: Cut,
}

impl Expansion {
    #[inline]
    fn child(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        source: &Label,
        parent: u32,
        shared: &SharedAction<Place>,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let mut state = shared.apply(&self.settings, source.state())?;
        let upper = if state.is_final(sim) {
            if state.progress < sim.max_progress {
                return None;
            }
            let upper = sim.max_quality.min(state.quality);
            if upper < self.cut.min_upper_to_keep {
                return None;
            }
            upper
        } else {
            let possible = quality_bound.upper_at(shared.place, state)?;
            let upper = possible.min(u32::from(source.upper)) as u16;
            let lines = self.lines + u16::from(shared.steps);
            if !self.cut.retain(upper, lines) {
                return None;
            }
            if let SearchMode::Exhaustive(breakpoints) = mode {
                state.progress = breakpoints.round_down(state);
            }
            upper
        };
        let duration = source.duration + shared.duration;
        Some(Label::new(state, duration, shared.action, parent, upper))
    }

    // Position in the trace is determined by the source, independently
    // of Rayon scheduling and of how many children preceding labels emit.
    fn batch(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        sources: &[Label],
        base: u32,
        index: usize,
    ) -> Vec<Label> {
        let mut out = Vec::new();
        // `Trace::record` checked that every index fits.
        let mut parent = base + (index * BATCH) as u32;
        let mut actions = Vec::new();
        for run in sources.chunk_by(|a, b| a.effects == b.effects) {
            actions.clear();
            actions.extend(SharedAction::all(
                &self.settings,
                run[0].effects,
                run.len(),
                |e| quality_bound.locate(e),
            ));
            for source in run {
                out.extend(
                    actions.iter().filter_map(|shared| {
                        self.child(quality_bound, mode, source, parent, shared)
                    }),
                );
                parent += 1;
            }
        }
        out
    }

    pub fn block(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        sources: &[Label],
        base: u32,
    ) -> Vec<Vec<Label>> {
        use rayon::prelude::*;

        sources
            .par_chunks(BATCH)
            .enumerate()
            .map(|(index, batch)| self.batch(quality_bound, mode, batch, base, index))
            .collect()
    }
}
