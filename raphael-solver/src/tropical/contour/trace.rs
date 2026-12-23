//! Parent indices address the append-only history of expanded labels.
//! A retained crossing keeps the same history when its interval resumes.
use raphael_sim::Action;

use super::{ActionCombo, Candidate, Label, Score};

pub(super) struct Trace {
    entries: Vec<(usize, ActionCombo)>,
}

impl Trace {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn record(&mut self, layer: &[Label]) {
        for label in layer {
            self.entries.push((label.parent, label.action));
        }
    }

    fn backwards(&self, end: Label) -> Vec<ActionCombo> {
        let mut groups = Vec::new();
        groups.push(end.action);
        let mut parent = end.parent;
        while parent != usize::MAX {
            let (next, action) = self.entries[parent];
            groups.push(action);
            parent = next;
        }
        groups
    }

    fn actions(mut reversed: Vec<ActionCombo>) -> Vec<Action> {
        let mut steps = Vec::new();
        while let Some(group) = reversed.pop() {
            for action in group.actions() {
                steps.push(*action);
            }
        }
        steps
    }

    pub fn consider(&self, incumbent: &mut Option<Candidate>, target: u16, end: Label, lines: u16) {
        let score = Score {
            quality: end.state.quality,
            steps: lines,
            duration: end.duration,
        };
        if let Some(best) = incumbent
            && !score.improves(best.score, target)
        {
            return;
        }
        *incumbent = Some(Candidate {
            score,
            actions: Self::actions(self.backwards(end)),
        });
    }
}

impl Score {
    fn improves(self, other: Self, cap: u16) -> bool {
        let quality = self.quality.min(cap);
        let current = other.quality.min(cap);
        if quality != current {
            quality > current
        } else if self.steps != other.steps {
            self.steps < other.steps
        } else if self.duration != other.duration {
            self.duration < other.duration
        } else {
            self.quality > other.quality
        }
    }
}
