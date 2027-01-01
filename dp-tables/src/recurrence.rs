//! Write a max-plus recurrence over a stored graph.
//!
//! In 0/1 knapsack each item can be skipped for free. The number of items left decreases
//! either way, so adding it to the remaining capacity gives a valid fill order.
//!
//! ```
//! use dp_tables::{memory::MemoryBudget, AtomicFlag, Bound, BuildError, Graph, Points, Position, Scratch, from_root, one};
//! # fn main() -> Result<(), BuildError> {
//! let items = [(3, 4), (2, 3), (4, 5)];
//! let stop = AtomicFlag::new();
//! let graph = Graph::explore(0_u16, items.len() + 1, &MemoryBudget::unlimited(), &stop, |i, out| {
//!     if let Some(&item) = items.get(usize::from(i)) {
//!         out.to(i + 1, (0, 0));
//!         out.to(i + 1, item);
//!     }
//! })?;
//! let value = from_root(&graph)
//!     .budget(5)
//!     .fill_order(|i, room| room + (3 - i))
//!     .max_plus(|moves, room, value| {
//!         one() + moves.best(|a| a.gain * value(a.to, room - a.edge.0))
//!     })?;
//! let layout = value.layout(&Scratch { bytes: 1 << 20, stop: &stop })?;
//! let table = layout.earns(Points, |&(_, value)| value)?.reserve()?.fill(&stop)?;
//! let start = Position { node: 0, budget: 5, demand: 0 };
//! assert_eq!(table.bound(start), Bound::AtMost(7));
//! # Ok(())
//! # }
//! ```
//!
//! `+` chooses the better alternative. `*` adds the reward of a move to the value of its
//! continuation. [one] allows stopping with no further reward. With a demand, add [one_if]
//! to the continuation to say when the walk can end on that move.
//!
//! Every outcome has exactly one reward. A weighted term cannot take a second weight.
//!
//! ```compile_fail
//! use dp_tables::recurrence::{Continuation, Reward};
//! fn nested(a: Reward, b: Reward, rest: Continuation<()>) {
//!     let _ = a * (b * rest);
//! }
//! ```
use crate::{
    BuildError, Complete, Cost, Cover, End, Graph, Node, Refusal, Scope, Scratch, Shape, Time,
    graph::{EdgeId, NodeId, Outcomes, Parts, split_at_ends},
    memory::{Buffer, OutOfMemory},
    stages::Schedule,
};
use rayon::{iter::repeat_n, prelude::*};
use std::{
    hash::Hash,
    marker::PhantomData,
    mem,
    ops::{Add, BitAnd, Mul, Sub},
    sync::Arc,
};

/// Build a recurrence for every node and budget up to the limit.
pub fn all<N: Node, E>(graph: &Graph<N, E>) -> Domain<'_, N, E> {
    Domain {
        graph,
        scope: Scope::Everything,
    }
}

/// Build a recurrence for the positions reachable from the root.
pub fn from_root<N: Node, E>(graph: &Graph<N, E>) -> Domain<'_, N, E> {
    Domain {
        graph,
        scope: Scope::FromRoot,
    }
}

/// A graph and the set of positions the caller needs.
pub struct Domain<'g, N, E> {
    graph: &'g Graph<N, E>,
    scope: fn(u16) -> Scope,
}

impl<'g, N: Node, E> Domain<'g, N, E> {
    /// Fill in increasing budget order unless the caller specifies another order.
    pub fn budget(self, limit: u16) -> Budgeted<'g, N, E, impl Fn(&N) -> u16> {
        Budgeted {
            graph: self.graph,
            scope: (self.scope)(limit),
            order: Time::budget(),
            demand: (),
        }
    }
}

/// A graph with a budget, a fill order and an optional demand.
pub struct Budgeted<'g, N, E, K, D = ()> {
    graph: &'g Graph<N, E>,
    scope: Scope,
    order: Time<K>,
    demand: D,
}

/// Symbolic remaining budget in a fill order. Its coefficient is always one.
pub struct OrderBudget(());
/// A fill layer, expressed as the remaining budget plus a node's offset.
pub struct Layer(u16);

impl Add<u16> for OrderBudget {
    type Output = Layer;

    fn add(self, offset: u16) -> Layer {
        Layer(offset)
    }
}

