//! A grouped action consumes one to three lines. After we take depth d,
//! these lists hold exactly the destinations d+1, d+2 and d+3.
use super::{Label, expand::Cut, quality_bound::Ceiling};

/// A list that grows without moving its labels. A growing `Vec` holds its old and its new
/// buffer while it copies, and then up to half of the new one is unused.
#[derive(Default)]
pub(super) struct LabelList {
    chunks: Vec<Vec<Label>>,
}

impl LabelList {
    const FIRST_CHUNK: usize = 16;
    const LARGEST_CHUNK: usize = 1 << 15;

    pub fn count(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum()
    }

    pub fn push(&mut self, label: Label) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < chunk.capacity() => chunk.push(label),
            _ => {
                let size = self.count().clamp(Self::FIRST_CHUNK, Self::LARGEST_CHUNK);
                let mut chunk = Vec::with_capacity(size);
                chunk.push(label);
                self.chunks.push(chunk);
            }
        }
    }
}

/// Join the lists of one depth, without the labels that `cut` excludes.
pub(super) fn gather(lists: [LabelList; 2], lines: u16, cut: Cut) -> Vec<Label> {
    let eligible = |label: &Label| cut.eligible(label.upper, lines);
    // A new incumbent can exclude most of the labels, so count before allocating.
    let chunks = lists.iter().flat_map(|list| &list.chunks);
    let count = chunks.flatten().filter(|label| eligible(label)).count();
    let mut labels = Vec::with_capacity(count);
    for chunk in lists.into_iter().flat_map(|list| list.chunks) {
        labels.extend(chunk.into_iter().filter(eligible));
    }
    labels
}

pub(super) struct Pending {
    now: LabelList,
    next: LabelList,
    last: LabelList,
}

impl Pending {
    pub fn new() -> Self {
        Self {
            now: LabelList::default(),
            next: LabelList::default(),
            last: LabelList::default(),
        }
    }

    pub fn seed(&mut self, root: Label) {
        self.now.push(root);
    }

    pub fn waiting(&self) -> bool {
        self.count() > 0
    }

    pub fn count(&self) -> usize {
        self.now.count() + self.next.count() + self.last.count()
    }

    pub fn advance(self) -> (LabelList, Self) {
        (
            self.now,
            Self {
                now: self.next,
                next: self.last,
                last: LabelList::default(),
            },
        )
    }

    pub fn queue(&mut self, steps: u8, label: Label) {
        match steps {
            1 => self.now.push(label),
            2 => self.next.push(label),
            _ => self.last.push(label),
        }
    }
}

// A crossing is stored at its absolute depth. A resumed pass takes the
// list of each depth, and `gather` joins it with the queued labels.
pub(super) struct LabelsByDepth {
    rows: Vec<LabelList>,
}

impl LabelsByDepth {
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    pub fn pending(&self, lines: u16) -> bool {
        usize::from(lines) < self.rows.len()
    }

    pub fn count(&self) -> usize {
        self.rows.iter().map(LabelList::count).sum()
    }

    pub fn save(&mut self, lines: u16, label: Label) {
        let depth = usize::from(lines);
        while self.rows.len() <= depth {
            self.rows.push(LabelList::default());
        }
        self.rows[depth].push(label);
    }

