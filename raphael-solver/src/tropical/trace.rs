//! Parent indices address the append-only history of expanded labels.
//! A retained crossing keeps the same history when its interval resumes.
use raphael_sim::Action;
use rayon::prelude::*;

use super::{Candidate, Score};
use crate::{SolverException, actions::ActionCombo};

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

/// Labels that `Trace::record` added, and the index in the trace of the first one.
pub(super) struct Recorded<'a, L> {
    first: u32,
    labels: &'a [L],
}

impl<'a, L: Sync> Recorded<'a, L> {
    pub fn first(&self) -> u32 {
        self.first
    }

    pub fn labels(&self) -> &'a [L] {
        self.labels
    }

    pub fn chunks(&self, size: usize) -> impl Iterator<Item = Self> {
        let first = self.first;
        (self.labels.chunks(size).enumerate())
            .map(move |(i, labels)| Self::chunk(first, i * size, labels))
    }

    pub fn par_chunks(&self, size: usize) -> impl IndexedParallelIterator<Item = Self> {
        let first = self.first;
        (self.labels.par_chunks(size).enumerate())
            .map(move |(i, labels)| Self::chunk(first, i * size, labels))
    }

    // `Trace::record` checked that every index fits.
    fn chunk(first: u32, start: usize, labels: &'a [L]) -> Self {
        Self {
            first: first + start as u32,
            labels,
        }
    }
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

    /// Add a layer. Return an error without adding it if an index would reach `ROOT` or if
    /// there is no memory.
    pub fn record<'a, L>(
        &mut self,
        labels: &'a [L],
        entry: impl Fn(&L) -> Entry,
    ) -> Result<Recorded<'a, L>, SolverException> {
        let first = self.len();
        if labels.len() > ROOT as usize - first {
            return Err(SolverException::SearchQueueCapacityExceeded);
        }
        let mut entries = Vec::new();
        entries.try_reserve_exact(labels.len())?;
        entries.extend(labels.iter().map(entry));
        self.layers.push(TraceLayer {
            first,
            entries: entries.into_boxed_slice(),
        });
        Ok(Recorded {
            first: first as u32,
            labels,
        })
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
        let layer: Vec<_> = (count..count + size)
            .map(|i| (10 * i as u32, action))
            .collect();
        let recorded = trace.record(&layer, |entry| *entry).unwrap();
        assert_eq!(recorded.first(), count as u32);
        for chunk in recorded
            .chunks(2)
            .chain(recorded.par_chunks(2).collect::<Vec<_>>())
        {
            // Entry i of this trace has the parent 10 * i.
            assert_eq!(chunk.labels()[0].0, 10 * chunk.first());
        }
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
    assert!(matches!(
        trace.record(&[entry; 3], |entry| *entry),
        Err(SolverException::SearchQueueCapacityExceeded)
    ));
    assert_eq!(trace.len(), ROOT as usize - 2);
    let first = trace
        .record(&[entry; 2], |entry| *entry)
        .map(|recorded| recorded.first());
    assert_eq!(first, Ok(ROOT - 2));
}
