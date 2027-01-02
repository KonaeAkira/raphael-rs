//! An upper bound on the reward over all lengths, from prices alone.
//!
//! States that differ only in the turns left of Waste Not, Innovation or Veneration, or only in
//! whether Poor can hit, form a class. A class has the moves of all its states, so every legal
//! macro is a walk through the classes, apart from repairs. The term of a move is what a state
//! holds after it divided by what it held before. Unused resources have nonnegative value, so the
//! value at any prices is an upper bound.
use super::{
    state::{ResourceChange, budget},
    template_graph::{AFTER_NORMAL, TemplateGraph},
};
use crate::{
    AtomicFlag,
    tropical::{
        polyfill::{PERFECTION_UNITS, Repair},
        template_graph::Template,
    },
};
use dp_tables::Outcomes;
use raphael_sim::*;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use tropical_algebra::{
    Monomial,
    simplex::{Simplex, Solution, Unsolved},
};

/// The coefficient is the reward. The variables are in the order of the constants below.
type Holdings = Monomial<9>;
const CP: Holdings = Holdings::variable(0);
const DURABILITY: Holdings = Holdings::variable(1);
/// The demand that is covered beyond that of the craft.
const GAIN: Holdings = Holdings::variable(2);
const STEADY_HAND: Holdings = Holdings::variable(3);
const HEART_AND_SOUL: Holdings = Holdings::variable(4);
const QUICK_INNOVATION: Holdings = Holdings::variable(5);
/// Turns left of a buff.
const WASTE_NOT: Holdings = Holdings::variable(6);
const INNOVATION: Holdings = Holdings::variable(7);
const VENERATION: Holdings = Holdings::variable(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Move {
    child: usize,
    term: Holdings,
}

/// What the states of a class have in common.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    rest: Effects,
    /// One bit each for Waste Not, Innovation and Veneration.
    active: u8,
}

impl Key {
    fn new(node: &Template) -> Self {
        let mut e = node.buffs;
        let bit = |turns, i| u8::from(turns > 0) << i;
        // The guard only decides whether Poor can hit.
        if e.quality_actions_allowed() {
            e.set_special_quality_state(SpecialQualityState::Normal);
        }
        Self {
            rest: e.with_waste_not(0).with_innovation(0).with_veneration(0),
            active: bit(e.waste_not(), 0) | bit(e.innovation(), 1) | bit(e.veneration(), 2),
        }
    }

    /// The same key without some of the active buffs.
    fn weaker(self) -> impl Iterator<Item = Self> {
        (0..self.active)
            .filter(move |active| active & !self.active == 0)
            .map(move |active| Self { active, ..self })
    }

    /// Whether `other` is this key or a weaker one.
    fn includes(self, other: Self) -> bool {
        self.rest == other.rest && other.active & !self.active == 0
    }
}

/// What the classes need to know about a node.
struct Member {
    class: usize,
    turns: Holdings,
    /// See `Template::unreliable_level`.
    unreliable_level: u8,
}

struct Partition<'a> {
    graph: &'a TemplateGraph,
    ids: FxHashMap<Key, usize>,
    keys: Vec<Key>,
    /// In the order of `Graph::nodes`.
    members: Vec<Member>,
}

impl<'a> Partition<'a> {
    fn new(graph: &'a TemplateGraph) -> Self {
        let mut ids = FxHashMap::default();
        let mut keys = Vec::new();
        let members = graph.graph.nodes().map(|(node, _)| {
            let key = Key::new(node);
            let class = *ids.entry(key).or_insert_with(|| {
                keys.push(key);
                keys.len() - 1
            });
            let e = node.buffs;
            let turns = WASTE_NOT.powi(e.waste_not().into())
                * INNOVATION.powi(e.innovation().into())
                * VENERATION.powi(e.veneration().into());
            Member {
                class,
                turns,
                unreliable_level: node.unreliable_level,
            }
        });
        let members = members.collect();
        Self {
            graph,
            ids,
            keys,
            members,
        }
    }