impl<'g, N: Node, E, K> Budgeted<'g, N, E, K> {
    /// Return the remaining budget plus a node offset. Every outcome must lead to a
    /// strictly earlier layer, including after a refund. Exact spending requires zero offsets.
    pub fn fill_order(
        self,
        layer: impl Fn(N, OrderBudget) -> Layer,
    ) -> Budgeted<'g, N, E, impl Fn(&N) -> u16> {
        let order = Time::budget_plus(move |node: &N| layer(*node, OrderBudget(())).0);
        Budgeted {
            graph: self.graph,
            scope: self.scope,
            order,
            demand: (),
        }
    }

    /// Set the demand in the units used by the rule. Choose the table units later.
    pub fn demand(self, amount: impl Into<i32>) -> Budgeted<'g, N, E, K, i32> {
        Budgeted {
            graph: self.graph,
            scope: self.scope,
            order: self.order,
            demand: amount.into(),
        }
    }
}

/// Symbolic budget at the start of a move.
#[derive(Clone, Copy)]
pub struct Budget(i32);

impl Budget {
    /// A minimum balance before the move, even if the move refunds some of it.
    #[must_use]
    pub fn require(self, amount: i32) -> Self {
        Self(self.0.max(amount))
    }
}

/// Symbolic budget after a spend.
#[derive(Clone, Copy)]
pub struct Remaining(Cost);

impl<T: Into<i32>> Sub<T> for Budget {
    type Output = Remaining;

    fn sub(self, amount: T) -> Remaining {
        Remaining(Cost::new(amount.into()).needs(self.0))
    }
}

/// A test for exact spending. Combine with a demand test using `&`.
pub struct EmptyBudget(i32);

impl Remaining {
    pub fn is_zero(self) -> EmptyBudget {
        EmptyBudget(self.0.spends)
    }
}

/// Demand after the recorded contribution to it.
#[derive(Clone, Copy)]
pub struct Demand(i32);

impl Demand {
    #[must_use]
    pub fn saturating_sub(self, covered: impl Into<i32>) -> Self {
        Self(self.0.saturating_add(covered.into().max(0)))
    }

    pub fn is_zero(self) -> Finish<false> {
        Finish {
            covered: self.0,
            spent: 0,
            allowed: true,
        }
    }
}

/// A condition for finishing immediately after an outcome.
pub struct Finish<const EXACT: bool> {
    covered: i32,
    spent: i32,
    allowed: bool,
}

impl BitAnd<Finish<false>> for EmptyBudget {
    type Output = Finish<true>;

    fn bitand(self, condition: Finish<false>) -> Self::Output {
        Finish {
            spent: self.0,
            covered: condition.covered,
            allowed: condition.allowed,
        }
    }
}

impl<const EXACT: bool> BitAnd<bool> for Finish<EXACT> {
    type Output = Self;

    fn bitand(self, allowed: bool) -> Self {
        Self {
            allowed: self.allowed && allowed,
            ..self
        }
    }
}

impl From<EmptyBudget> for Finish<true> {
    fn from(empty: EmptyBudget) -> Self {
        empty & Demand(0).is_zero()
    }
}

impl From<bool> for Finish<false> {
    fn from(allowed: bool) -> Self {
        Demand(0).is_zero() & allowed
    }
}

/// A zero additional score when the condition holds.
pub struct Stop<const EXACT: bool>(Finish<EXACT>);

/// End on this outcome when the remaining demand and any exact spending test are satisfied.
/// With no demand, use `one_if(left.is_zero())` or a fixed condition such as `one_if(a.to == goal)`.
pub fn one_if<const EXACT: bool>(finish: impl Into<Finish<EXACT>>) -> Stop<EXACT> {
    Stop(finish.into())
}

/// A zero additional score at every position.
pub struct One(());

/// Allow stopping before taking another move, including at the root.
pub fn one() -> One {
    One(())
}

/// How a rule can stop, including at nodes with no moves.
pub trait Completion {
    const MODE: Complete;
}

impl Completion for One {
    const MODE: Complete = Complete::Whenever;
}

impl<const EXACT: bool> Completion for Stop<EXACT> {
    const MODE: Complete = if EXACT {
        Complete::Exactly
    } else {
        Complete::WithLeftovers
    };
}

/// A reference to a later decision in the walk.
pub struct Continuation<N, F = ()> {
    child: N,
    cost: Cost,
    covered: i32,
    finish: F,
}

fn next<N>(child: N, left: Remaining, need: Demand) -> Continuation<N> {
    Continuation {
        child,
        cost: left.0,
        covered: need.0,
        finish: (),
    }
}

impl<N, const EXACT: bool> Add<Stop<EXACT>> for Continuation<N> {
    type Output = Continuation<N, Stop<EXACT>>;

    fn add(self, stop: Stop<EXACT>) -> Self::Output {
        Continuation {
            child: self.child,
            cost: self.cost,
            covered: self.covered,
            finish: stop,
        }
    }
}

