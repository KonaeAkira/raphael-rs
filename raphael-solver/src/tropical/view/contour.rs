//! The function of Contour's table.
use super::{
    Craft, Losses, View,
    explore::{BoxedView, Merged, Planned, QualityRule, Setup, Table, accepted},
};
use crate::{
    AtomicFlag,
    actions::{ActionCombo, FULL_SEARCH_ACTIONS},
    tropical::polyfill::{self, Repair},
    utils::maximum_muscle_memory_utilization,
};
use dp_tables::{BLOCK, BuildError, Refusal, memory::MemoryBudget};
use raphael_sim::{ActionImpl, GreatStrides, Settings};
use std::num::NonZeroUsize;

// The widths of a column in thousandths of the base progress, the best one first. Most actions are a
// multiple of the first. Rapid Synthesis is a multiple of the other two. `widths` also has wider ones.
const WIDTHS: [i32; 3] = [300, 625, 1250];
const _: () = assert!(WIDTHS[0] < WIDTHS[1] && WIDTHS[1] < WIDTHS[2]);
// The most amounts of budget that can share cells. A lookup can then round the budget up by almost
// all of them, so a table shares cells only if it does not fit otherwise.
// The limit was chosen by measuring 35 setups that need shared cells.
const MOST_SHARED: NonZeroUsize = NonZeroUsize::new(3).unwrap();
/// Half CP in one CP. Most actions spend durability in pairs of 5 points, and prices in half CP can
/// make their costs whole.
const UNITS_PER_CP: i32 = 2;
/// CP for one step of the budget. Steps of 1 CP give a tighter bound but take twice as long to fill.
/// With them, 4,411 crafts that fill a table took 20% longer to solve.
pub const CP_STEP: i32 = 2;
const BUDGET_STEP: i32 = CP_STEP * UNITS_PER_CP;
// CP for each use, because the table does not count the uses. Heart and Soul must cost more than the
// 20 CP that Tricks of the Trade restores. Both were chosen by measurement.
const HEART_AND_SOUL: i32 = 34;
const QUICK_INNOVATION: i32 = 8;
const TRICKS_CP: i32 = polyfill::TRICKS_OF_THE_TRADE_CP as i32;
const _: () = assert!(HEART_AND_SOUL > TRICKS_CP);

/// What 5 points of durability cost if the cheapest repair restores them.
#[derive(Clone, Copy, Debug)]
pub struct Durability {
    /// In half CP, rounded.
    pub price: i32,
    /// At the rounded price, a repair can restore more than it costs. `extra / per` half CP for each CP
    /// make up for that.
    pub extra: i32,
    pub per: i32,
}

impl Durability {
    pub fn new(settings: &Settings) -> Self {
        let repairs = Repair::options(settings);
        let mut cheapest = Repair { cp: 100, units: 1 };
        for repair in repairs.into_iter().flatten() {
            if repair.cp * cheapest.units < cheapest.cp * repair.units {
                cheapest = repair;
            }
        }
        let Repair { cp, units } = cheapest;
        let price = (UNITS_PER_CP * cp + units / 2) / units;
        let (mut extra, mut per) = (0, 1);
        for Repair { cp, units } in repairs.into_iter().flatten() {
            let gain = units * price - UNITS_PER_CP * cp;
            if gain * per > cp * extra {
                (extra, per) = (gain, cp);
            }
        }
        Self { price, extra, per }
    }
}

pub fn contour(craft: &Craft, repair: Durability, muscle_memory: i32) -> View {
    let mut buffs = craft.buffs;
    let mut durability = craft.durability;
    let mut progress_left = craft.progress_left;
    // Half CP.
    let mut credit = 0;
    let mut tricks = 0;

    // These buffs are worth a fixed amount, so crafts with and without them can share cells.
    if buffs.trained_perfection_available() || buffs.trained_perfection_active() {
        durability += polyfill::PERFECTION_UNITS;
    }
    if buffs.muscle_memory() > 0 {
        progress_left -= muscle_memory;
    }
    if buffs.heart_and_soul_available() {
        credit += UNITS_PER_CP * HEART_AND_SOUL;
    }
    if buffs.quick_innovation_available() {
        credit += UNITS_PER_CP * QUICK_INNOVATION;
    }
    if buffs.heart_and_soul_available() || buffs.heart_and_soul_active() {
        tricks = TRICKS_CP;
    }
    // Most touches spend 10 durability and add a stack, so this keeps their costs on whole steps.
    credit += (2 * repair.price * i32::from(buffs.inner_quiet())) % BUDGET_STEP;

    buffs = buffs
        .with_trained_perfection_available(false)
        .with_trained_perfection_active(false)
        .with_muscle_memory(0)
        .with_heart_and_soul_available(false)
        .with_quick_innovation_available(false);
    // More turns of Great Strides are never worse.
    if buffs.great_strides() > 0 {
        buffs.set_great_strides(GreatStrides::EFFECT_SET_MASK.great_strides());
    }

    let half_cp = UNITS_PER_CP * craft.cp + repair.price * durability + credit;
    View {
        buffs,
        budget: repair.per * half_cp + repair.extra * (craft.cp + tricks),
        needs: 1000 * progress_left,
        value: craft.quality,
    }
}

