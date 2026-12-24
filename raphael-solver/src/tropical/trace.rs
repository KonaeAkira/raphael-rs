//! Parent indices address the append-only history of expanded labels.
//! A retained crossing keeps the same history when its interval resumes.
use raphael_sim::Action;

use super::{Candidate, Score};
use crate::actions::ActionCombo;

/// The parent of the first label.
pub(super) const ROOT: u32 = u32::MAX;

/// The parent of a label and the action that led to it.
pub(super) type Entry = (u32, ActionCombo);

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

    /// Add a layer and return the index of its first entry. Return `None` without adding it
    /// if an index would reach `ROOT`.
    pub fn record(&mut self, entries: impl ExactSizeIterator<Item = Entry>) -> Option<u32> {
        let first = self.len();
        let end = first.checked_add(entries.len())?;
        if end > ROOT as usize {
            return None;
        }
        self.layers.push(TraceLayer {
            first,
            entries: entries.collect(),
        });
        Some(first as u32)
    }

    fn entry(&self, index: usize) -> Entry {
        let layer = self.layers.partition_point(|layer| layer.first <= index) - 1;
        let TraceLayer { first, entries } = &self.layers[layer];
        entries[index - first]
    }

    fn backwards(&self, (mut parent, last): Entry) -> Vec<ActionCombo> {
        let mut groups = vec![last];
        while parent != ROOT {
            let (next, action) = self.entry(parent as usize);
            groups.push(action);
            parent = next;
        }
        groups
    }

    pub fn actions(&self, end: Entry) -> Vec<Action> {
        let mut reversed = self.backwards(end);
        let mut steps = Vec::new();
        while let Some(group) = reversed.pop() {
            for action in group.actions() {
                steps.push(*action);
            }
        }
        steps
    }

    pub fn consider(
        &self,
        incumbent: &mut Option<Candidate>,
        target: u16,
        score: Score,
        end: Entry,
    ) {
        if let Some(best) = incumbent
            && !score.improves(best.score, target)
        {
            return;
        }
        *incumbent = Some(Candidate {
            score,
            actions: self.actions(end),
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
    let action = ActionCombo::Single(Action::BasicTouch);
    let mut trace = Trace::new();
    let mut count = 0;
    for size in [1, 0, 3, 0, 0, 2] {
        let layer = (count..count + size).map(|i| (10 * i as u32, action));
        let first = trace.record(layer.collect::<Vec<_>>().into_iter());
        assert_eq!(first, Some(count as u32));
        count += size;
    }
    assert_eq!(trace.len(), count);
    let parents: Vec<u32> = (0..count).map(|i| trace.entry(i).0).collect();
    assert_eq!(parents, [0, 10, 20, 30, 40, 50]);
}

#[test]
fn a_layer_that_would_reach_the_root_index_is_refused() {
    let entry = (ROOT, ActionCombo::Single(Action::BasicTouch));
    let mut trace = Trace {
        layers: vec![TraceLayer {
            first: ROOT as usize - 2,
            entries: Box::new([]),
        }],
    };
    assert_eq!(trace.record([entry; 3].into_iter()), None);
    assert_eq!(trace.len(), ROOT as usize - 2);
    assert_eq!(trace.record([entry; 2].into_iter()), Some(ROOT - 2));
}
