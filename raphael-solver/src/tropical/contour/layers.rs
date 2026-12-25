//! The labels that Contour saves for lower quality intervals and the history of expanded ones.
use crate::tropical::skyline::Skyline;
use std::collections::TryReserveError;

use super::{
    Label, LabelList, PrunedLayer, QueuedLayer, append, expand::Cut, quality_bound::Ceiling,
};

/// Labels sorted by `Label::key`. Only `join` and `Expanded` create them.
#[derive(Default)]
pub(super) struct SortedLabels(Vec<Label>);

impl SortedLabels {
    /// `Label::key` starts with the `EffectsKey`, so the groups are in order.
    fn join(layer: PrunedLayer<Label>) -> Result<Self, TryReserveError> {
        let groups = layer.into_groups();
        let mut labels = Vec::new();
        labels.try_reserve_exact(groups.iter().map(Vec::len).sum())?;
        for group in groups {
            append(&mut labels, &group)?;
        }
        debug_assert!(labels.is_sorted_by_key(Label::key));
        Ok(Self(labels))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn into_vec(self) -> Vec<Label> {
        self.0
    }
}

/// Return the labels that `cut` allows and no other label dominates.
pub(super) fn into_sources(
    queued: QueuedLayer<Label>,
    cut: Cut,
    ceiling: Ceiling,
) -> Result<SortedLabels, TryReserveError> {
    let QueuedLayer { depth, mut layer } = queued;
    layer.retain(|label| cut.eligible(label.upper, depth));
    SortedLabels::join(layer.prune(depth, ceiling)?)
}

/// Add empty rows until `rows` has the index `row`.
fn grow<T: Default>(rows: &mut Vec<T>, row: usize) -> Result<(), TryReserveError> {
    rows.try_reserve((row + 1).saturating_sub(rows.len()))?;
    // This loop makes formal verification easier than `resize_with` does.
    while rows.len() <= row {
        rows.push(T::default());
    }
    Ok(())
}

// A crossing is stored at its absolute depth. A resumed pass takes the
// list of each depth and adds it to the queued labels.
pub(super) struct LabelsByDepth {
    rows: Vec<LabelList<Label>>,
}

impl LabelsByDepth {
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    /// Whether there can be labels at `depth` or deeper.
    pub fn reaches(&self, depth: u16) -> bool {
        usize::from(depth) < self.rows.len()
    }

    pub fn count(&self) -> usize {
        self.rows.iter().map(LabelList::count).sum()
    }

    pub fn save(&mut self, depth: u16, label: Label) -> Result<(), TryReserveError> {
        let row = usize::from(depth);
        grow(&mut self.rows, row)?;
        self.rows[row].push(label)
    }

