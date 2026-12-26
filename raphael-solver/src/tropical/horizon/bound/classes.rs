//! An upper bound on the reward over all lengths, from prices alone.
//!
//! States that differ only in the turns left of Waste Not, Innovation or Veneration form a class.
//! In adversarial mode every touch counts as Normal. States after a Poor touch are then never
//! reached, and states that differ only in whether Poor can hit are in the same class.
//! The monomial of a state counts the resources that it still holds. The term of a move is the
//! monomial after it divided by the monomial before it. A class has the moves of all its states,
//! so every legal macro is a walk through the classes, apart from repairs. Unused resources have
//! nonnegative value, so the value at any prices is an upper bound.
use super::{
    Graph, Limited, PERFECTION_UNITS, budget,
    simplex::{Simplex, Solution, Unsolved},
};
use crate::{
    AtomicFlag,
    tropical::{
        algebra::Monomial,
        graph::{Node, NodeId},
        repair::Repair,
    },
};
use raphael_sim::*;
use rustc_hash::FxHashMap;

/// The coefficient is the reward. The variables are in the order of the constants below.
type Holdings = Monomial<9>;
const CP: Holdings = Holdings::variable(0);
const DURABILITY: Holdings = Holdings::variable(1);
/// Columns of the grid covered beyond the demand.
const GAIN: Holdings = Holdings::variable(2);
const STEADY_HAND: Holdings = Holdings::variable(3);
const HEART: Holdings = Holdings::variable(4);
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
    fn new(node: Node) -> Self {
        let mut e = node.effects;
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

struct Partition<'a> {
    g: &'a Graph,
    ids: FxHashMap<Key, usize>,
    keys: Vec<Key>,
    /// The class of each node, and its turns.
    nodes: Vec<(usize, Holdings)>,
}

impl<'a> Partition<'a> {
    fn new(g: &'a Graph) -> Self {
        let mut ids = FxHashMap::default();
        let mut keys = Vec::new();
        let nodes = g
            .nodes
            .by_id()
            .iter()
            .map(|&node| {
                let key = Key::new(node);
                let class = *ids.entry(key).or_insert_with(|| {
                    keys.push(key);
                    keys.len() - 1
                });
                let e = node.effects;
                let turns = WASTE_NOT.powi(e.waste_not().into())
                    * INNOVATION.powi(e.innovation().into())
                    * VENERATION.powi(e.veneration().into());
                (class, turns)
            })
            .collect();
        Self {
            g,
            ids,
            keys,
            nodes,
        }
    }

    /// The moves of all nodes, each with its class.
    ///
    /// A touch that Poor can hit is worth the smaller of its two outcomes. The move for Normal alone
    /// therefore gives an upper bound. Only Poor leads to the nodes with `after_poor`, so their
    /// moves are left out.
    fn moves(&self) -> impl Iterator<Item = (usize, Move)> {
        let g = self.g;
        let rows = self.nodes.iter().zip(&g.edges).zip(&g.tick);
        let rows = rows
            .zip(g.nodes.by_id())
            .filter(|(_, node)| !node.after_poor);
        rows.flat_map(move |(((&(class, before), row), &tick), _)| {
            let before = before.powi(-1);
            let to = move |NodeId(id): NodeId, term: Holdings| {
                let (child, after) = self.nodes[id];
                let term = term * before * after;
                (class, Move { child, term })
            };
            let normal = row.either.iter().map(|[normal, _]| normal);
            let moves = row.single.iter().chain(normal).map(move |e| {
                let uses = |limited| i32::from(e.limited == Some(limited));
                let powers = [
                    -e.cp,
                    -e.dur,
                    e.gain as i32,
                    -uses(Limited::SteadyHand),
                    -uses(Limited::HeartAndSoul),
                    -uses(Limited::QuickInnovation),
                    0,
                    0,
                    0,
                ];
                to(e.child, Holdings::new(e.reward, powers))
            });
            std::iter::once(to(tick, Holdings::ONE)).chain(moves)
        })
    }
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

/// A proof that no macro of any length reaches the progress and the quality cap with the settings
/// of the graph. Only `Classes` can create it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tropical::horizon) struct Excluded(());

/// What prices show about the progress and the quality cap of a craft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CapCheck {
    Excluded(Excluded),
    /// No prices exclude the cap. It can still be out of reach.
    Unknown,
    Interrupted,
}

pub(super) struct Classes<'a> {
    g: &'a Graph,
    moves: Vec<Vec<Move>>,
}

