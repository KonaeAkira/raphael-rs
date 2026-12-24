//! Parent indices address the append-only history of expanded labels.
//! A retained crossing keeps the same history when its interval resumes.
use raphael_sim::Action;

use super::{ActionCombo, Candidate, Label, ROOT, Score};

type Entry = (u32, ActionCombo);

struct TraceLayer {
    /// Index in the trace of `entries[0]`.
    first: usize,
    entries: Box<[Entry]>,
}

/// The entries of each expanded layer are one allocation of the exact size, so adding a
/// layer does not copy earlier entries.
pub(super) struct Trace {
    layers: Vec<TraceLayer>,
}

impl Trace {
    pub fn new() -> Self {
        Self { layers: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.layers
            .last()
            .map_or(0, |layer| layer.first + layer.entries.len())
    }

    /// Add a layer and return the index of its first entry.
    pub fn record(&mut self, layer: &[Label]) -> usize {
        let first = self.len();
        let entries = layer.iter().map(|label| (label.parent, label.action));
        self.layers.push(TraceLayer {
            first,
            entries: entries.collect(),
        });
        assert!(
            self.len() <= ROOT as usize,
            "a parent index must fit in u32"
        );
        first
    }

    fn entry(&self, index: usize) -> Entry {
        let layer = self.layers.partition_point(|layer| layer.first <= index) - 1;
        let TraceLayer { first, entries } = &self.layers[layer];
        entries[index - first]
    }

    fn backwards(&self, end: Label) -> Vec<ActionCombo> {
        let mut groups = Vec::new();
        groups.push(end.action);
        let mut parent = end.parent;
        while parent != ROOT {
            let (next, action) = self.entry(parent as usize);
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
            quality: end.quality,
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

#[test]
fn every_entry_is_found_across_layers_and_empty_layers() {
    use crate::tropical::tests::settings;
    use raphael_sim::SimulationState;

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = ActionCombo::Single(Action::BasicTouch);
    let label = |parent: usize| Label::new(state, 3, action, parent as u32, 0);
    let mut trace = Trace::new();
    let mut count = 0;
    for size in [1, 0, 3, 0, 0, 2] {
        let layer: Vec<Label> = (count..count + size).map(|i| label(10 * i)).collect();
        assert_eq!(trace.record(&layer), count);
        count += size;
    }
    assert_eq!(trace.len(), count);
    let parents: Vec<u32> = (0..count).map(|i| trace.entry(i).0).collect();
    assert_eq!(parents, [0, 10, 20, 30, 40, 50]);
}