    pub fn take(&mut self, depth: u16) -> LabelList<Label> {
        self.rows
            .get_mut(usize::from(depth))
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

/// Labels already expanded since the last restart, by depth.
/// `LowerBands` owns this history and drops it at a restart.
pub(super) struct Expanded {
    rows: Vec<SortedLabels>,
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

    fn merge(
        SortedLabels(old): &SortedLabels,
        SortedLabels(new): &SortedLabels,
    ) -> Result<SortedLabels, TryReserveError> {
        let mut merged = Vec::new();
        merged.try_reserve_exact(old.len() + new.len())?;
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
        Ok(SortedLabels(merged))
    }

    pub fn remove_dominated(&self, depth: u16, sources: &mut SortedLabels, ceiling: Ceiling) {
        let Some(SortedLabels(old)) = self.rows.get(usize::from(depth)) else {
            return;
        };
        let mut run = 0..0;
        sources.0.retain(|label| {
            let key = label.key();
            if run.is_empty() || old[run.start].key() != key {
                let start = run.end + old[run.end..].partition_point(|a| a.key() < key);
                let end = start + old[start..].partition_point(|a| a.key() == key);
                run = start..end;
            }
            !old[run.clone()].iter().any(|a| a.covers(*label, ceiling))
        });
    }

    /// Free the rows up to `depth`. The rest of the pass reads only deeper rows.
    pub fn free(&mut self, depth: u16) {
        for row in self.rows.iter_mut().take(usize::from(depth) + 1) {
            self.count -= std::mem::take(row).len();
        }
    }

    pub fn add(&mut self, depth: u16, sources: &SortedLabels) -> Result<(), TryReserveError> {
        // `merge` would only copy the row.
        if sources.len() == 0 {
            return Ok(());
        }
        let row = usize::from(depth);
        grow(&mut self.rows, row)?;
        self.rows[row] = Self::merge(&self.rows[row], sources)?;
        self.count += sources.len();
        Ok(())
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
    use super::LabelFields;
    use super::{ActionCombo, Pending};
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let state = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    for (steps, action) in [
        (1, ActionCombo::Single(Action::BasicTouch)),
        (2, ActionCombo::StandardTouch),
        (3, ActionCombo::AdvancedTouch),
    ] {
        let mut pending = Pending::new();
        let label = Label::from(LabelFields {
            state,
            duration: 3,
            upper: 0,
            parent: 0,
            action: Some(action),
        });
        pending.push(label).unwrap();
        for step in 1..=steps {
            assert!(pending.waiting());
            // Pruning keeps the depths of empty layers.
            pending.prune(Ceiling::without_table(0)).unwrap();
            assert_eq!(pending.next_depth(), step - 1);
            let QueuedLayer { depth, layer } = pending.advance();
            assert_eq!(depth, step - 1);
            assert_eq!(layer.count(), usize::from(step == steps));
        }
        assert!(!pending.waiting());
    }
}

#[test]
fn groups_give_the_same_sources_as_one_sort() {
    use super::LabelFields;
    use crate::tropical::layer::Layer;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, SimulationState};

    let start = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let action = super::ActionCombo::Single(Action::BasicTouch);
    let ceiling = Ceiling::without_table(1000);
    let parents = |labels: &[Label]| {
        let mut parents: Vec<u32> = labels.iter().map(|label| label.parent).collect();
        parents.sort_unstable();
        parents
    };
    // `Layer` uses several threads only for the second count.
    for count in [20_000_u32, 100_000] {
        let mut layer = Layer::default();
        let mut expected = Vec::new();
        for i in 0..count {
            let mut state = start;
            state.effects.set_inner_quiet((i % 11) as u8);
            state.effects.set_waste_not((i / 11 % 9) as u8);
            state.progress = (i * 7 % 5) as u16;
            state.quality = (i * 7919 % 997) as u16;
            state.cp = (i.wrapping_mul(104_729) % 101) as u16;
            let label = Label::from(LabelFields {
                state,
                duration: 3,
                upper: (i % 7) as u16,
                parent: i,
                action: Some(action),
            });
            layer.push(label).unwrap();
            if label.upper >= 4 {
                expected.push(label);
            }
        }
        let cut = Cut::new(super::expand::Limits {
            incumbent: 0,
            best_steps: 2,
            floor: 4,
            lowest: 4,
        });
        let queued = QueuedLayer { depth: 1, layer };
        let sources = into_sources(queued, cut, ceiling).unwrap().into_vec();
        assert!(sources.is_sorted_by_key(Label::key));
        let eligible = expected.len();
        super::prune(&mut expected, ceiling);
        assert!(sources.len() < eligible / 2);
        assert_eq!(parents(&sources), parents(&expected));
    }
}

#[test]
fn history_removes_exactly_the_labels_that_an_expanded_label_dominates() {
    use super::LabelFields;
    use crate::tropical::layer::PendingLabel;
    use crate::tropical::tests::settings;
    use rand::{Rng, SeedableRng};
    use raphael_sim::{Action, SimulationState};

    let root = SimulationState::new(&settings(&[Action::BasicTouch]).simulator_settings);
    let mut rng = rand::rngs::StdRng::seed_from_u64(0);
    let mut dropped = 0;
    for (ceiling, losses) in [10, 5]
        .map(|root| Ceiling::from_root(10, Some(root)).unwrap())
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
                    Label::from(LabelFields {
                        state,
                        duration: rng.random_range(0..6),
                        upper: 0,
                        parent: 0,
                        action: None,
                    })
                })
                .collect();
            sources.sort_by_key(Label::key);
            let fields = |l: &Label| (l.state(), l.duration);
            let expected: Vec<_> = sources
                .iter()
                .filter(|l| {
                    !before
                        .iter()
                        .any(|a| a.key() == l.key() && a.covers(**l, ceiling))
                })
                .map(fields)
                .collect();
            let total = sources.len();
            let mut sources = SortedLabels(sources);
            expanded.remove_dominated(3, &mut sources, ceiling);
            expanded.add(3, &sources).unwrap();
            let sources = sources.into_vec();
            assert_eq!(sources.iter().map(fields).collect::<Vec<_>>(), expected);
            dropped += total - sources.len();
            before.extend(&sources);
            assert_eq!(expanded.rows[3].len(), before.len());
            assert!(expanded.rows[3].0.is_sorted_by_key(Label::key));
        }
        assert_eq!(expanded.count, before.len());
        expanded.free(2);
        assert_eq!(expanded.count, before.len());
        expanded.free(3);
        assert_eq!(expanded.count, 0);
        assert_eq!(expanded.rows[3].len(), 0);
    }
    assert!(dropped > 0);
}
