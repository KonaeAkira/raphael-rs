//! Compute `table.rs` from the simulator.
//!
//! A macro splits into moves for progress and moves for quality. The moves for progress cost at least
//! `Prices::progress` for what they gain. The moves for quality are walks in a graph of the effects that
//! matter for quality. Their most quality for each budget is a staircase, and `fit` puts two lines above it.
use super::*;
use crate::{AtomicFlag, SolverException, SolverSettings, TropicalSolver};
use raphael_sim::*;
use rustc_hash::FxHashMap;
use std::{collections::BTreeSet, fmt::Write};
use strum::IntoEnumIterator;

/// The potency of every action gives a whole number with these base gains.
const BASE_PROGRESS: u16 = 1000;
const BASE_QUALITY: u16 = 400;

fn crafter(level: u8, heart_and_soul: bool, quick_innovation: bool) -> Settings {
    let mut allowed_actions = ActionMask::regular();
    if heart_and_soul {
        allowed_actions = allowed_actions.add(Action::HeartAndSoul);
    }
    if quick_innovation {
        allowed_actions = allowed_actions.add(Action::QuickInnovation);
    }
    Settings {
        max_cp: 1000,
        max_durability: 1000,
        max_progress: u16::MAX,
        max_quality: u16::MAX,
        base_progress: BASE_PROGRESS,
        base_quality: BASE_QUALITY,
        job_level: level,
        allowed_actions,
        adversarial: false,
        backload_progress: false,
        stellar_steady_hand_charges: 0,
    }
}

/// The state after one action from full CP and durability.
fn step(sim: &Settings, effects: Effects, action: Action) -> Option<SimulationState> {
    let state = SimulationState {
        effects,
        ..SimulationState::new(sim)
    };
    state.use_action(action, Condition::Normal, sim).ok()
}

fn cp_cost(sim: &Settings, after: &SimulationState) -> u32 {
    4 * u32::from(sim.max_cp - after.cp)
}

fn units_used(sim: &Settings, after: &SimulationState) -> u32 {
    u32::from(sim.max_durability - after.durability).div_ceil(5)
}

/// The price of one turn of a buff.
fn turn_price(sim: &Settings, buff: Action, turns: fn(&Effects) -> u8) -> Option<u32> {
    let after = step(sim, plain(), buff)?;
    Some(cp_cost(sim, &after) / u32::from(turns(&after.effects)))
}

