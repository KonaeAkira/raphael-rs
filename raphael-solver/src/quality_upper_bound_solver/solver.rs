use std::collections::BinaryHeap;

use crate::{
    SolverException, SolverSettings,
    actions::FULL_SEARCH_ACTIONS,
    macros::internal_error,
    utils::{self, ProgressScale, QualityCurve, QualityCurveBuilder},
};

use bump_scope::{BumpPool, BumpPoolGuard};
use raphael_sim::*;
use rayon::iter::{IndexedParallelIterator, IntoParallelRefMutIterator, ParallelIterator};
use rustc_hash::FxHashMap;

use super::state::ReducedState;

#[derive(Default, Debug, Clone, Copy)]
pub struct QualityUbSolverStats {
    pub states: usize,
    pub values: usize,
}

#[derive(Clone)]
struct QualityUbSolverContext<'alloc> {
    allocator: &'alloc BumpPool,
    settings: SolverSettings,
    interrupt_signal: utils::AtomicFlag,
    iq_quality_lut: [u16; 11],
    durability_cost: u16,
    largest_progress_increase: u16,
    scale: ProgressScale,
    initial_template_data: TemplateData,
    initial_reduced_cp: u16,
}

#[derive(Debug, Clone, Default)]
struct TemplateRecord<'alloc> {
    /// Indexed by `(cp - min_solved_cp) / 2`
    slots: Vec<Option<QualityCurve<'alloc>>>,
    /// Minimum CP at which the template reaches max Progress and max Quality,
    /// or `None` if it never does.
    required_cp_for_max: Option<u16>,
}

pub struct QualityUbSolver<'alloc> {
    context: QualityUbSolverContext<'alloc>,
    templates: FxHashMap<TemplateData, TemplateRecord<'alloc>>,
    stats: QualityUbSolverStats,
}