    /// The moves of each class. A touch that Poor can hit is worth the smaller of its two outcomes,
    /// so the move for Normal alone gives an upper bound. Only Poor leads to the nodes at
    /// `AFTER_POOR`, so their moves are left out. This needs exactly two `UNRELIABLE_LEVELS`. With
    /// more, both outcomes could lead to such nodes.
    fn moves(&self) -> Vec<impl Iterator<Item = Move> + Send> {
        let mut nodes: Vec<_> = self.keys.iter().map(|_| Vec::new()).collect();
        for (node, moves) in self.graph.graph.nodes_as(&self.members) {
            if node.unreliable_level == AFTER_NORMAL {
                nodes[node.class].push((node, moves));
            }
        }
        let changes = &self.graph.changes;
        let moves = nodes.into_iter().map(move |nodes| {
            nodes.into_iter().flat_map(move |(node, moves)| {
                let before = node.turns.powi(-1);
                moves.flat_map(move |outcomes| {
                    let (Outcomes::Single((child, edge)) | Outcomes::Worst([(child, edge), _])) =
                        outcomes;
                    debug_assert_eq!(child.unreliable_level, AFTER_NORMAL);
                    let turns = before * child.turns;
                    edge.changes(changes).iter().map(move |change| Move {
                        child: child.class,
                        term: holdings(change, edge.toward_demand) * turns,
                    })
                })
            })
        });
        moves.collect()
    }
}

/// What `change` adds to the holdings of a state, without the turns.
fn holdings(change: &ResourceChange, gain: u16) -> Holdings {
    let powers = [
        change.cp.into(),
        change.durability.into(),
        gain.into(),
        change.charges.into(),
        change.heart_and_soul.into(),
        change.quick_innovation.into(),
        0,
        0,
        0,
    ];
    Holdings::new(change.reward, powers)
}

/// Prices with a common denominator. `u32` makes formal verification easier, because the product
/// with an `i32` always fits in an `i64`.
#[derive(Clone, Copy)]
struct ClassPrices {
    values: [u32; 9],
    denominator: u32,
}

impl ClassPrices {
    /// Return an error if a number does not fit.
    fn new(values: [i64; 9], denominator: i64) -> Result<Self, Unsolved> {
        let mut prices = Self {
            values: [0; 9],
            denominator: u32::try_from(denominator)?,
        };
        for (price, value) in prices.values.iter_mut().zip(values) {
            *price = u32::try_from(value)?;
        }
        Ok(prices)
    }

    /// The value of `term` times the denominator.
    fn value(&self, term: Holdings) -> Result<i64, Unsolved> {
        let mut value = i64::from(term.coefficient) * i64::from(self.denominator);
        for (power, price) in term.powers.into_iter().zip(self.values) {
            value = add(value, i64::from(power) * i64::from(price))?;
        }
        Ok(value)
    }
}

/// `a + b`, or an error on overflow. With this check, formal verification needs no limit on the
/// length of a walk or on its rewards.
fn add(a: i64, b: i64) -> Result<i64, Unsolved> {
    a.checked_add(b).ok_or(Unsolved)
}

/// `walk * term`, or an error on overflow.
fn join(walk: Holdings, term: Holdings) -> Result<Holdings, Unsolved> {
    walk.checked_mul(term).ok_or(Unsolved)
}

/// A proof that no macro of any length reaches the required progress and max quality with the settings
/// of the graph. Only `BuffClasses` can create it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Excluded(());

/// What prices show about the required progress and max quality of a craft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MaxQualityCheck {
    Excluded(Excluded),
    /// No prices exclude max quality. It can still be out of reach.
    Unknown,
    Interrupted,
}

