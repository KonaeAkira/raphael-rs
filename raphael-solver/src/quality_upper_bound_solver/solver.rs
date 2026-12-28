use crate::{
    SolverException, SolverSettings,
    actions::ActionCombo,
    macros::internal_error,
    utils::{self, ProgressScale, QualityCurve, QualityCurveBuilder},
};

use bump_scope::BumpPool;
use raphael_sim::*;
use rayon::prelude::*;

use super::{
    state::{ReducedState, Template},
    template_graph::TemplateGraph,
};

#[derive(Default, Debug, Clone, Copy)]
pub struct QualityUbSolverStats {
    pub states: usize,
    pub values: usize,
}

#[derive(Clone)]
pub struct QualityUbSolverContext<'alloc> {
    allocator: &'alloc BumpPool,
    settings: SolverSettings,
    interrupt_signal: utils::AtomicFlag,
    iq_quality_lut: [u16; 11],
    durability_cost: u16,
    largest_progress_increase: u16,
    scale: ProgressScale,
}

impl QualityUbSolverContext<'_> {
    pub fn use_action(
        &self,
        state: ReducedState,
        action: ActionCombo,
    ) -> Option<(ReducedState, u16, u16)> {
        state.use_action(
            action,
            &self.settings,
            self.durability_cost,
            self.largest_progress_increase,
        )
    }

    pub fn use_virtual_ticker(&self, state: ReducedState) -> ReducedState {
        state.use_virtual_ticker(&self.settings, self.durability_cost)
    }

    /// States with less CP have no durability left and are therefore final.
    fn min_cp(&self) -> u16 {
        2 * self.durability_cost
    }

    fn curve_index(&self, cp: u16) -> Option<usize> {
        Some(usize::from(cp.checked_sub(self.min_cp())? / 2))
    }

    fn max_useful_quality(&self, template: Template) -> u16 {
        let current_quality = self.iq_quality_lut[usize::from(template.effects.inner_quiet())];
        self.settings.max_quality().saturating_sub(current_quality)
    }
}

/// The solved states of one template, in order of ascending CP.
struct SolvedTemplate<'alloc> {
    curves: Vec<QualityCurve<'alloc, u16>>,
    /// Whether more CP than that of the last curve has no benefit.
    is_maximal: bool,
}

impl<'alloc> SolvedTemplate<'alloc> {
    fn curve(&self, index: usize) -> Option<QualityCurve<'alloc, u16>> {
        let maximal_curve = self.curves.last().filter(|_| self.is_maximal);
        self.curves.get(index).or(maximal_curve).copied()
    }
}

pub struct QualityUbSolver<'alloc> {
    context: QualityUbSolverContext<'alloc>,
    initial_state: ReducedState,
    graph: TemplateGraph,
    /// Has one entry for each node of `graph`.
    solved_templates: Vec<SolvedTemplate<'alloc>>,
    stats: QualityUbSolverStats,
}

impl<'alloc> QualityUbSolver<'alloc> {
    pub fn new(
        mut settings: SolverSettings,
        interrupt_signal: utils::AtomicFlag,
        allocator: &'alloc BumpPool,
    ) -> Self {
        let durability_cost = durability_cost(&settings.simulator_settings);
        let initial_reduced_state = {
            let initial_state = SimulationState::new(&settings.simulator_settings);
            ReducedState::from_state(initial_state, &settings, durability_cost)
        };
        let tricks_headroom = {
            let hs_allowed = settings
                .simulator_settings
                .is_action_allowed::<HeartAndSoul>();
            let tricks_allowed = settings
                .simulator_settings
                .is_action_allowed::<TricksOfTheTrade>();
            if hs_allowed && tricks_allowed { 20 } else { 0 }
        };
        settings.simulator_settings.max_cp = initial_reduced_state.cp + tricks_headroom;
        Self {
            context: QualityUbSolverContext {
                allocator,
                settings,
                interrupt_signal,
                iq_quality_lut: utils::compute_iq_quality_lut(&settings),
                durability_cost,
                largest_progress_increase: utils::maximum_muscle_memory_utilization(
                    &settings.simulator_settings,
                ),
                scale: ProgressScale::new(&settings),
            },
            initial_state: initial_reduced_state,
            graph: TemplateGraph::default(),
            solved_templates: Vec::new(),
            stats: QualityUbSolverStats::default(),
        }
    }

    pub fn precompute(&mut self) -> Result<(), SolverException> {
        self.graph = TemplateGraph::new(self.initial_state, &self.context);
        self.solved_templates = (self.graph.nodes().iter())
            .map(|node| {
                let last_index = self.context.curve_index(node.max_cp);
                SolvedTemplate {
                    curves: Vec::with_capacity(last_index.map_or(0, |index| index + 1)),
                    is_maximal: false,
                }
            })
            .collect();

        for mut group in self.graph.groups() {
            for cp in (self.context.min_cp()..=self.context.settings.max_cp()).step_by(2) {
                if self.context.interrupt_signal.is_set() {
                    return Err(SolverException::Interrupted);
                }
                group.retain(|&id| self.needs_curve(id, cp));
                for (id, curve) in self.solve_group(&group, cp)? {
                    self.add_curve(id, curve);
                }
            }
        }
        Ok(())
    }

