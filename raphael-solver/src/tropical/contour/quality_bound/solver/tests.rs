use super::*;
use crate::SolverSettings;
use crate::actions::{FULL_SEARCH_ACTIONS, use_action_combo};
use crate::tropical::{
    bound_table::FrozenBound,
    contour::quality_with_cp_and_durability,
    state_block::{StateBlock, States},
    tests::settings,
};
use rand::{Rng, SeedableRng, rngs::StdRng, seq::IndexedRandom};
use raphael_sim::*;
use wide::i32x8;

impl QualityBoundPlan {
    /// A plan for the first table with wide columns.
    pub(in crate::tropical) fn with_wide_columns(self, stop: &AtomicFlag) -> Self {
        let first = select(
            self.settings,
            self.quality,
            &self.memory,
            stop,
            |planned| match planned.width {
                ColumnWidth::Narrow => Err(Refusal::TooLarge.into()),
                ColumnWidth::Wide => Ok(planned),
            },
        )
        .unwrap();
        assert!(first.accepted.is_some());
        Self { first, ..self }
    }

    pub(in crate::tropical) fn without_memory(mut self) -> Self {
        self.first.refusals.push(Refusal::OutOfMemory);
        self
    }
}

/// Call `check` for the table of every width and every number of amounts of budget that share cells.
pub(in crate::tropical::contour) fn for_each_table(
    settings: &SolverSettings,
    mut check: impl FnMut(&ContourTable),
) {
    let stop = AtomicFlag::new();
    let mut tables = 0;
    let selection = select(
        CraftSettings::new(*settings).unwrap(),
        quality_with_cp_and_durability,
        &MemoryBudget::unlimited(),
        &stop,
        |planned| {
            check(&planned.table.fill(&stop)?);
            tables += 1;
            Err::<(), _>(Refusal::TooLarge.into())
        },
    );
    assert_eq!(selection.unwrap().refusals.len(), tables);
    assert!(tables >= 9);
}

mod suffixes {
    use super::*;
    use rustc_hash::FxHashMap;

    fn best_quality(
        sim: &crate::SolverSettings,
        state: SimulationState,
        best: &mut FxHashMap<SimulationState, Option<u16>>,
    ) -> Option<u16> {
        if let Some(&known) = best.get(&state) {
            return known;
        }
        let settings = &sim.simulator_settings;
        if state.is_final(settings) {
            return (state.progress >= settings.max_progress)
                .then_some(state.quality.min(settings.max_quality));
        }
        let answer = FULL_SEARCH_ACTIONS
            .iter()
            .filter_map(|&a| use_action_combo(sim, state, a).ok())
            .filter_map(|child| best_quality(sim, child, best))
            .max();
        best.insert(state, answer);
        answer
    }

    fn check_suffixes(settings: crate::SolverSettings) {
        let sim = &settings.simulator_settings;
        let mut best = FxHashMap::default();
        assert!(best_quality(&settings, SimulationState::new(sim), &mut best).is_some());
        for_each_table(&settings, |table| {
            for (&s, &score) in &best {
                if let Some(q) = score {
                    assert!(table.upper(s) >= i32::from(q), "{s:?} {sim:?} {q}");
                }
            }
        });
    }