pub struct QualityUbSolverShard<'main, 'alloc> {
    context: &'main QualityUbSolverContext<'alloc>,
    templates: &'main FxHashMap<TemplateData, TemplateRecord<'alloc>>,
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
                initial_template_data: TemplateData::new(
                    initial_reduced_state.effects,
                    initial_reduced_state.compressed_unreliable_quality,
                ),
                initial_reduced_cp: initial_reduced_state.cp,
            },
            templates: FxHashMap::default(),
            stats: QualityUbSolverStats::default(),
        }
    }

    pub fn create_shard<'main>(&'main self) -> QualityUbSolverShard<'main, 'alloc> {
        QualityUbSolverShard {
            context: &self.context,
            templates: &self.templates,
        }
    }

    fn generate_precompute_templates(&self) -> Box<[Template]> {
        let mut max_instantiated_cp = FxHashMap::<TemplateData, u16>::default();
        let mut heap = BinaryHeap::<(u16, TemplateData)>::default();

        heap.push((
            self.context.initial_reduced_cp,
            self.context.initial_template_data,
        ));

        while let Some((cp, template_data)) = heap.pop() {
            let entry = max_instantiated_cp.entry(template_data).or_default();
            if cp <= *entry {
                continue;
            }
            *entry = cp;
            let state = ReducedState {
                cp,
                compressed_unreliable_quality: template_data.compressed_unreliable_quality,
                effects: template_data.effects,
            };
            let mut push_successor = |new_state: ReducedState| {
                // Need to cover `cuq - 1` as well because of rounding.
                let cuq = new_state.compressed_unreliable_quality;
                for cuq in cuq.saturating_sub(1)..=cuq {
                    let new_template_data = TemplateData::new(new_state.effects, cuq);
                    let known_cp = max_instantiated_cp
                        .get(&new_template_data)
                        .copied()
                        .unwrap_or_default();
                    if new_state.cp > known_cp {
                        heap.push((new_state.cp, new_template_data));
                    }
                }
            };
            for action in FULL_SEARCH_ACTIONS {
                if let Some((new_state, _, _)) = state.use_action(
                    action,
                    &self.context.settings,
                    self.context.durability_cost,
                    self.context.largest_progress_increase,
                ) {
                    push_successor(new_state);
                }
            }
            push_successor(
                state.use_virtual_ticker(&self.context.settings, self.context.durability_cost),
            );
        }

        max_instantiated_cp
            .into_iter()
            .map(|(template_data, max_cp)| Template::new(max_cp, template_data))
            .collect()
    }

    fn min_solved_cp(&self) -> u16 {
        2 * self.context.durability_cost
    }

    fn lookup_slot(&self, state: &ReducedState) -> Option<QualityCurve<'alloc>> {
        lookup_slot(&self.templates, self.min_solved_cp(), state)
    }

    pub fn precompute(&mut self) -> Result<(), SolverException> {
        let min_solved_cp = self.min_solved_cp();
        let all_templates = self.generate_precompute_templates();

        self.templates = all_templates
            .iter()
            .map(|template| {
                let num_slots = 1 + template
                    .max_instantiated_cp
                    .saturating_sub(min_solved_cp)
                    .div_ceil(2);
                let record = TemplateRecord {
                    slots: vec![None; usize::from(num_slots)],
                    required_cp_for_max: None,
                };
                (template.data, record)
            })
            .collect();

        // States are computed in order of less CP to more CP.
        // States currently being computed assume that child states have already been computed.
        // This is the reason why states with HeartAndSoul and QuickInnovation available must be computed separately.
        // HeartAndSoul enables the use of TricksOfTrade, which restores CP.
        // QuickInnovation requires no CP (and no durability, so durability cost in terms of CP is 0).
        for (heart_and_soul, quick_innovation) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let max_charges = self
                .context
                .settings
                .simulator_settings
                .stellar_steady_hand_charges;
            for stellar_steady_hand in 0..=max_charges {
                let mut templates: Vec<_> = all_templates
                    .iter()
                    .filter(|template| {
                        template.data.effects.heart_and_soul_available() == heart_and_soul
                            && template.data.effects.quick_innovation_available()
                                == quick_innovation
                            && template.data.effects.stellar_steady_hand_charges()
                                == stellar_steady_hand
                    })
                    .copied()
                    .collect();
                // 2 * durability_cost is the minimum CP a state must have to not be considered "final".
                // See `ReducedState::is_final` for details.
                for cp in (min_solved_cp..=self.context.settings.max_cp()).step_by(2) {
                    if self.context.interrupt_signal.is_set() {
                        return Err(SolverException::Interrupted);
                    }
                    let solved_states = templates
                        .par_iter_mut()
                        // Avoid initializing too many builders and allocators.
                        .with_min_len(16)
                        .filter_map(|template| {
                            template.instantiate(cp).map(|state| (template, state))
                        })
                        .map_init(
                            || {
                                (
                                    QualityCurveBuilder::new(&self.context.scale),
                                    self.context.allocator.get(),
                                )
                            },
                            |(curve_builder, allocator),
                             (template, state)|
                             -> Result<_, SolverException> {
                                let curve =
                                    self.solve_precompute_state(curve_builder, allocator, state)?;
                                let template_is_maximal = {
                                    // A template is "maximal" if there is no benefit of solving it with higher CP
                                    let required_quality =
                                        self.context.settings.max_quality().saturating_sub(
                                            self.context.iq_quality_lut
                                                [usize::from(state.effects.inner_quiet())],
                                        );
                                    curve
                                        .get(
                                            self.context.settings.max_progress(),
                                            &self.context.scale,
                                        )
                                        .is_some_and(|quality| quality >= required_quality)
                                };
                                if template_is_maximal {
                                    template.required_cp_for_max_progress_and_quality = Some(cp);
                                }
                                Ok((template.data, curve))
                            },
                        )
                        .collect::<Result<Vec<_>, SolverException>>()?;
                    self.stats.states += solved_states.len();
                    for (template_data, curve) in solved_states {
                        self.stats.values += curve.num_values(&self.context.scale);
                        let slots = &mut self.templates.get_mut(&template_data).unwrap().slots;
                        let index = usize::from((cp - min_solved_cp) / 2);
                        slots[index] = Some(curve);
                    }
                }
                for template in templates {
                    if let Some(required_cp) = template.required_cp_for_max_progress_and_quality {
                        self.templates
                            .get_mut(&template.data)
                            .unwrap()
                            .required_cp_for_max = Some(required_cp);
                    }
                }
            }
        }
        Ok(())
    }

    fn solve_precompute_state(
        &self,
        curve_builder: &mut QualityCurveBuilder,
        allocator: &BumpPoolGuard<'alloc>,
        state: ReducedState,
    ) -> Result<QualityCurve<'alloc>, SolverException> {
        let max_useful_quality =
            self.context.settings.max_quality().saturating_sub(
                self.context.iq_quality_lut[usize::from(state.effects.inner_quiet())],
            );
        curve_builder.clear();
        for action in FULL_SEARCH_ACTIONS {
            if let Some((new_state, progress, quality)) = state.use_action(
                action,
                &self.context.settings,
                self.context.durability_cost,
                self.context.largest_progress_increase,
            ) {
                let gain = self.context.scale.round_up(progress);
                if !new_state.is_final(self.context.durability_cost) {
                    if let Some(child_curve) = self.lookup_slot(&new_state) {
                        curve_builder.push(child_curve, gain, quality);
                    } else {
                        return Err(internal_error!(
                            "Required precompute state does not exist.",
                            self.context.settings,
                            action,
                            state,
                            new_state
                        ));
                    }
                } else if progress != 0 {
                    curve_builder.push_final(gain, quality);
                }
                if curve_builder.is_maximal(max_useful_quality) {
                    break;
                }
            }
        }
        curve_builder
            .finish(max_useful_quality)
            .map(|curve| curve.copy_to(allocator))
            .ok_or_else(|| {
                internal_error!(
                    "QualityUbSolver state has no actions.",
                    self.context.settings,
                    state
                )
            })
    }

    pub fn runtime_stats(&self) -> QualityUbSolverStats {
        self.stats
    }
}

