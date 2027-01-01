//! Parent indices address the append-only history of expanded labels.
//! All passes of Contour add to one trace, so the parent of a waiting label stays valid.
use raphael_sim::Action;
use rayon::prelude::*;

use super::{Candidate, Score};
use crate::{SolverException, actions::ActionCombo};
use dp_tables::memory::{Buffer, MemoryBudget};

/// The parent of a label and the action that led to it, or `None` for the initial state.
pub(super) type Entry = Option<(u32, ActionCombo)>;

const _: () = assert!(size_of::<Entry>() == 8);

struct TraceLayer {
    /// Index in the trace of `entries[0]`.
    first: usize,
    entries: Buffer<Entry>,
}

/// The entries of each expanded layer are one allocation of the exact size, so adding a
/// layer does not copy earlier entries.
pub(super) struct Trace {
    layers: Vec<TraceLayer>,
    memory: MemoryBudget,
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

/// The index of the first of `count` new entries after `len` entries, or `None` if an index
/// would not fit.
///
/// This function cannot overflow for any arguments. That makes formal verification easier than
/// the same arithmetic inside `Trace::record` does.
fn first_index(len: usize, count: usize) -> Option<u32> {
    let end = u32::try_from(len.checked_add(count)?).ok()?;
    // `count` is not above `end`.
    Some(end - count as u32)
}

impl Trace {
    pub fn new(memory: &MemoryBudget) -> Self {
        Self {
            layers: Vec::new(),
            memory: memory.clone(),
        }
    }

    /// The bytes that `record` allocates.
    pub const fn record_bytes(labels: usize) -> usize {
        labels * size_of::<Entry>()
    }

    fn len(&self) -> usize {
        self.layers
            .last()
            .map_or(0, |layer| layer.first + layer.entries.len())
    }

    /// Add a layer. Return an error without adding it if an index would not fit in
    /// a `u32` or if there is no memory.
    pub fn record<'a, L>(
        &mut self,
        labels: &'a [L],
        entry: impl Fn(&L) -> Entry,
    ) -> Result<Recorded<'a, L>, SolverException> {
        let first = first_index(self.len(), labels.len())
            .ok_or(SolverException::SearchQueueCapacityExceeded)?;
        self.layers.try_reserve(1)?;
        self.layers.push(TraceLayer {
            first: first as usize,
            entries: self.memory.collect(labels.iter().map(entry))?,
        });
        Ok(Recorded { first, labels })
    }

    fn entry(&self, index: usize) -> Entry {
        let layer = self.layers.partition_point(|layer| layer.first <= index) - 1;
        let TraceLayer { first, entries } = &self.layers[layer];
        entries[index - first]
    }

    fn backwards(&self, mut end: Entry) -> Vec<ActionCombo> {
        let mut groups = Vec::new();
        while let Some((parent, action)) = end {
            groups.push(action);
            end = self.entry(parent as usize);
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
    let mut trace = Trace::new(&MemoryBudget::unlimited());
    let mut count = 0;
    for size in [1, 0, 3, 0, 0, 2] {
        let layer: Vec<_> = (count..count + size)
            .map(|i| Some((10 * i as u32, action)))
            .collect();
        let recorded = trace.record(&layer, |entry| *entry).unwrap();
        assert_eq!(recorded.first(), count as u32);
        for chunk in recorded
            .chunks(2)
            .chain(recorded.par_chunks(2).collect::<Vec<_>>())
        {
            // Entry i of this trace has the parent 10 * i.
            assert_eq!(chunk.labels()[0], Some((10 * chunk.first(), action)));
        }
        count += size;
    }
    assert_eq!(trace.len(), count);
    let entries: Vec<_> = (0..count).map(|i| trace.entry(i)).collect();
    assert_eq!(
        entries,
        [0, 10, 20, 30, 40, 50].map(|parent| Some((parent, action)))
    );
}

#[test]
fn a_layer_that_would_exceed_the_index_type_is_refused() {
    let entry = Some((0, ActionCombo::Single(Action::BasicTouch)));
    let mut trace = Trace {
        layers: vec![TraceLayer {
            first: u32::MAX as usize - 2,
            entries: Buffer::default(),
        }],
        memory: MemoryBudget::unlimited(),
    };
    assert!(matches!(
        trace.record(&[entry; 3], |entry| *entry),
        Err(SolverException::SearchQueueCapacityExceeded)
    ));
    assert_eq!(trace.len(), u32::MAX as usize - 2);
    let first = trace
        .record(&[entry; 2], |entry| *entry)
        .map(|recorded| recorded.first());
    assert_eq!(first, Ok(u32::MAX - 2));
    let first = trace.record(&[entry; 0], |entry| *entry);
    assert_eq!(first.map(|recorded| recorded.first()), Ok(u32::MAX));
    assert!(matches!(
        trace.record(&[entry], |entry| *entry),
        Err(SolverException::SearchQueueCapacityExceeded)
    ));
    assert_eq!(first_index(usize::MAX, 1), None);
}