/// The reward of the current outcome. Its value is supplied when scoring the table.
pub struct Reward(EdgeId);

/// One weighted continuation. There is no multiplication by a second reward.
pub struct Term<N, F> {
    edge: EdgeId,
    child: N,
    cost: Cost,
    cover: Cover,
    valid: bool,
    finish: PhantomData<F>,
}

impl<N> Mul<Continuation<N>> for Reward {
    type Output = Term<N, ()>;

    fn mul(self, next: Continuation<N>) -> Self::Output {
        Term {
            edge: self.0,
            child: next.child,
            cost: next.cost,
            cover: Cover::new(next.covered, End::Allowed),
            valid: true,
            finish: PhantomData,
        }
    }
}

impl<N, const EXACT: bool> Mul<Continuation<N, Stop<EXACT>>> for Reward {
    type Output = Term<N, Stop<EXACT>>;

    fn mul(self, next: Continuation<N, Stop<EXACT>>) -> Self::Output {
        let Stop(test) = next.finish;
        let mut cost = next.cost;
        if EXACT && !test.allowed {
            // Another move must spend at least one unit.
            cost = cost.needs(cost.spends.saturating_add(1));
        }
        let end = if test.allowed {
            End::Allowed
        } else {
            End::Forbidden
        };
        Term {
            edge: self.0,
            child: next.child,
            cost,
            cover: Cover::new(next.covered, end),
            valid: test.covered == next.covered && (!EXACT || test.spent == cost.spends),
            finish: PhantomData,
        }
    }
}

/// One outcome of a move in the supplied graph.
pub struct Transition<'a, N, E> {
    pub to: N,
    pub edge: &'a E,
    pub gain: Reward,
}

type Records = Buffer<(Cost, Cover)>;

/// The moves available at one node.
pub struct Alternatives<'a, N, E> {
    graph: &'a Graph<N, E>,
    moves: &'a [Outcomes<(NodeId, EdgeId)>],
    /// The records of the outcomes of `moves`.
    records: &'a mut [(Cost, Cover)],
}

/// All alternatives in a row. The graph keeps the grouping of paired outcomes.
pub struct Best<'a, F> {
    row: PhantomData<(&'a (), F)>,
    valid: bool,
}

impl<'a> Add<Best<'a, ()>> for One {
    type Output = Best<'a, Self>;

    fn add(self, best: Best<'a, ()>) -> Self::Output {
        Best {
            row: PhantomData,
            valid: best.valid,
        }
    }
}