impl<'a> Classes<'a> {
    pub(super) fn new(g: &'a Graph) -> Self {
        let partition = Partition::new(g);
        let keys = &partition.keys;
        let free = |child| Move {
            child,
            term: Holdings::ONE,
        };
        let covers =
            |a: &Move, b: &Move| keys[a.child].includes(keys[b.child]) && a.term.covers(b.term);
        // Keep only the moves that no other move covers.
        let mut moves: Vec<Vec<Move>> = vec![Vec::new(); keys.len()];
        // The nodes of a class have similar moves in the same order, so continue each search after
        // the move that the previous one found.
        let mut next = vec![0; keys.len()];
        for (class, m) in partition.moves() {
            // Staying in the class or a step that only drops buffs covers this move.
            if covers(&free(class), &m) {
                continue;
            }
            let kept = &mut moves[class];
            let (before, after) = kept.split_at(next[class]);
            let mut candidates = after
                .iter()
                .zip(next[class]..)
                .chain(before.iter().zip(0..));
            if let Some((_, i)) = candidates.find(|(a, _)| covers(a, &m)) {
                next[class] = i + 1;
            } else {
                kept.retain(|b| !covers(&m, b));
                kept.push(m);
                next[class] = kept.len();
            }
        }
        // Add a free move to each class with fewer active buffs. A move that uses the last turn
        // of a buff is then covered by the same move with a turn left and a free move after it.
        // The free moves can raise the value of a class but not lower it, and they make a class
        // worth at least as much as each weaker one.
        for (moves, key) in moves.iter_mut().zip(keys) {
            let weaker = key.weaker().filter_map(|key| partition.ids.get(&key));
            moves.extend(weaker.map(|&child| free(child)));
        }
        Self { g, moves }
    }

    /// Look for prices that show that no macro reaches the progress and the quality cap.
    ///
    /// This holds for the settings of the graph. `HorizonSettings` can have less CP and durability
    /// than the craft, so longer macros can still reach the reward.
    pub(super) fn check_cap(&self, stop: &AtomicFlag) -> CapCheck {
        // An error means that no prices satisfy the cuts or that a number does not fit. Neither
        // excludes the cap.
        self.search(stop).unwrap_or(CapCheck::Unknown)
    }

    fn search(&self, stop: &AtomicFlag) -> Result<CapCheck, Unsolved> {
        let nodes = &self.g.nodes;
        let sim = &nodes.settings.simulator_settings;
        let (demand, reward) = nodes
            .relaxation
            .project(sim.max_progress.into(), sim.max_quality.into());
        let mut cuts = Simplex::new();
        // The graph has no moves for repairs, so `value` is an upper bound only if no repair gains
        // anything at the prices.
        for repair in Repair::options(sim).into_iter().flatten() {
            cuts.forbid(DURABILITY.powi(repair.units) / CP.powi(repair.cp))?;
        }
        let start = start(sim) / GAIN.powi(demand);
        // The cuts only propose prices. Only a result of `value` can exclude the cap.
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
                return Ok(CapCheck::Unknown);
            }
            match self.value(&prices)? {
                Value::Finite(value, walk) => {
                    if add(value, prices.value(start)?)? < target {
                        return Ok(CapCheck::Excluded(Excluded(())));
                    }
                    cuts.bound(join(start, walk)?)?;
                }
                // No loop may gain more than it costs.
                Value::Unbounded(walk) => cuts.forbid(walk)?,
            }
        }
        Ok(CapCheck::Interrupted)
    }

    /// The most that a walk from the first class can gain.
    fn value(&self, prices: &ClassPrices) -> Result<Value, Unsolved> {
        let weights = self
            .moves
            .iter()
            .map(|moves| {
                let weigh = |m: &Move| Ok((m.child, prices.value(m.term)?));
                moves.iter().map(weigh).collect()
            })
            .collect::<Result<Vec<Vec<(usize, i64)>>, Unsolved>>()?;
        let classes = self.moves.len();
        let mut values = vec![0; classes];
        let mut best = vec![None; classes];
        loop {
            let mut changed = None;
            for (class, weights) in weights.iter().enumerate().rev() {
                for (&m, &(child, weight)) in self.moves[class].iter().zip(weights) {
                    let next = add(values[child], weight)?;
                    if next > values[class] {
                        values[class] = next;
                        best[class] = Some(m);
                        changed = Some(class);
                    }
                }
            }
            let Some(class) = changed else { break };
            if let Some(walk) = find_loop(&best, class)? {
                return Ok(Value::Unbounded(walk));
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
    /// The monomial of a loop with a positive value.
    Unbounded(Holdings),
}

/// Follow the best moves from `class` until a class repeats. Return `None` if they end first.
fn find_loop(best: &[Option<Move>], mut class: usize) -> Result<Option<Holdings>, Unsolved> {
    let mut seen = vec![false; best.len()];
    while !std::mem::replace(&mut seen[class], true) {
        let Some(m) = best[class] else {
            return Ok(None);
        };
        class = m.child;
    }
    let first = class;
    let mut walk = Holdings::ONE;
    loop {
        let Some(m) = best[class] else {
            return Ok(None);
        };
        walk = join(walk, m.term)?;
        class = m.child;
        if class == first {
            return Ok(Some(walk));
        }
    }
}

/// What a craft holds before its first action.
fn start(sim: &Settings) -> Holdings {
    let state = SimulationState::new(sim);
    let [cp, mut units, _, heart, _] = budget(state, 1).powers;
    if state.effects.trained_perfection_available() {
        units += PERFECTION_UNITS;
    }
    CP.powi(cp)
        * DURABILITY.powi(units)
        * HEART.powi(heart)
        * STEADY_HAND.powi(sim.stellar_steady_hand_charges.into())
        * QUICK_INNOVATION.powi(state.effects.quick_innovation_available().into())
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests;
