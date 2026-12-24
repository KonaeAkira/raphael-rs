//! Expand one live label. The upper bound is queried before progress
//! normalization. Every retained child carries the tighter of its
//! parent's bound and its own, except that a finish has an exact score.
use super::{
    ActionCombo, CheckedSettings, Label, PooledQualityBound, progress::Breakpoints,
    use_action_combo,
};
use crate::actions::FULL_SEARCH_ACTIONS;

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
    fn child(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        source: Label,
        parent: usize,
        action: ActionCombo,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let Ok(mut state) = use_action_combo(&self.settings, source.state, action) else {
            return None;
        };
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
            let possible = quality_bound.upper(state);
            if possible < 0 {
                return None;
            }
            let upper = possible.min(i32::from(source.upper)) as u16;
            let lines = self.lines + u16::from(action.steps());
            if !self.cut.retain(upper, lines) {
                return None;
            }
            if let SearchMode::Exhaustive(breakpoints) = mode {
                state.progress = breakpoints.round_down(state);
            }
            upper
        };
        Some(Label {
            state,
            action,
            upper,
            parent,
            duration: source.duration + u16::from(action.duration()),
        })
    }

    fn emit(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        source: Label,
        parent: usize,
        out: &mut Vec<Label>,
    ) {
        for action in FULL_SEARCH_ACTIONS {
            if let Some(child) = self.child(quality_bound, mode, source, parent, action) {
                out.push(child);
            }
        }
    }

    // Position in the trace is determined by the source, independently
    // of Rayon scheduling and of how many children preceding labels emit.
    fn batch(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        sources: &[Label],
        base: usize,
        index: usize,
    ) -> Vec<Label> {
        let mut out = Vec::new();
        let mut parent = base + index * 128;
        #[expect(
            clippy::explicit_counter_loop,
            reason = "the extracted loop tracks each parent index explicitly"
        )]
        for source in sources {
            self.emit(quality_bound, mode, *source, parent, &mut out);
            parent += 1;
        }
        out
    }

    pub fn block(
        self,
        quality_bound: &PooledQualityBound,
        mode: SearchMode<'_>,
        sources: &[Label],
        base: usize,
    ) -> Vec<Vec<Label>> {
        use rayon::prelude::*;

        sources
            .par_chunks(128)
            .enumerate()
            .map(|(index, batch)| self.batch(quality_bound, mode, batch, base, index))
            .collect()
    }
}