impl<'a, N: Node, E> Alternatives<'a, N, E> {
    /// Maximize over moves, taking the worse result of a paired move.
    /// The closure describes each outcome exactly once in graph order.
    pub fn best<F>(self, mut value: impl FnMut(Transition<'_, N, E>) -> Term<N, F>) -> Best<'a, F> {
        let mut valid = true;
        let outcomes = self.moves.iter().flat_map(Outcomes::as_slice);
        for (&(NodeId(to), edge), record) in outcomes.zip(self.records) {
            let to = self.graph.parts.nodes[to as usize];
            let transition = Transition {
                to,
                edge: self.graph.edge(edge),
                gain: Reward(edge),
            };
            let term = value(transition);
            valid &= term.valid && term.child == to && term.edge == edge;
            *record = (term.cost, term.cover);
        }
        Best {
            row: PhantomData,
            valid,
        }
    }
}

/// A recorded rule. Budget ranges and move costs are shared by every demand resolution.
pub struct Recurrence<N, E> {
    schedule: Schedule<N, E>,
    demand: i32,
    limits: Arc<Records>,
}

impl<N: Node, E: Send + Sync, K: Fn(&N) -> u16, D> Budgeted<'_, N, E, K, D> {
    fn record<F: Completion>(
        self,
        demand: i32,
        rule: impl Fn(Alternatives<'_, N, E>) -> Best<'_, F> + Sync,
    ) -> Result<Recurrence<N, E>, BuildError> {
        let graph = self.graph;
        let Parts { edges, moves, .. } = &*graph.parts;
        // `Alternatives::best` and the later stages find a record by the number of its edge.
        let outcomes = moves.iter().flatten().flat_map(Outcomes::as_slice);
        let numbers = outcomes.map(|&(_, EdgeId(edge))| edge as usize);
        debug_assert!(numbers.eq(0..edges.len()), "the edges are in another order");
        let mut records: Records = graph.parts.memory.buffer(edges.len())?;
        // Every edge gets its own record below.
        let unset = (Cost::new(0), Cover::new(0, End::Forbidden));
        records.par_extend(repeat_n(unset, edges.len()));
        let ends = moves.groups().map(|nodes| moves.edges_before(nodes.end));
        let groups: Vec<_> = (moves.groups())
            .zip(split_at_ends(&mut records, ends))
            .collect();
        let invalid = groups.into_par_iter().find_map_first(|(nodes, mut rest)| {
            nodes.into_iter().find(|&node| {
                let moves = moves.of(NodeId(node as u32));
                let count = moves.iter().map(|outcomes| outcomes.as_slice().len()).sum();
                let (records, after) = mem::take(&mut rest).split_at_mut(count);
                rest = after;
                let alternatives = Alternatives {
                    graph,
                    moves,
                    records,
                };
                !rule(alternatives).valid
            })
        });
        if let Some(node) = invalid {
            return Err(Refusal::InvalidRule { node }.into());
        }
        let schedule = graph.schedule(self.scope, F::MODE, self.order, |EdgeId(i)| {
            records[i as usize].0
        })?;
        Ok(Recurrence {
            schedule,
            demand,
            limits: Arc::new(records),
        })
    }
}

impl<N: Node, E: Send + Sync, K: Fn(&N) -> u16> Budgeted<'_, N, E, K, i32> {
    /// Record the rule once per node, in parallel. The last argument constructs a continuation.
    pub fn max_plus<const EXACT: bool>(
        self,
        rule: impl Fn(
            Alternatives<'_, N, E>,
            Budget,
            Demand,
            fn(N, Remaining, Demand) -> Continuation<N>,
        ) -> Best<'_, Stop<EXACT>>
        + Sync,
    ) -> Result<Recurrence<N, E>, BuildError> {
        let demand = self.demand;
        self.record(demand, |moves| rule(moves, Budget(0), Demand(0), next))
    }
}

impl<N: Node, E: Send + Sync, K: Fn(&N) -> u16> Budgeted<'_, N, E, K> {
    /// Record a rule without a demand. Use `one() + moves.best(...)` to allow stopping anywhere.
    pub fn max_plus<F: Completion>(
        self,
        rule: impl Fn(
            Alternatives<'_, N, E>,
            Budget,
            fn(N, Remaining) -> Continuation<N>,
        ) -> Best<'_, F>
        + Sync,
    ) -> Result<Recurrence<N, E>, BuildError> {
        self.record(0, |moves| {
            rule(moves, Budget(0), |n, left| next(n, left, Demand(0)))
        })
    }
}

impl<N: Node, E: Send + Sync> Recurrence<N, E> {
    /// Lever, speed only. With `from_root`, the crate puts nodes that expensive moves read first,
    /// because that makes the buffers smallest. `key` orders the others.
    pub fn node_order<K: Ord + Send>(
        self,
        key: impl Fn(&N) -> K + Sync,
    ) -> Result<Self, OutOfMemory> {
        Ok(Self {
            schedule: self.schedule.node_order(key)?,
            ..self
        })
    }

    /// Lever, speed and memory only. Nodes of a group share a row while the crate computes which demands
    /// each budget needs. A group whose nodes cover different amounts makes the table wider than
    /// necessary. The crate never puts nodes with different shifts in one group.
    pub fn reach_group<G: Copy + Eq + Hash>(
        self,
        group: impl Fn(&N) -> G,
    ) -> Result<Self, OutOfMemory> {
        Ok(Self {
            schedule: self.schedule.reach_group(group)?,
            ..self
        })
    }

    /// Lay out the original demand, ready for repeated scoring.
    pub fn layout(&self, scratch: &Scratch<'_>) -> Result<Shape<N, E>, BuildError> {
        self.layout_at(1, scratch)
    }

    /// Round both the target and each contribution up in units of `step`.
    /// The lookup demand must use the same units.
    pub fn layout_at(&self, step: i32, scratch: &Scratch<'_>) -> Result<Shape<N, E>, BuildError> {
        if step <= 0 {
            return Err(Refusal::TooLarge.into());
        }
        let units = |n: i32| (n.max(0) as u32).div_ceil(step as u32);
        let demand = u16::try_from(units(self.demand)).map_err(|_| Refusal::TooLarge)?;
        let limits = if step == 1 {
            Arc::clone(&self.limits)
        } else {
            let limits = self.limits.iter();
            let limits = limits.map(|&(cost, c)| (cost, Cover::new(units(c.demand) as i32, c.end)));
            Arc::new(self.schedule.memory().collect(limits)?)
        };
        self.schedule.layout(demand, scratch, limits)
    }
}
