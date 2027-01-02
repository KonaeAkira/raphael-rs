//! Expand the labels of one layer in parts.
use super::{
    LabelCounts,
    pareto_front::Label,
    progress_bound::ProgressInSteps,
    settings::HorizonSettings,
    step_bound::{Child, ChildBound, Frozen, LayerBound},
};
use crate::tropical::{
    bound_table::{self, BoundTable, FrozenBound},
    contour::QualityBound,
    layer::PrunedLayer,
    shared_action::SharedAction,
    state_block::{StateBlock, States},
    trace::Recorded,
};
use dp_tables::memory::{Buffer, MemoryBudget, OutOfMemory};
use raphael_sim::SimulationState;
use std::num::NonZeroU8;

/// Labels that one task expands.
pub(super) const CHUNK: usize = 96;

pub(super) const PART: usize = CHUNK * 512;

/// The parts of all groups, of at most `PART` labels each. A part can hold several small groups, so
/// that a small layer is still expanded in one step.
pub(super) fn into_parts(
    layer: PrunedLayer<Label>,
    memory: &MemoryBudget,
) -> Result<Vec<Buffer<Label>>, OutOfMemory> {
    let mut parts = Vec::new();
    let mut small: Vec<Buffer<Label>> = Vec::new();
    let mut count = 0;
    for labels in layer.into_groups().into_iter().flatten() {
        if count + labels.len() > PART {
            parts.push(concat(std::mem::take(&mut small), memory)?);
            count = 0;
        }
        count += labels.len();
        small.push(labels);
    }
    if !small.is_empty() {
        parts.push(concat(small, memory)?);
    }
    Ok(parts)
}

fn concat(
    mut lists: Vec<Buffer<Label>>,
    memory: &MemoryBudget,
) -> Result<Buffer<Label>, OutOfMemory> {
    if lists.len() == 1 {
        return Ok(lists.remove(0));
    }
    let mut joined = memory.buffer(lists.iter().map(|list| list.len()).sum())?;
    for list in lists {
        joined.extend(list.iter().copied());
    }
    Ok(joined)
}

// Worker threads borrow the prepared bounds, never the SolveContext or its callback.
pub(super) struct Expansion<'a> {
    pub(super) settings: HorizonSettings,
    pub(super) bound: LayerBound<'a>,
    pub(super) quality_bound: Option<&'a QualityBound>,
    pub(super) progress_bound: Option<&'a ProgressInSteps>,
}

impl Expansion<'_> {
    fn progress_allows(&self, bound: ChildBound<'_>, state: SimulationState) -> bool {
        self.progress_bound
            .is_none_or(|b| b.allows(state, bound.steps_left().get()))
    }

    /// Contour's bound is not checked, because its result is the same for every number of steps.
    pub(super) fn count(&self, labels: &[Label]) -> LabelCounts {
        const STEPS_FEWER: [NonZeroU8; 2] = [NonZeroU8::MIN, NonZeroU8::new(2).unwrap()];
        let mut allowed = [0; STEPS_FEWER.len()];
        for run in labels.chunk_by(|a, b| a.state.effects == b.state.effects) {
            let effects = run[0].state.effects;
            let bounds = STEPS_FEWER.map(|steps_fewer| match self.bound.after(steps_fewer) {
                Some(Child::Unfinished(bound)) => {
                    Some((bound, self.bound.freeze(effects, steps_fewer)))
                }
                _ => None,
            });
            for labels in run.chunks(StateBlock::LEN) {
                let states = States::new(labels.iter().map(|v| v.state));
                for (allowed, bounds) in allowed.iter_mut().zip(&bounds) {
                    if let Some((bound, frozen)) = bounds {
                        *allowed += self.count_block(labels, states, *bound, frozen.as_ref());
                    }
                }
            }
        }
        let [one_fewer, two_fewer] = allowed;
        LabelCounts {
            expanded: labels.len(),
            one_fewer,
            two_fewer,
        }
    }

    /// The number of `labels` that `bound` allows. `states` are their states, which all have the
    /// effects of `frozen`.
    fn count_block(
        &self,
        labels: &[Label],
        states: States,
        bound: ChildBound<'_>,
        frozen: Option<&Frozen<'_>>,
    ) -> usize {
        let Some(frozen) = frozen else {
            let allowed =
                |v: &&Label| bound.allows(v.state) && self.progress_allows(bound, v.state);
            return labels.iter().filter(allowed).count();
        };
        (labels.iter().zip(frozen.upper(states).to_array()))
            .filter(|&(v, upper)| upper >= 0 && self.progress_allows(bound, v.state))
            .count()
    }

    pub(super) fn expand(&self, labels: &Recorded<'_, Label>) -> Result<Vec<Label>, OutOfMemory> {
        // An unfinished child cannot finish if its bound is negative.
        let min_upper = 0;
        bound_table::expand(
            &self.settings,
            labels,
            self.bound,
            min_upper,
            |v, parent, shared, upper| self.child(v, parent, shared, upper),
        )
    }

    #[inline]
    fn child(
        &self,
        v: &Label,
        parent: u32,
        shared: &SharedAction<Frozen<'_>>,
        upper: Option<i32>,
    ) -> Option<Label> {
        let sim = &self.settings.simulator_settings;
        let child = self.bound.after(shared.steps())?;
        let state = shared.apply(&self.settings, v.state)?;
        let allowed = match child {
            Child::Last => state.progress >= sim.max_progress && state.quality >= sim.max_quality,
            Child::Unfinished(_) if state.is_final(sim) => false,
            Child::Unfinished(bound) => {
                debug_assert!(upper.is_none() || bound.allows(state));
                (upper.is_some() || bound.allows(state))
                    && self.progress_allows(bound, state)
                    && self
                        .quality_bound
                        .is_none_or(|b| b.may_reach_max_quality(state))
            }
        };
        if !allowed {
            return None;
        }
        Some(Label {
            state,
            slow_steps: v.slow_steps + shared.slow_steps(),
            parent,
            action: Some(shared.action()),
        })
    }
}

#[cfg(test)]
mod tests;
