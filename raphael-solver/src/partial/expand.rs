//! Expand one live label. The upper bound is queried before progress
//! normalization. Every retained child carries the tighter of its
//! parent's bound and its own, except that a finish has an exact score.
use super::{ActionCombo, Label, Screen, SolverSettings, progress::Classes, use_action_combo};
use crate::actions::FULL_SEARCH_ACTIONS;

#[derive(Clone, Copy)]
pub(super) struct Cut {
    pub threshold: u16,
    pub best_length: u16,
    pub keep: u16,
}

impl Cut {
    pub fn eligible(self, upper: u16, lines: u16) -> bool {
        upper >= self.threshold && (upper > self.threshold || lines < self.best_length)
    }

    // Live children below the threshold can still seed the next interval.
    fn retain(self, upper: u16, lines: u16) -> bool {
        upper >= self.keep && (upper != self.threshold || lines < self.best_length)
    }
}

pub(super) enum Projection {
    Exact,
    Sampled(Classes),
}

#[derive(Clone, Copy)]
pub(super) struct Expansion {
    pub settings: SolverSettings,
    pub lines: u16,
    pub cut: Cut,
}

impl Expansion {
    fn child(
        self,
        screen: &Screen,
        projection: &Projection,
        source: Label,
        parent: usize,
        via: ActionCombo,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let Ok(mut real) = use_action_combo(&self.settings, source.real, via) else {
            return None;
        };
        let upper = if real.is_final(sim) {
            if real.progress < sim.max_progress {
                return None;
            }
            let upper = sim.max_quality.min(real.quality);
            if upper < self.cut.keep {
                return None;
            }
            upper
        } else {
            let possible = screen.upper(real);
            if possible < 0 {
                return None;
            }
            let upper = possible.min(i32::from(source.upper)) as u16;
            let lines = self.lines + u16::from(via.steps());
            if !self.cut.retain(upper, lines) {
                return None;
            }
            if let Projection::Sampled(classes) = projection {
                real.progress = classes.class(real);
            }
            upper
        };
        Some(Label {
            real,
            via,
            upper,
            parent,
            seconds: source.seconds + u16::from(via.duration()),
        })
    }

    fn emit(
        self,
        screen: &Screen,
        projection: &Projection,
        source: Label,
        parent: usize,
        out: &mut Vec<Label>,
    ) {
        for via in FULL_SEARCH_ACTIONS {
            if let Some(child) = self.child(screen, projection, source, parent, via) {
                out.push(child);
            }
        }
    }

    // Position in the trace is determined by the source, independently
    // of Rayon scheduling and of how many children preceding labels emit.
    fn batch(
        self,
        screen: &Screen,
        projection: &Projection,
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
            self.emit(screen, projection, *source, parent, &mut out);
            parent += 1;
        }
        out
    }

    pub fn block(
        self,
        screen: &Screen,
        projection: &Projection,
        sources: &[Label],
        base: usize,
    ) -> Vec<Vec<Label>> {
        use rayon::prelude::*;

        sources
            .par_chunks(128)
            .enumerate()
            .map(|(index, batch)| self.batch(screen, projection, batch, base, index))
            .collect()
    }
}