/// A task of `value` prices the moves of at least this many classes. `value` runs many times, and on a
/// small graph starting threads each time takes longer than the work.
const CLASSES_PER_TASK: usize = 256;

/// The memory budget does not count the classes. `NODE_LIMIT` keeps them small.
pub(super) struct BuffClasses<'a> {
    graph: &'a TemplateGraph,
    moves: Vec<Vec<Move>>,
}

impl<'a> BuffClasses<'a> {
    pub(super) fn new(graph: &'a TemplateGraph) -> Self {
        let partition = Partition::new(graph);
        let keys = &partition.keys;
        let free = |child| Move {
            child,
            term: Holdings::ONE,
        };
        let dominates =
            |a: &Move, b: &Move| keys[a.child].includes(keys[b.child]) && a.term.dominates(b.term);
        // Keep only the moves that no other move dominates.
        let keep = |(class, moves)| {
            let mut kept = Vec::new();
            // The nodes of a class have similar moves in the same order, so continue each search
            // after the move that the previous one found.
            let mut next = 0;
            // `for_each` runs the nested iterators as nested loops. A `for` loop is slower here.
            Iterator::for_each(moves, |m| {
                // Staying in the class or a step that only drops buffs dominates this move.
                if dominates(&free(class), &m) {
                    return;
                }
                let (before, after) = kept.split_at(next);
                let mut candidates = after.iter().zip(next..).chain(before.iter().zip(0..));
                if let Some((_, i)) = candidates.find(|(a, _)| dominates(a, &m)) {
                    next = i + 1;
                } else {
                    kept.retain(|b| !dominates(&m, b));
                    kept.push(m);
                    next = kept.len();
                }
            });
            kept
        };
        let moves = partition.moves().into_par_iter().enumerate();
        let mut moves: Vec<Vec<Move>> = moves.map(keep).collect();
        // Add a free move to each class with fewer active buffs. A move that uses the last turn
        // of a buff is then covered by the same move with a turn left and a free move after it.
        // The free moves can raise the value of a class but not lower it, and they make a class
        // worth at least as much as each weaker one.
        for (moves, key) in moves.iter_mut().zip(keys) {
            let weaker = key.weaker().filter_map(|key| partition.ids.get(&key));
            moves.extend(weaker.map(|&child| free(child)));
        }
        Self { graph, moves }
    }

    /// Look for prices that show that no macro reaches the required progress and max quality.
    ///
    /// This holds for the settings of the graph. `HorizonSettings` can have less CP and durability
    /// than the craft, so longer macros can still reach the reward.
    pub(super) fn prove_max_quality_unreachable(&self, stop: &AtomicFlag) -> MaxQualityCheck {
        // An error means that no prices satisfy the cuts or that a number does not fit. Neither
        // excludes max quality.
        self.search(stop).unwrap_or(MaxQualityCheck::Unknown)
    }

    fn search(&self, stop: &AtomicFlag) -> Result<MaxQualityCheck, Unsolved> {
        let model = &self.graph.model;
        let sim = &model.settings.simulator_settings;
        let (demand, reward) = model.terms.root(sim);
        let mut cuts = Simplex::new();
        // The graph has no moves for repairs, so `value` is an upper bound only if no repair gains
        // anything at the prices.
        for repair in Repair::options(sim).into_iter().flatten() {
            cuts.forbid(DURABILITY.powi(repair.units) / CP.powi(repair.cp))?;
        }
        let start = start(sim) / GAIN.powi(demand);
        // The cuts only propose prices. Only a result of `value` can exclude max quality.
        while !stop.is_set() {
            let Solution {
                level,
                prices,
                denominator,
            } = cuts.solution();
            let common = prices.into_iter().fold(denominator, gcd);
            let prices = ClassPrices::new(prices.map(|x| x / common), denominator / common)?;
            let target = i64::from(reward) * i64::from(prices.denominator);
            // No prices give less than this level.
            if level / common >= target {
                return Ok(MaxQualityCheck::Unknown);
            }
            match self.value(&prices)? {
                Value::Finite(value, walk) => {
                    if add(value, prices.value(start)?)? < target {
                        return Ok(MaxQualityCheck::Excluded(Excluded(())));
                    }
                    cuts.bound(join(start, walk)?)?;
                }
                // No loop may gain more than it costs.
                Value::Unbounded(walks) => {
                    for walk in walks {
                        if stop.is_set() {
                            return Ok(MaxQualityCheck::Interrupted);
                        }
                        // An earlier cut can already rule out this loop, and every cut makes the
                        // later ones slower.
                        if cuts.solution().is_positive(walk) {
                            cuts.forbid(walk)?;
                        }
                    }
                }
            }
        }
        Ok(MaxQualityCheck::Interrupted)
    }