    #[test]
    fn specialist_credit_preserves_legal_suffixes() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[
            BasicSynthesis,
            BasicTouch,
            RapidSynthesis,
            StellarSteadyHand,
            HastyTouch,
            DaringTouch,
            Veneration,
            Innovation,
            Manipulation,
            PrudentTouch,
            ByregotsBlessing,
        ]);
        let sim = &mut settings.simulator_settings;
        sim.base_quality = 101;
        sim.max_quality = 2000;
        let basic = sim.allowed_actions;
        let with_heart = basic
            .add(HeartAndSoul)
            .add(IntensiveSynthesis)
            .add(PreciseTouch)
            .add(TricksOfTheTrade);

        for backload_progress in [false, true] {
            for allowed_actions in [
                with_heart,
                basic.add(QuickInnovation),
                with_heart.add(QuickInnovation),
            ] {
                for (max_cp, max_durability, max_progress, base_progress) in
                    [(18, 25, 505, 101), (32, 30, 611, 113)]
                {
                    for stellar_steady_hand_charges in [1, 2, 3, 4] {
                        check_suffixes(crate::SolverSettings {
                            simulator_settings: Settings {
                                max_cp,
                                max_durability,
                                max_progress,
                                base_progress,
                                allowed_actions,
                                stellar_steady_hand_charges,
                                backload_progress,
                                ..settings.simulator_settings
                            },
                            ..settings
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn the_credit_for_repairs_includes_the_cp_of_tricks() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[
            BasicSynthesis,
            BasicTouch,
            HeartAndSoul,
            IntensiveSynthesis,
            TricksOfTheTrade,
            MasterMend,
        ]);
        let sim = &mut settings.simulator_settings;
        // Here Master Mend restores 3 units for 88 CP. A unit costs 29.5 CP after rounding, so
        // `DurabilityPrice` needs `extra`. This is not the case at most other durabilities.
        (sim.max_durability, sim.max_cp) = (20, 106);
        (sim.max_progress, sim.base_progress) = (505, 101);
        (sim.max_quality, sim.base_quality) = (2000, 101);
        check_suffixes(settings);
    }

    #[test]
    fn a_repair_can_restore_everything_but_the_last_point() {
        use Action::*;
        for repair in [MasterMend, ImmaculateMend] {
            let mut settings = crate::tropical::tests::settings(&[
                BasicSynthesis,
                BasicTouch,
                PreparatoryTouch,
                repair,
            ]);
            let sim = &mut settings.simulator_settings;
            (sim.max_progress, sim.base_progress) = (505, 101);
            (sim.max_quality, sim.base_quality) = (2000, 101);
            sim.max_cp = 150;
            for max_durability in [21, 26, 31] {
                settings.simulator_settings.max_durability = max_durability;
                check_suffixes(settings);
            }
        }
    }

    #[test]
    fn adversarial_bounds_cover_every_reachable_state() {
        use Action::*;
        for (max_cp, max_durability, max_progress, actions) in [
            (
                64,
                40,
                205,
                &[
                    BasicSynthesis,
                    BasicTouch,
                    StandardTouch,
                    AdvancedTouch,
                    Observe,
                    QuickInnovation,
                ][..],
            ),
            (
                90,
                30,
                505,
                &[
                    BasicSynthesis,
                    Groundwork,
                    PreparatoryTouch,
                    PreciseTouch,
                    TricksOfTheTrade,
                    HeartAndSoul,
                    GreatStrides,
                    ByregotsBlessing,
                    WasteNot,
                ],
            ),
        ] {
            let mut settings = crate::tropical::tests::settings(actions);
            let sim = &mut settings.simulator_settings;
            sim.adversarial = true;
            sim.max_cp = max_cp;
            sim.max_durability = max_durability;
            sim.max_progress = max_progress;
            sim.base_progress = 101;
            sim.base_quality = 101;
            sim.max_quality = 4000;
            check_suffixes(settings);
        }
    }
}

#[test]
fn cancellation_stops_planning() {
    let stop = AtomicFlag::new();
    stop.set();
    let settings = CraftSettings::new(settings(&[Action::BasicSynthesis])).unwrap();
    let memory = MemoryBudget::unlimited();
    let error =
        QualityBoundPlan::new(settings, quality_with_cp_and_durability, &memory, &stop).err();
    assert_eq!(error, Some(SolverException::Interrupted));
}

#[test]
fn a_state_that_cannot_finish_has_no_bound_at_any_target() {
    use Action::*;
    let stop = AtomicFlag::new();
    let memory = MemoryBudget::unlimited();
    for target in [1000, u16::MAX - 1, u16::MAX] {
        for adversarial in [false, true] {
            let mut s = settings(&[BasicTouch, PreparatoryTouch, Innovation, BasicSynthesis]);
            let sim = &mut s.simulator_settings;
            // The craft needs five actions, and each takes 10 durability. The table lets CP pay
            // for durability, so the CP must be too low for that.
            (sim.max_progress, sim.max_cp, sim.max_durability) = (600, 90, 50);
            (sim.max_quality, sim.base_quality) = (target, 1446);
            sim.adversarial = adversarial;
            let state = SimulationState {
                durability: 40,
                ..SimulationState::new(sim)
            };
            let settings = CraftSettings::new(s).unwrap();
            let planned =
                QualityBoundPlan::new(settings, quality_with_cp_and_durability, &memory, &stop)
                    .unwrap();
            let (bound, _) = planned.build(&stop, &mut Statistics::default()).unwrap();
            let BuiltBound::Table(bound) = bound else {
                panic!("every width has a table");
            };
            for quality in [0, target / 2, target] {
                assert_eq!(bound.upper(SimulationState { quality, ..state }), -1);
            }
        }
    }
}

#[test]
fn every_charge_but_one_adds_work() {
    let mut sim = settings(&[]).simulator_settings;
    let mut work = |charges| {
        sim.stellar_steady_hand_charges = charges;
        QualityBoundPlan::small_work(&sim, 100).0
    };
    let one = work(1);
    assert!(one > 0);
    assert_eq!([work(0), work(3)], [one, 3 * one]);
}

#[test]
fn a_table_that_does_not_fit_in_memory_is_replaced() {
    let settings = settings(&[Action::BasicSynthesis, Action::BasicTouch]);
    let settings = CraftSettings::new(settings).unwrap();
    let stop = AtomicFlag::new();
    let mut full = 2;
    let memory = MemoryBudget::unlimited();
    let fill = |planned: PlannedContour| {
        if full > 0 {
            full -= 1;
            return Err(Refusal::OutOfMemory.into());
        }
        planned.table.fill(&stop)
    };
    let quality = quality_with_cp_and_durability;
    let selection = select(settings, quality, &memory, &stop, fill).unwrap();
    assert!(selection.accepted.is_some());
    assert_eq!(selection.refusals, [Refusal::OutOfMemory; 2]);
}

#[test]
fn scalar_and_frozen_lookups_agree() {
    let mut rng = StdRng::seed_from_u64(0);
    let [mut dead, mut within, mut above, mut lowered_by_poor] = [0; 4];
    for adversarial in [false, true] {
        let mut s = settings(&[]);
        let sim = &mut s.simulator_settings;
        sim.allowed_actions = ActionMask::all();
        // No macro reaches this quality, so a lookup returns it only if the table has no bound.
        (sim.max_cp, sim.max_progress, sim.max_quality) = (200, 3000, 30_000);
        sim.stellar_steady_hand_charges = 1;
        sim.adversarial = adversarial;
        let sim = s.simulator_settings;
        let stop = AtomicFlag::new();
        let planned = QualityBoundPlan::new(
            CraftSettings::new(s).unwrap(),
            quality_with_cp_and_durability,
            &MemoryBudget::unlimited(),
            &stop,
        )
        .unwrap();
        let table = planned.first.accepted.unwrap().table.fill(&stop).unwrap();
        for _ in 0..2000 {
            let mut state = SimulationState::new(&sim);
            for _ in 0..rng.random_range(0..12) {
                let &action = FULL_SEARCH_ACTIONS.choose(&mut rng).unwrap();
                if let Ok(child) = use_action_combo(&s, state, action)
                    && !child.is_final(&sim)
                {
                    state = child;
                }
            }
            let states = [(); StateBlock::LEN].map(|()| SimulationState {
                cp: rng.random_range(0..=sim.max_cp),
                durability: rng.random_range(1..=sim.max_durability),
                progress: rng.random_range(0..sim.max_progress),
                quality: rng.random_range(0..5000),
                // At the sampled losses and between them.
                unreliable_quality: if adversarial {
                    sim.base_quality * rng.random_range(0..=8)
                } else {
                    0
                },
                ..state
            });
            let expected = states.map(|state| table.upper(state));
            let most = i32::from(sim.max_quality);
            let Some(frozen) = table.freeze(state.effects) else {
                assert_eq!(expected, [most; StateBlock::LEN]);
                continue;
            };
            let read = |field: fn(&SimulationState) -> u16| {
                i32x8::new(states.each_ref().map(|state| field(state).into()))
            };
            let upper = frozen.upper(States {
                cp: read(|s| s.cp),
                durability: read(|s| s.durability),
                progress: read(|s| s.progress),
                quality: read(|s| s.quality),
                unreliable_quality: read(|s| s.unreliable_quality),
            });
            assert_eq!(upper.to_array(), expected, "{:?}", state.effects);
            for (state, upper) in states.into_iter().zip(expected) {
                match upper {
                    -1 => dead += 1,
                    upper if upper == most => above += 1,
                    _ => within += 1,
                }
                let normal = table.upper(SimulationState {
                    quality: state.quality + state.unreliable_quality,
                    unreliable_quality: 0,
                    ..state
                });
                lowered_by_poor += usize::from(upper < normal);
            }
        }
    }
    println!("{dead} dead, {within} within, {above} above, {lowered_by_poor} lowered");
    assert!(dead > 100 && within > 100 && lowered_by_poor > 100);
}