    fn needs_curve(&self, id: usize, cp: u16) -> bool {
        cp <= self.graph.nodes()[id].max_cp && !self.solved_templates[id].is_maximal
    }

    /// Requires that all earlier groups and all lower CP values are already solved.
    fn solve_group(
        &self,
        group: &[usize],
        cp: u16,
    ) -> Result<Vec<(usize, QualityCurve<'alloc, u16>)>, SolverException> {
        let create_worker_data = || {
            (
                QualityCurveBuilder::new(&self.context.scale),
                self.context.allocator.get(),
            )
        };
        group
            .par_iter()
            .with_min_len(16)
            .map_init(create_worker_data, |(curve_builder, allocator), &id| {
                let curve = self.solve_state(id, cp, curve_builder)?;
                Ok((id, curve.copy_to(allocator)))
            })
            .collect()
    }

    fn solve_state<'a>(
        &self,
        id: usize,
        cp: u16,
        curve_builder: &'a mut QualityCurveBuilder<u16>,
    ) -> Result<QualityCurve<'a, u16>, SolverException> {
        let node = &self.graph.nodes()[id];
        let max_useful_quality = self.context.max_useful_quality(node.template);
        curve_builder.clear();
        for edge in &node.edges {
            let Some(child_cp) = cp.checked_add_signed(edge.cp_change) else {
                continue;
            };
            let child_cp = child_cp.next_multiple_of(2);
            if child_cp >= self.context.min_cp() {
                let child_curve = self.get_curve(edge.child, child_cp)?;
                curve_builder.push(child_curve, edge.progress, edge.quality);
            } else if edge.progress != 0 {
                curve_builder.push_final(edge.progress, edge.quality);
            }
            if curve_builder.is_maximal(max_useful_quality) {
                break;
            }
        }
        curve_builder.finish(max_useful_quality).ok_or_else(|| {
            internal_error!(
                "QualityUbSolver state has no actions.",
                self.context.settings,
                node.template,
                cp
            )
        })
    }

    fn add_curve(&mut self, id: usize, curve: QualityCurve<'alloc, u16>) {
        let context = &self.context;
        let max_useful_quality = context.max_useful_quality(self.graph.nodes()[id].template);
        let solved_template = &mut self.solved_templates[id];
        solved_template.curves.push(curve);
        solved_template.is_maximal = curve
            .get(context.settings.max_progress(), &context.scale)
            .is_some_and(|quality| quality >= max_useful_quality);
        self.stats.states += 1;
        self.stats.values += curve.num_values(&context.scale);
    }

    fn get_curve(&self, id: usize, cp: u16) -> Result<QualityCurve<'alloc, u16>, SolverException> {
        (self.context.curve_index(cp))
            .and_then(|index| self.solved_templates[id].curve(index))
            .ok_or_else(|| {
                internal_error!(
                    "State missing from QualityUbSolver precompute.",
                    self.context.settings,
                    self.graph.nodes()[id].template,
                    cp
                )
            })
    }

    /// Returns `None` if it can be shown that `state` cannot reach max Progress.
    /// May still return `Some(...)` even when it is impossible to reach max Progress.
    pub fn quality_upper_bound(
        &self,
        mut state: SimulationState,
    ) -> Result<Option<u16>, SolverException> {
        let mut required_progress = self.context.settings.max_progress() - state.progress;
        if state.effects.muscle_memory() != 0 {
            // Assume MuscleMemory can be used to its max potential and remove the effect to reduce the number of states that need to be solved.
            required_progress =
                required_progress.saturating_sub(self.context.largest_progress_increase);
            state.effects.set_muscle_memory(0);
        }

        let reduced_state =
            ReducedState::from_state(state, &self.context.settings, self.context.durability_cost);
        let id = self.graph.get_id(reduced_state.template).ok_or_else(|| {
            internal_error!(
                "Template missing from QualityUbSolver precompute.",
                self.context.settings,
                reduced_state
            )
        })?;
        let curve = self.get_curve(id, reduced_state.cp)?;
        let quality = curve.get(required_progress, &self.context.scale);
        Ok(quality.map(|quality| {
            std::cmp::min(
                self.context.settings.max_quality(),
                state.quality.saturating_add(quality),
            )
        }))
    }

    pub fn runtime_stats(&self) -> QualityUbSolverStats {
        self.stats
    }
}

/// Calculates the CP cost to "magically" restore 5 durability
fn durability_cost(settings: &Settings) -> u16 {
    let max_durability_restore = (settings.max_durability.div_ceil(5) - 1).max(1);
    let mut cost = 100;
    if settings.is_action_allowed::<MasterMend>() {
        let cost_per_five = MasterMend::CP_COST / max_durability_restore.min(6);
        cost = std::cmp::min(cost, cost_per_five);
    }
    if settings.is_action_allowed::<Manipulation>() {
        let cost_per_five = Manipulation::CP_COST / 8;
        cost = std::cmp::min(cost, cost_per_five);
    }
    if settings.is_action_allowed::<ImmaculateMend>() {
        let cost_per_five = ImmaculateMend::CP_COST / max_durability_restore;
        cost = std::cmp::min(cost, cost_per_five);
    }
    cost
}