    pub fn take(&mut self, lines: u16) -> LabelList {
        self.rows
            .get_mut(usize::from(lines))
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

/// Labels already expanded since the last restart, by depth. Each row is sorted by `Label::key`.
/// `LowerBands` owns this history and drops it at a restart.
pub(super) struct Expanded {
    rows: Vec<Vec<Label>>,
    count: usize,
}

impl Expanded {
    pub fn new() -> Self {
        Self {
            rows: Vec::new(),
            count: 0,
        }
    }

    pub fn count(&self) -> usize {
        self.count
    }

    fn merge(old: &[Label], new: &[Label]) -> Vec<Label> {
        let mut merged = Vec::with_capacity(old.len() + new.len());
        let mut i = 0;
        for &label in old {
            while i < new.len() && new[i].key() < label.key() {
                merged.push(new[i]);
                i += 1;
            }
            merged.push(label);
        }
        while i < new.len() {
            merged.push(new[i]);
            i += 1;
        }
        merged
    }

    /// `sources` must be sorted by `Label::key`.
    pub fn remove_dominated(&self, lines: u16, sources: &mut Vec<Label>, ceiling: Ceiling) {
        let Some(old) = self.rows.get(usize::from(lines)) else {
            return;
        };
        let mut run = 0..0;
        sources.retain(|label| {
            let key = label.key();
            if run.is_empty() || old[run.start].key() != key {
                let start = run.end + old[run.end..].partition_point(|a| a.key() < key);
                let end = start + old[start..].partition_point(|a| a.key() == key);
                run = start..end;
            }
            !old[run.clone()]
                .iter()
                .any(|a| a.dominates(*label, ceiling))
        });
    }

    /// Free the rows up to depth `lines`. The rest of the pass reads only deeper rows.
    pub fn free(&mut self, lines: u16) {
        for row in self.rows.iter_mut().take(usize::from(lines) + 1) {
            self.count -= std::mem::take(row).len();
        }
    }

    /// `sources` must be sorted by `Label::key`.
    pub fn add(&mut self, lines: u16, sources: &[Label]) {
        let depth = usize::from(lines);
        if self.rows.len() <= depth {
            self.rows.resize_with(depth + 1, Vec::new);
        }
        self.count += sources.len();
        let old = std::mem::take(&mut self.rows[depth]);
        self.rows[depth] = Self::merge(&old, sources);
    }
}

#[cfg(test)]
impl LabelsByDepth {
    pub fn has_labels(&self) -> bool {
        self.count() > 0
    }
}

#[test]
fn a_queued_label_waits_for_its_depth() {
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
    let label = Label::new(state, 3, action, 0, 0);
    for steps in 1..=3 {
        let mut pending = Pending::new();
        pending.queue(steps, label);
        for step in 1..=steps {
            assert!(pending.waiting());
            let (now, rest) = pending.advance();
            assert_eq!(now.count(), usize::from(step == steps));
            pending = rest;
        }
        assert!(!pending.waiting());
    }
}

#[test]
fn gather_keeps_the_eligible_labels_in_order() {
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
    let label = |parent: usize| Label::new(state, 3, action, parent as u32, (parent % 7) as u16);
    // The first list fills several chunks of the largest size.
    let first = 3 * LabelList::LARGEST_CHUNK + 5;
    let total = first + 20;
    let mut lists = [LabelList::default(), LabelList::default()];
    for parent in 0..total {
        lists[usize::from(parent >= first)].push(label(parent));
    }
    assert_eq!(lists.each_ref().map(LabelList::count), [first, 20]);
    for list in &lists {
        let sizes = || list.chunks.iter().map(Vec::capacity);
        assert!(sizes().all(|size| size <= LabelList::LARGEST_CHUNK));
        assert!(sizes().sum::<usize>() <= 2 * list.count());
    }
    let labels = gather(lists, 1, Cut::new(0, 2, 4, 4));
    assert_eq!(labels.capacity(), labels.len());
    let parents: Vec<usize> = labels.iter().map(|label| label.parent as usize).collect();
    let expected: Vec<usize> = (0..total).filter(|parent| parent % 7 >= 4).collect();
    assert_eq!(parents, expected);
}

#[test]
fn history_removes_exactly_the_labels_that_an_expanded_label_dominates() {
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let mut dropped = 0;
    for (ceiling, losses) in [
        Ceiling::from_root(10, Some(10)),
        Ceiling::from_root(10, Some(5)),
    ]
    .into_iter()
    .flat_map(|ceiling| [1, 4].map(|losses| (ceiling, losses)))
    {
        let mut expanded = Expanded::new();
        let mut before: Vec<Label> = Vec::new();
        for _ in 0..4 {
            let mut sources: Vec<Label> = (0..200)
                .map(|_| {
                    let mut state = root;
                    state.progress = rng.random_range(0..8);
                    state.cp = rng.random_range(0..6);
                    state.durability = rng.random_range(0..6);
                    state.quality = rng.random_range(0..6);
                    state.unreliable_quality = rng.random_range(0..losses);
                    let duration = rng.random_range(0..6);
                    Label::new(state, duration, super::ActionCombo::None, 0, 0)
                })
                .collect();
            sources.sort_by_key(Label::key);
            let fields = |l: &Label| (l.state(), l.duration);
            let expected: Vec<_> = sources
                .iter()
                .filter(|l| {
                    !before
                        .iter()
                        .any(|a| a.key() == l.key() && a.dominates(**l, ceiling))
                })
                .map(fields)
                .collect();
            let total = sources.len();
            expanded.remove_dominated(3, &mut sources, ceiling);
            expanded.add(3, &sources);
            assert_eq!(sources.iter().map(fields).collect::<Vec<_>>(), expected);
            dropped += total - sources.len();
            before.extend(&sources);
            assert_eq!(expanded.rows[3].len(), before.len());
            assert!(expanded.rows[3].is_sorted_by_key(Label::key));
        }
        assert_eq!(expanded.count, before.len());
        expanded.free(2);
        assert_eq!(expanded.count, before.len());
        expanded.free(3);
        assert_eq!(expanded.count, 0);
        assert!(expanded.rows[3].is_empty());
    }
    assert!(dropped > 0);
}