pub type ContourTable = Table<BoxedView>;

pub struct PlannedContour {
    pub width: ColumnWidth,
    pub table: Planned<BoxedView>,
}

/// The width of the progress columns of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnWidth {
    /// One of `WIDTHS`.
    Narrow,
    /// Wider than `WIDTHS`. The table removes fewer labels, and its bound of the initial state is
    /// often the quality cap even if the cap is out of reach.
    Wide,
}

/// The widths to try. After `WIDTHS`, each one is twice as large as the one before. With the last
/// one, all progress is less than `BLOCK` columns. A table has at least this many, so wider columns
/// would not make it smaller.
fn widths(settings: &Settings) -> impl Iterator<Item = (i32, ColumnWidth)> {
    let (base, max) = (settings.base_progress, settings.max_progress);
    let [.., widest] = WIDTHS;
    let wider = std::iter::successors(Some(widest), move |width| {
        let covered = (BLOCK as i32 - 1) * i32::from(base) * width;
        (covered < 1000 * i32::from(max)).then_some(2 * width)
    });
    let narrow = WIDTHS.map(|width| (width, ColumnWidth::Narrow));
    let wide = wider.skip(1).map(|width| (width, ColumnWidth::Wide));
    narrow.into_iter().chain(wide)
}

/// The columns of a layer in the table that is tried first.
pub fn most_columns(settings: &Settings) -> u64 {
    let width = WIDTHS[0] as u64 * u64::from(settings.base_progress);
    let columns = (1000 * u64::from(settings.max_progress)).div_ceil(width);
    columns.next_multiple_of(BLOCK as u64)
}

pub struct Selection<T> {
    pub accepted: Option<T>,
    /// The reason for each table that was refused before the accepted one.
    pub refusals: Vec<Refusal>,
}

fn setup(settings: &Settings) -> Setup {
    let mut losses = Losses::NONE;
    if settings.adversarial {
        losses = Losses::NONE_AND_ANY;
        // Poor costs at most 7.5 times the base quality, which is less than four of these steps.
        let step = settings.base_quality.saturating_mul(2);
        for i in [1, 2, 3] {
            losses = losses.with(step.saturating_mul(i));
        }
    }
    Setup {
        settings: *settings,
        actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
        losses,
    }
}