/// No effects, after the first step.
fn plain() -> Effects {
    Effects::new().with_special_quality_state(SpecialQualityState::Normal)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Prices {
    durability: u32,
    waste_not: Option<u32>,
    /// The cost of a gain in progress, for the action with the best rate.
    progress: (u32, u32),
    /// The most that Trained Perfection saves.
    perfection: u32,
    /// The most that Heart and Soul saves. A quality move that uses it pays this back.
    heart_and_soul: u32,
    /// What the progress of Delicate Synthesis is worth.
    delicate_synthesis: u32,
    /// The most that Muscle Memory saves.
    muscle_memory: u32,
}

impl Prices {
    fn new(sim: &Settings, durability: u16) -> Self {
        let initial = Effects::initial(sim);
        let heart = plain().with_heart_and_soul_active(initial.heart_and_soul_available());
        let waste_not = [Action::WasteNot, Action::WasteNot2]
            .into_iter()
            .filter_map(|action| turn_price(sim, action, Effects::waste_not))
            .min();
        let mut prices = Self {
            durability: durability.into(),
            waste_not,
            progress: (u32::MAX, 1),
            perfection: 0,
            heart_and_soul: 0,
            delicate_synthesis: 0,
            muscle_memory: 0,
        };
        if initial.trained_perfection_available() {
            let states = Action::iter().filter_map(|action| step(sim, heart, action));
            let saved = states.map(|after| prices.durability_cost(sim, &after));
            prices.perfection = saved.max().unwrap();
        }
        if initial.heart_and_soul_available() {
            let state = SimulationState {
                cp: 0,
                effects: heart,
                ..SimulationState::new(sim)
            };
            let after = state.use_action(Action::TricksOfTheTrade, Condition::Normal, sim);
            prices.heart_and_soul = 4 * u32::from(after.unwrap().cp);
        }

        let veneration = turn_price(sim, Action::Veneration, Effects::veneration);
        let buffs = [Some((0, 0)), veneration.map(|price| (1, price))];
        let moves = buffs.into_iter().flatten();
        let moves = moves.flat_map(|buff| Action::iter().map(move |action| (buff, action)));
        let mut muscle_memory_gain = 0;
        let mut special = Vec::new();
        for ((turns, buff_cost), action) in moves {
            let effects = heart.with_veneration(turns);
            let Some(after) = step(sim, effects, action) else {
                continue;
            };
            let gain = u32::from(after.progress);
            if gain == 0 || action == Action::MuscleMemory {
                continue;
            }
            let boosted = step(sim, effects.with_muscle_memory(1), action).unwrap();
            muscle_memory_gain = muscle_memory_gain.max(u32::from(boosted.progress) - gain);
            let cost = prices.cost(sim, &after) + buff_cost;
            match action {
                Action::DelicateSynthesis | Action::IntensiveSynthesis => {
                    special.push((action, cost, gain, buff_cost));
                }
                Action::Groundwork => {
                    prices.add_progress(cost, gain);
                    // With too little durability it gains half. Two units then pay for it, because
                    // the final action can overdraw one.
                    let short = cp_cost(sim, &after) + 2 * prices.durability + buff_cost;
                    prices.add_progress(short, gain / 2);
                }
                _ => prices.add_progress(cost, gain),
            }
        }
        for (action, cost, gain, buff_cost) in special {
            let worth = prices.progress_cost(gain);
            if action == Action::DelicateSynthesis {
                let credit = worth.saturating_sub(buff_cost);
                prices.delicate_synthesis = prices.delicate_synthesis.max(credit);
            } else {
                prices.heart_and_soul = prices.heart_and_soul.max(worth.saturating_sub(cost));
            }
        }
        if let Some(after) = step(sim, initial, Action::MuscleMemory) {
            let gain = u32::from(after.progress) + muscle_memory_gain;
            // Waste Not cannot be active in the first step.
            let cost = cp_cost(sim, &after) + units_used(sim, &after) * prices.durability;
            prices.muscle_memory = prices.progress_cost(gain).saturating_sub(cost);
        }
        prices
    }

    fn add_progress(&mut self, cost: u32, gain: u32) {
        if cost * self.progress.1 < self.progress.0.saturating_mul(gain) {
            self.progress = (cost, gain);
        }
    }

    fn progress_cost(&self, gain: u32) -> u32 {
        (self.progress.0 * gain).div_ceil(self.progress.1)
    }

    /// The price of the durability that an action uses, with or without Waste Not.
    fn durability_cost(&self, sim: &Settings, after: &SimulationState) -> u32 {
        let units = units_used(sim, after);
        let full = units * self.durability;
        match self.waste_not {
            Some(turn) if units > 0 => full.min(units.div_ceil(2) * self.durability + turn),
            _ => full,
        }
    }

    fn cost(&self, sim: &Settings, after: &SimulationState) -> u32 {
        cp_cost(sim, after) + self.durability_cost(sim, after)
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Move {
    child: usize,
    cost: u32,
    gain: u32,
}

/// The moves for quality from each state. State 0 is the root.
#[derive(Clone, PartialEq, Eq, Hash)]
struct QualityGraph(Vec<Vec<Move>>);

impl QualityGraph {
    /// Without `first_step` the macro has started with Muscle Memory.
    fn new(sim: &Settings, prices: &Prices, first_step: bool) -> Self {
        let initial = Effects::initial(sim);
        let root = plain()
            .with_combo(if first_step {
                Combo::SynthesisBegin
            } else {
                Combo::None
            })
            .with_heart_and_soul_active(initial.heart_and_soul_available())
            .with_quick_innovation_available(initial.quick_innovation_available());
        let mut states = vec![root];
        let mut ids = FxHashMap::from_iter([(root, 0)]);
        let mut moves = Vec::new();
        while let Some(&effects) = states.get(moves.len()) {
            let mut row = Vec::new();
            for action in Action::iter() {
                let Some(after) = step(sim, effects, action) else {
                    continue;
                };
                let keeps_quality = matches!(
                    action,
                    Action::GreatStrides
                        | Action::Innovation
                        | Action::QuickInnovation
                        | Action::Observe
                );
                if after.quality == 0 && !keeps_quality {
                    continue;
                }
                let mut cost = if action == Action::Reflect {
                    // Waste Not cannot be active in the first step.
                    cp_cost(sim, &after) + units_used(sim, &after) * prices.durability
                } else {
                    prices.cost(sim, &after)
                };
                if action == Action::DelicateSynthesis {
                    cost -= prices.delicate_synthesis;
                }
                let mut next = after.effects;
                if effects.heart_and_soul_active() && !next.heart_and_soul_active() {
                    cost += prices.heart_and_soul;
                }
                // Great Strides can wait for the next touch, because moves for progress can come
                // between.
                if next.great_strides() > 0 {
                    next.set_great_strides(3);
                }
                let child = *ids.entry(next).or_insert_with(|| {
                    states.push(next);
                    states.len() - 1
                });
                // Every loop costs something.
                assert!(cost > 0 || action == Action::QuickInnovation);
                row.push(Move {
                    child,
                    cost,
                    gain: after.quality.into(),
                });
            }
            moves.push(row);
        }
        Self(moves)
    }

    /// The most quality for each budget.
    fn quality(&self) -> Vec<u32> {
        let states = self.0.len();
        let budgets = MAX_BUDGET as usize + 1;
        let mut values = vec![0; budgets * states];
        for budget in 0..budgets {
            // Only Quick Innovation is free, so a second pass settles the states that can use it.
            for _ in 0..2 {
                for (state, moves) in self.0.iter().enumerate() {
                    let gains = moves.iter().filter_map(|m| {
                        let rest = budget.checked_sub(m.cost as usize)?;
                        Some(m.gain + values[rest * states + m.child])
                    });
                    values[budget * states + state] = gains.max().unwrap_or(0);
                }
            }
        }
        values.into_iter().step_by(states).collect()
    }
}

/// The two lines with the smallest area below them that are never below `quality`.
fn fit(quality: &[u32]) -> [Line; 2] {
    const SLOPES: std::ops::RangeInclusive<u16> = 1..=16;
    /// Real crafts have smaller budgets than this.
    const AREA: u64 = 4400;
    let steps: Vec<(i64, i64)> = (1..quality.len())
        .filter(|&i| quality[i] > quality[i - 1])
        .map(|i| (i as i64, quality[i].into()))
        .collect();
    if steps.is_empty() {
        return [Line {
            slope: 0,
            offset: 0,
        }; 2];
    }
    // The greatest offset for which a line with this slope is not below the steps.
    let offset = |slope: u16, steps: &[(i64, i64)]| {
        let offsets = steps.iter().map(|&(x, y)| i64::from(slope) * x - y);
        offsets.min()
    };
    let area = |lines: [Line; 2]| -> u64 {
        let top = |budget| lines[0].at(budget).max(lines[1].at(budget));
        (0..=AREA).map(top).sum()
    };
    let mut best = None;
    for slope in SLOPES {
        // The first line covers the first steps, and the second line covers the others.
        let mut offsets: Vec<(i64, usize)> = Vec::new();
        for end in 1..=steps.len() {
            let first = offset(slope, &steps[..end]).unwrap();
            match offsets.last_mut() {
                Some(last) if last.0 == first => last.1 = end,
                _ => offsets.push((first, end)),
            }
        }
        for (first, end) in offsets {
            for steeper in slope + 1..=*SLOPES.end() {
                // One line is enough if it covers all steps.
                let second =
                    offset(steeper, &steps[end..]).map_or((slope, first), |x| (steeper, x));
                let [Ok(first), Ok(second)] = [(slope, first), second].map(|(slope, offset)| {
                    u16::try_from(offset).map(|offset| Line { slope, offset })
                }) else {
                    continue;
                };
                let lines = [first, second];
                let candidate = (area(lines), lines.map(|line| (line.slope, line.offset)));
                if best.is_none_or(|best| candidate < best) {
                    best = Some(candidate);
                }
            }
        }
    }
    let (_, lines) = best.unwrap();
    lines.map(|(slope, offset)| Line { slope, offset })
}

/// `graphs` has the graph with the first step and, if Muscle Memory is allowed, the one after it.
fn lines(prices: &Prices, graphs: &[QualityGraph]) -> [Line; 2] {
    let budgets = MAX_BUDGET as usize + 1;
    // A macro that does not start with Muscle Memory cannot use what it saves.
    let mut quality = vec![0; prices.muscle_memory as usize];
    quality.extend(graphs[0].quality());
    quality.truncate(budgets);
    if let Some(graph) = graphs.get(1) {
        for (most, other) in quality.iter_mut().zip(graph.quality()) {
            *most = (*most).max(other);
        }
    }
    let lines = fit(&quality);
    for (budget, &quality) in (0..).zip(&quality) {
        assert!(lines.iter().any(|line| line.at(budget) >= quality.into()));
    }
    lines
}

fn limits() -> Vec<Limit> {
    let mut solved: FxHashMap<(Prices, Vec<QualityGraph>), [Line; 2]> = FxHashMap::default();
    let mut limits: Vec<Limit> = Vec::new();
    for level in 1..=100 {
        for (heart_and_soul, quick_innovation) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let sim = crafter(level, heart_and_soul, quick_innovation);
            if sim.is_action_allowed::<HeartAndSoul>() != heart_and_soul
                || sim.is_action_allowed::<QuickInnovation>() != quick_innovation
            {
                continue;
            }
            let prices = (4..=16).filter_map(|units| {
                repair_price(&Settings {
                    max_durability: 5 * units,
                    ..sim
                })
            });
            for durability in prices.collect::<BTreeSet<_>>() {
                let prices = Prices::new(&sim, durability);
                let mut graphs = vec![QualityGraph::new(&sim, &prices, true)];
                if sim.is_action_allowed::<MuscleMemory>() {
                    graphs.push(QualityGraph::new(&sim, &prices, false));
                }
                let key = (prices.clone(), graphs);
                let lines = solved
                    .entry(key)
                    .or_insert_with_key(|(prices, graphs)| lines(prices, graphs));
                let savings = prices.muscle_memory + prices.perfection + prices.heart_and_soul;
                let limit = Limit {
                    first_level: level,
                    last_level: level,
                    heart_and_soul,
                    quick_innovation,
                    durability,
                    savings: savings.try_into().unwrap(),
                    progress_cost: prices.progress.0.try_into().unwrap(),
                    progress: prices.progress.1.try_into().unwrap(),
                    lines: *lines,
                };
                let same = limits.iter_mut().find(|other| {
                    let levels = Limit {
                        first_level: other.first_level,
                        last_level: level - 1,
                        ..limit
                    };
                    **other == levels
                });
                match same {
                    Some(other) => other.last_level = level,
                    None => limits.push(limit),
                }
            }
        }
    }
    limits
}

/// Set `UPDATE_QUALITY_LIMITS` to write the table after a change of the simulator.
#[test]
fn table_matches_the_simulator() {
    let mut text = String::from(
        "//! `table_matches_the_simulator` writes this file.\n\
         use super::{Limit, Line};\n\n\
         #[rustfmt::skip]\n\
         pub(super) const LIMITS: &[Limit] = &[\n",
    );
    for limit in limits() {
        writeln!(text, "    {limit:?},").unwrap();
    }
    text.push_str("];\n");
    if std::env::var_os("UPDATE_QUALITY_LIMITS").is_some() {
        let path = "src/tropical/horizon/quality_limit/table.rs";
        std::fs::write(path, &text).unwrap();
    }
    let table = include_str!("table.rs").replace('\r', "");
    assert!(table == text, "the table does not match the simulator");
}

fn excludes(simulator_settings: Settings) -> bool {
    let settings = SolverSettings {
        simulator_settings,
        allow_non_max_quality_solutions: true,
    };
    check_cap(&CraftSettings::new(settings).unwrap()) == Verdict::Excluded
}

#[test]
fn excludes_only_a_cap_out_of_reach() {
    use Action::*;
    let specialist = Settings {
        max_cp: 84,
        max_durability: 25,
        max_progress: 1680,
        max_quality: 450,
        base_progress: 100,
        base_quality: 100,
        ..crafter(100, true, true)
    };
    let actions = [
        QuickInnovation,
        Reflect,
        TrainedPerfection,
        Veneration,
        Groundwork,
        PrudentSynthesis,
        PrudentSynthesis,
        HeartAndSoul,
        IntensiveSynthesis,
    ];
    let end = SimulationState::from_macro(&specialist, &actions).unwrap();
    assert_eq!((end.progress, end.quality), (1680, 450));
    assert!(!excludes(specialist));

    for adversarial in [false, true] {
        // No macro that finishes this craft has any quality.
        let sim = Settings {
            max_cp: 478,
            max_durability: 25,
            max_progress: 7128,
            max_quality: 1920,
            base_progress: 141,
            base_quality: 149,
            adversarial,
            ..crafter(100, false, false)
        };
        assert!(excludes(sim));
        // The table has no price for Trained Eye.
        let allowed_actions = sim.allowed_actions.add(TrainedEye);
        assert!(!excludes(Settings {
            allowed_actions,
            ..sim
        }));
    }
}

/// If the craft must reach full quality, the solver does not use the table, so this also compares the
/// table with the proofs of Horizon and Contour.
#[test]
fn an_excluded_cap_does_not_change_the_answer() {
    let solve = |simulator_settings, allow_non_max_quality_solutions| {
        let settings = SolverSettings {
            simulator_settings,
            allow_non_max_quality_solutions,
        };
        let actions = TropicalSolver::new(
            settings,
            Box::new(|_| {}),
            Box::new(|_| {}),
            AtomicFlag::new(),
        )
        .solve()?;
        let end = SimulationState::from_macro(&simulator_settings, &actions).unwrap();
        assert!(end.progress >= simulator_settings.max_progress);
        Ok(end.quality)
    };
    let sim = Settings {
        max_cp: 200,
        max_durability: 40,
        max_progress: 1000,
        max_quality: 2000,
        base_progress: 100,
        base_quality: 100,
        ..crafter(100, false, false)
    };
    assert!(excludes(sim));
    let most = solve(sim, true).unwrap();
    assert!(0 < most && most < sim.max_quality);
    assert_eq!(solve(sim, false), Err(SolverException::NoSolution));
    // The table must not exclude the most quality that a macro reaches.
    let reachable = Settings {
        max_quality: most,
        ..sim
    };
    assert!(!excludes(reachable));
    assert_eq!(solve(reachable, false), Ok(most));

    // No macro finishes this craft, and Contour proves it.
    let unfinishable = Settings {
        max_progress: 20_000,
        ..sim
    };
    assert!(excludes(unfinishable));
    assert_eq!(solve(unfinishable, true), Err(SolverException::NoSolution));
}