impl<'main, 'alloc> QualityUbSolverShard<'main, 'alloc> {
    fn lookup_shared(&self, state: &ReducedState) -> Option<QualityCurve<'alloc>> {
        lookup_slot(self.templates, 2 * self.context.durability_cost, state)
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

        let template_data = TemplateData::new(
            reduced_state.effects,
            reduced_state.compressed_unreliable_quality,
        );
        if let Some(record) = self.templates.get(&template_data)
            && let Some(required_cp_for_max) = record.required_cp_for_max
            && reduced_state.cp >= required_cp_for_max
        {
            let reduced_state = ReducedState {
                cp: required_cp_for_max,
                ..reduced_state
            };
            if let Some(curve) = self.lookup_shared(&reduced_state)
                && let Some(quality) =
                    curve.get(self.context.settings.max_progress(), &self.context.scale)
                && quality.saturating_add(state.quality) >= self.context.settings.max_quality()
            {
                return Ok(Some(self.context.settings.max_quality()));
            } else {
                return Err(internal_error!(
                    "Maximal template list is inconsistent with actual solved states.",
                    self.context.settings,
                    reduced_state
                ));
            }
        }

        let curve = self.lookup_shared(&reduced_state).ok_or_else(|| {
            internal_error!(
                "State missing from QualityUbSolver precompute.",
                self.context.settings,
                reduced_state
            )
        })?;
        let quality = curve.get(required_progress, &self.context.scale);
        Ok(quality.map(|quality| {
            std::cmp::min(
                self.context.settings.max_quality(),
                state.quality.saturating_add(quality),
            )
        }))
    }
}

fn lookup_slot<'alloc>(
    templates: &FxHashMap<TemplateData, TemplateRecord<'alloc>>,
    min_solved_cp: u16,
    state: &ReducedState,
) -> Option<QualityCurve<'alloc>> {
    let data = TemplateData::new(state.effects, state.compressed_unreliable_quality);
    let record = templates.get(&data)?;
    let cp = record
        .required_cp_for_max
        .map_or(state.cp, |required_cp| state.cp.min(required_cp));
    let index = usize::from(cp.checked_sub(min_solved_cp)? / 2);
    *record.slots.get(index)?
}

/// Calculates the CP cost to "magically" restore 5 durability
fn durability_cost(settings: &Settings) -> u16 {
    let mut cost = 100;
    if settings.is_action_allowed::<MasterMend>() {
        let cost_per_five =
            MasterMend::CP_COST / std::cmp::min(6, settings.max_durability.div_ceil(5) - 1);
        cost = std::cmp::min(cost, cost_per_five);
    }
    if settings.is_action_allowed::<Manipulation>() {
        let cost_per_five = Manipulation::CP_COST / 8;
        cost = std::cmp::min(cost, cost_per_five);
    }
    if settings.is_action_allowed::<ImmaculateMend>() {
        let cost_per_five = ImmaculateMend::CP_COST / (settings.max_durability.div_ceil(5) - 1);
        cost = std::cmp::min(cost, cost_per_five);
    }
    cost
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Ord, Eq, Hash)]
struct TemplateData {
    effects: Effects,
    compressed_unreliable_quality: u8,
}

impl TemplateData {
    pub fn new(effects: Effects, compressed_unreliable_quality: u8) -> Self {
        Self {
            effects,
            compressed_unreliable_quality,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Template {
    /// The maximum amount of CP the template can be instantiated with.
    ///
    /// The purpose of this limit is to avoid instantiating unreachable states.
    /// For example, if the solve configuration has a max CP of 500, then instantiating a template with Waste Not II at 450 CP is not useful as the instantiated state cannot be reached from the initial state using any action sequence.
    max_instantiated_cp: u16,

    /// Minimum amount of CP required for the instantiated state to reach max Progress and max Quality.
    ///
    /// This also takes into account the minimum existing Quality of the state (e.g. a template with 10 Inner Quiet must already have some Quality, so it's not necessary for the template to reach max Quality on its own).
    required_cp_for_max_progress_and_quality: Option<u16>,

    data: TemplateData,
}

impl Template {
    pub fn new(max_cp: u16, data: TemplateData) -> Self {
        Self {
            max_instantiated_cp: max_cp,
            required_cp_for_max_progress_and_quality: None,
            data,
        }
    }

    pub fn instantiate(&self, cp: u16) -> Option<ReducedState> {
        if cp > self.max_instantiated_cp {
            return None;
        }
        if let Some(max_cp) = self.required_cp_for_max_progress_and_quality
            && cp > max_cp
        {
            return None;
        }
        Some(ReducedState {
            cp,
            compressed_unreliable_quality: self.data.compressed_unreliable_quality,
            effects: self.data.effects,
        })
    }
}