    /// The most that a walk from the first class can gain.
    fn value(&self, prices: &ClassPrices) -> Result<Value, Unsolved> {
        let weights = self
            .moves
            .par_iter()
            .with_min_len(CLASSES_PER_TASK)
            .map(|moves| {
                let weigh = |m: &Move| Ok((m.child, prices.value(m.term)?));
                moves.iter().map(weigh).collect()
            })
            .collect::<Result<Vec<Vec<(usize, i64)>>, Unsolved>>()?;
        let classes = self.moves.len();
        let mut values = vec![0; classes];
        let mut best = vec![None; classes];
        loop {
            let mut changed = false;
            for (class, weights) in weights.iter().enumerate().rev() {
                for (&m, &(child, weight)) in self.moves[class].iter().zip(weights) {
                    let next = add(values[child], weight)?;
                    if next > values[class] {
                        values[class] = next;
                        best[class] = Some(m);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
            let loops = find_loops(&best)?;
            if !loops.is_empty() {
                return Ok(Value::Unbounded(loops));
            }
        }
        let (mut class, mut walk) = (0, Holdings::ONE);
        while let Some(m) = best[class] {
            walk = join(walk, m.term)?;
            class = m.child;
        }
        Ok(Value::Finite(values[0], walk))
    }
}

/// The value of the first class at some prices.
enum Value {
    /// The value times the denominator of the prices, and the monomial of a walk that attains it.
    Finite(i64, Holdings),
    /// The monomials of one or more loops with a positive value.
    Unbounded(Vec<Holdings>),
}

/// The monomial of each loop that the best moves form.
fn find_loops(best: &[Option<Move>]) -> Result<Vec<Holdings>, Unsolved> {
    let mut loops = Vec::new();
    // For each class, the start of the walk that reached it first.
    let mut reached_from = vec![None; best.len()];
    for start in 0..best.len() {
        let mut end = start;
        while reached_from[end].is_none() {
            reached_from[end] = Some(start);
            end = best[end].map_or(end, |m| m.child);
        }
        // An earlier walk has found the loop if it reached this class.
        if reached_from[end] != Some(start) {
            continue;
        }
        let mut walk = Holdings::ONE;
        let mut class = end;
        while let Some(m) = best[class] {
            walk = join(walk, m.term)?;
            class = m.child;
            if class == end {
                loops.push(walk);
                break;
            }
        }
    }
    Ok(loops)
}

/// What a craft holds before its first action.
fn start(sim: &Settings) -> Holdings {
    let state = SimulationState::new(sim);
    let [cp, mut units, 0, heart_and_soul] = budget(state, 1).powers else {
        unreachable!("a state holds no waits");
    };
    if state.effects.trained_perfection_available() {
        units += PERFECTION_UNITS;
    }
    CP.powi(cp)
        * DURABILITY.powi(units)
        * HEART_AND_SOUL.powi(heart_and_soul)
        * STEADY_HAND.powi(sim.stellar_steady_hand_charges.into())
        * QUICK_INNOVATION.powi(state.effects.quick_innovation_available().into())
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests;