/// Offer `accept` the tables that fit in `bytes`, the tightest one first, until it takes one.
pub fn select<T>(
    settings: &Settings,
    bytes: usize,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
    quality: QualityRule,
    mut accept: impl FnMut(PlannedContour) -> Result<T, BuildError>,
) -> Result<Selection<T>, BuildError> {
    let setup = setup(settings);
    let repair = Durability::new(settings);
    let muscle_memory = i32::from(maximum_muscle_memory_utilization(settings)) + 1;
    let view = move |craft: &Craft| contour(craft, repair, muscle_memory);
    let mut refusals = Vec::new();
    let merged = Merged::new(
        &setup,
        view,
        BUDGET_STEP * repair.per,
        memory,
        stop,
        quality,
    );
    if let Some(merged) = accepted(merged, &mut refusals)? {
        for (step, width) in widths(settings) {
            let needs_step = step * i32::from(settings.base_progress);
            let accept = |planned: Planned<_>| {
                let table = planned.boxed();
                accept(PlannedContour { width, table })
            };
            let table =
                merged.whole_table(needs_step, MOST_SHARED, bytes, stop, &mut refusals, accept);
            if let Some(table) = accepted(table, &mut refusals)?.flatten() {
                return Ok(Selection {
                    accepted: Some(table),
                    refusals,
                });
            }
        }
    }
    Ok(Selection {
        accepted: None,
        refusals,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::use_action_combo;
    use crate::tropical::contour::quality_with_cp_and_durability;
    use crate::tropical::{
        TropicalSolver, bound_table::FrozenBound, state_block::States, tests::settings,
    };
    use raphael_sim::*;

    #[test]
    fn bound_is_not_below_a_solution() {
        let settings = |adversarial, backload_progress| Settings {
            max_cp: 390,
            max_durability: 40,
            max_progress: 9770,
            max_quality: 11_212,
            base_progress: 220,
            base_quality: 138,
            job_level: 100,
            allowed_actions: ActionMask::all().remove(Action::TrainedEye),
            adversarial,
            backload_progress,
            stellar_steady_hand_charges: 1,
        };
        for settings in [
            settings(false, false),
            settings(true, false),
            settings(false, true),
            settings(true, true),
        ] {
            let stop = AtomicFlag::new();
            let table = select(
                &settings,
                usize::MAX,
                &MemoryBudget::unlimited(),
                &stop,
                quality_with_cp_and_durability,
                |planned| planned.table.fill(&stop),
            );
            let table = table.unwrap().accepted.unwrap();
            let solver = crate::SolverSettings {
                simulator_settings: settings,
                allow_non_max_quality_solutions: true,
            };
            let nothing = |_: &_| {};
            let mut solver = TropicalSolver::new(
                solver,
                Box::new(nothing),
                Box::new(|_| {}),
                AtomicFlag::new(),
            );
            let actions = solver.solve().unwrap();
            let mut state = SimulationState::new(&settings);
            let last = SimulationState::from_macro(&settings, &actions).unwrap();
            let reached = i32::from(last.quality.min(settings.max_quality));
            for action in actions {
                let upper = table.upper(state);
                assert!(upper >= reached, "{state:?}");
                // The table has no crafts in the middle of a combo.
                if let Some(frozen) = table.freeze(state.effects) {
                    let uppers = frozen.upper(States::new([state; 8].into_iter()));
                    assert_eq!(uppers.to_array(), [upper; 8], "{state:?}");
                }
                state = state
                    .use_action(action, Condition::Normal, &settings)
                    .unwrap();
            }
        }
    }

    #[test]
    fn tables_are_tried_from_the_tightest_until_one_is_accepted() {
        let mut settings = settings(&[Action::BasicSynthesis]).simulator_settings;
        // At a width of 1250 the progress needs 12 columns, so one wider table is tried. The
        // durability is enough for the progress, so that a table is planned at every width.
        (settings.base_progress, settings.max_progress) = (100, 1_500);
        settings.max_durability = 200;
        let mut tried = Vec::new();
        let selection = select(
            &settings,
            usize::MAX,
            &MemoryBudget::unlimited(),
            &AtomicFlag::new(),
            quality_with_cp_and_durability,
            |planned| {
                tried.push((planned.width, planned.table.estimate().budget_rounding));
                Err::<(), _>(Refusal::OutOfMemory.into())
            },
        )
        .unwrap();
        let widths = [ColumnWidth::Narrow; 3]
            .into_iter()
            .chain([ColumnWidth::Wide]);
        let expected: Vec<_> = widths
            .flat_map(|width| [0, 1, 2].map(|rounding| (width, rounding)))
            .collect();
        assert_eq!(tried, expected);
        assert!(selection.accepted.is_none());
        assert_eq!(selection.refusals, [Refusal::OutOfMemory; 12]);
    }

    #[test]
    fn a_table_without_memory_is_too_large() {
        let settings = settings(&[Action::BasicSynthesis]).simulator_settings;
        let selection = select(
            &settings,
            1,
            &MemoryBudget::unlimited(),
            &AtomicFlag::new(),
            quality_with_cp_and_durability,
            Ok,
        )
        .unwrap();
        assert!(selection.accepted.is_none());
        assert!(selection.refusals.iter().all(|&r| r == Refusal::TooLarge));
    }

    #[test]
    fn the_widths_double_until_the_columns_fit_in_one_block() {
        let mut settings = settings(&[Action::BasicSynthesis]).simulator_settings;
        for base in [1, 7, 300, u16::MAX] {
            for max in [1, 6_600, u16::MAX] {
                (settings.base_progress, settings.max_progress) = (base, max);
                let widths: Vec<_> = widths(&settings).collect();
                let columns =
                    |width: i32| (1000 * u64::from(max)).div_ceil(u64::from(base) * width as u64);
                let (first, wider) = widths.split_at(WIDTHS.len());
                assert_eq!(first, WIDTHS.map(|width| (width, ColumnWidth::Narrow)));
                assert!(columns(widths[widths.len() - 1].0) < BLOCK as u64);
                for (&(before, _), &(width, kind)) in widths[first.len() - 1..].iter().zip(wider) {
                    assert_eq!((width, kind), (2 * before, ColumnWidth::Wide));
                    assert!(columns(before) >= BLOCK as u64);
                }
            }
        }
    }

    #[test]
    fn four_steps_cover_the_largest_loss() {
        let mut settings = settings(&[]);
        settings.simulator_settings.allowed_actions = ActionMask::all();
        settings.simulator_settings.adversarial = true;
        let sim = &settings.simulator_settings;
        let mut largest = 0;
        for (inner_quiet, innovation, great_strides) in (0..=10)
            .flat_map(|i| [0, 1].map(|j| [0, 1].map(|k| (i, j, k))))
            .flatten()
        {
            let mut state = SimulationState::new(sim);
            state.effects = (state.effects)
                .with_combo(Combo::None)
                .with_special_quality_state(SpecialQualityState::Normal)
                .with_inner_quiet(inner_quiet)
                .with_innovation(innovation)
                .with_great_strides(great_strides);
            for combo in FULL_SEARCH_ACTIONS {
                if let Ok(after) = use_action_combo(&settings, state, combo) {
                    largest = largest.max(after.unreliable_quality);
                }
            }
        }
        let step = 2 * sim.base_quality;
        assert!(3 * step < largest && largest < 4 * step, "{largest}");
        assert_eq!(
            setup(sim).losses.values(),
            [0, step, 2 * step, 3 * step, u16::MAX]
        );
    }
}
