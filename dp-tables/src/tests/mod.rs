mod brute_force;
mod costed;
mod recurrence;

use crate::{
    AtomicFlag, Bound, Bounds, BuildError, Capped, Complete, Cost, Cover, Encoding, End,
    FourPoints, Graph, GraphBuilder, MayHaveWalk, MoveStorage, NoWalk, Node, Outcomes, Plan,
    Points, Position, Refusal, Scope, Scratch, Shape, Table, Time, all,
    buffers::Buffers,
    graph::{EdgeId, NodeId},
    memory::MemoryBudget,
    one,
    stages::{self, read_edges},
    table::FirstWrite,
};
use brute_force::{Edge, Problem, Question};
use costed::Costed;
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::fmt::Debug;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};

const COMPLETES: [Complete; 3] = [
    Complete::WithLeftovers,
    Complete::Exactly,
    Complete::Whenever,
];
const STORAGES: [MoveStorage; 2] = [MoveStorage::Own, MoveStorage::SharedShape];
const BUDGET: u16 = 6;
const TARGET: u16 = 4;

fn scratch(stop: &AtomicFlag) -> Scratch<'_> {
    Scratch {
        bytes: 1 << 20,
        stop,
    }
}

/// Run `f` and check that it panics with a message that contains `message`.
fn assert_panics<T>(message: &str, f: impl FnOnce() -> T) {
    let Err(panic) = catch_unwind(AssertUnwindSafe(f)) else {
        panic!("no panic with {message:?}");
    };
    let text = (panic.downcast_ref::<String>().map(String::as_str))
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("a panic has a message");
    assert!(text.contains(message), "{text}");
}

fn at<N>(node: N, budget: i32, demand: i32) -> Position<N> {
    Position {
        node,
        budget,
        demand,
    }
}

fn as_bound<T>(value: Option<T>) -> Bound<T> {
    value.map_or(Bound::NoWalk, Bound::AtMost)
}

/// An edge that spends 1, covers 1 and can end a walk.
fn step(to: usize, score: i32) -> Edge {
    Edge {
        to,
        spends: 1,
        needs: 1,
        covers: 1,
        ends: true,
        scores: [score; 4],
    }
}

/// Check that `walk` is legal, complete and worth `value`.
fn check_walk(problem: &Problem, walk: &[Edge], from: usize, question: Question, value: i32) {
    let (mut node, mut left, mut missing) = (from, question.budget, question.demand);
    for edge in walk {
        let is_move = problem.0[node].iter().any(|m| m.as_slice().contains(edge));
        assert!(is_move && left >= edge.needs, "{walk:?}");
        node = edge.to;
        left -= edge.spends;
        missing -= edge.covers;
    }
    let earned: i32 = walk.iter().map(|edge| edge.scores[question.score]).sum();
    assert_eq!(earned, value, "{walk:?}");
    let ends = walk.last().is_some_and(|edge| edge.ends) && missing <= 0;
    assert!(match question.complete {
        Complete::WithLeftovers => ends,
        Complete::Exactly => ends && left == 0,
        Complete::Whenever => true,
    });
}

impl<N: Node, E: Send + Sync> Graph<N, E> {
    /// `costs` with the least keys that work, or with `Time::budget` if none do.
    fn costs_by_least(
        &self,
        scope: Scope,
        complete: Complete,
        cost: impl Fn(&N, &E, &N) -> Cost,
    ) -> Result<Costed<N, E>, BuildError> {
        let shifts = least_shifts(self, &read_edges(self, &cost).unwrap());
        let time = Time::budget_plus(|node: &N| {
            let NodeId(id) = self.parts.node_map.id(self.find(node).unwrap());
            (shifts.as_ref()).map_or(0, |shifts| u16::try_from(shifts[id as usize]).unwrap())
        });
        self.costs(scope, complete, time, cost)
    }
}

/// The least keys with which every move leads to an earlier time. Return `None` if a cycle of `k` moves
/// costs less than `k`, because then there are none.
fn least_shifts<N, E>(graph: &Graph<N, E>, costs: &[Cost]) -> Option<Vec<i64>> {
    let mut shifts = vec![0; graph.parts.moves.len()];
    if costs.iter().all(|cost| cost.spends > 0) {
        return Some(shifts);
    }
    // Moves next to each other often lead to the same node. The one that spends the least decides.
    let mut cheapest: Vec<(u32, u32, i32)> = Vec::new();
    for (from, moves) in (0..).zip(graph.parts.moves.iter()) {
        for &(NodeId(to), EdgeId(edge)) in moves.iter().flat_map(Outcomes::as_slice) {
            let spends = costs[edge as usize].spends;
            match cheapest.last_mut() {
                Some((a, b, least)) if (*a, *b) == (from, to) => *least = spends.min(*least),
                _ => cheapest.push((from, to, spends)),
            }
        }
    }
    // Most moves lead to a later node.
    cheapest.reverse();
    let mut most = 0;
    loop {
        // A move that spends more than the largest shift needs no shift.
        let relevant = cheapest.iter().filter(|m| i64::from(m.2) <= most);
        let relevant: Vec<_> = relevant.copied().collect();
        // Without such a cycle, the walk that decides a shift visits no node twice.
        let mut rounds = 0..=shifts.len();
        loop {
            rounds.next()?;
            let mut changed = false;
            for &(from, to, spends) in &relevant {
                let least = 1 - i64::from(spends) + shifts[to as usize];
                let shift = &mut shifts[from as usize];
                if least > *shift {
                    *shift = least;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let next = shifts.iter().copied().max().unwrap_or(0);
        if next == most {
            return Some(shifts);
        }
        most = next;
    }
}

fn is_wrong_order<T>(result: Result<T, BuildError>) -> bool {
    matches!(result, Err(BuildError::Refused(Refusal::WrongOrder { .. })))
}

/// The move spends the whole budget and ends in layer 1, so the fill would find no walk.
#[test]
fn an_exact_budget_refuses_a_key() {
    let last = Edge {
        spends: 1,
        ..step(0, 0)
    };
    let graph = Problem(vec![vec![Outcomes::Single(last)]]).graph();
    let costs = |key: fn(&usize) -> u16| {
        let time = Time::budget_plus(key);
        let scope = Scope::Everything(BUDGET);
        let costed = graph.costs(scope, Complete::Exactly, time, |_, edge, _| edge.cost());
        costed.err()
    };
    assert_eq!(costs(|_| 0), None);
    assert_eq!(costs(|_| 1), Some(Refusal::KeyWithExactBudget.into()));
}

/// The refusal names the first move that does not lead to an earlier time.
#[test]
fn wrong_order_names_the_move() {
    // Node 1 goes back to node 0 without a cost, so node 1 needs the higher key.
    let free = Edge {
        spends: 0,
        needs: 0,
        ..step(0, 0)
    };
    let graph = Problem(vec![
        vec![Outcomes::Single(Edge {
            spends: 2,
            ..step(1, 0)
        })],
        vec![Outcomes::Single(free)],
    ])
    .graph();
    let costs = |key: fn(&usize) -> u16| {
        let time = Time::budget_plus(key);
        let costed = graph.costs(
            Scope::Everything(BUDGET),
            Complete::WithLeftovers,
            time,
            |_, edge, _| edge.cost(),
        );
        costed.err()
    };
    let wrong = |from, to| Some(Refusal::WrongOrder { from, to }.into());
    assert_eq!(costs(|_| 0), wrong(1, 0));
    assert_eq!(costs(|&node| 2 * node as u16), wrong(0, 1));
    assert_eq!(costs(|&node| node as u16), None);
}

/// Every order that works gives the same bounds.
#[test]
fn bounds_do_not_depend_on_the_order() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(23);
    let [mut different, mut compared] = [0; 2];
    for _ in 0..2_000 {
        let problem = Problem::random(&mut rng, -1);
        let graph = problem.graph();
        let costs = read_edges(&graph, |_, edge: &Edge, _| edge.cost()).unwrap();
        let Some(least) = least_shifts(&graph, &costs) else {
            continue;
        };
        // Raise some keys, and then those that are too low for a move.
        let mut other: Vec<_> = least
            .iter()
            .map(|key| key + rng.random_range(0..4))
            .collect();
        while let Some((from, key)) = (graph.parts.moves.iter().enumerate())
            .flat_map(|(from, moves)| {
                moves
                    .iter()
                    .flat_map(Outcomes::as_slice)
                    .map(move |m| (from, m))
            })
            .map(|(from, &(NodeId(to), EdgeId(edge)))| {
                (
                    from,
                    other[to as usize] + 1 - i64::from(costs[edge as usize].spends),
                )
            })
            .find(|&(from, key)| other[from] < key)
        {
            other[from] = key;
        }
        different += usize::from(least != other);
        for scope in [Scope::FromRoot(BUDGET), Scope::Everything(BUDGET)] {
            let tables = [&least, &other].map(|keys| {
                let time = Time::budget_plus(|&node: &usize| {
                    let NodeId(id) = graph.parts.node_map.id(graph.find(&node).unwrap());
                    keys[id as usize] as u16
                });
                let costed = graph.costs(scope, Complete::WithLeftovers, time, |_, edge, _| {
                    edge.cost()
                });
                let shape = costed
                    .unwrap()
                    .covers(TARGET, &scratch(&stop), Edge::cover)
                    .ok()?;
                let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
                Some(plan.reserve().unwrap().fill(&stop).unwrap())
            });
            for (&node, _) in graph.nodes() {
                for budget in 0..=i32::from(BUDGET) {
                    let position = at(node, budget, TARGET.into());
                    let bounds = tables
                        .each_ref()
                        .map(|t| t.as_ref().map(|t| t.bound(position)));
                    // With `Scope::FromRoot`, only the root is in both tables for sure.
                    if node == 0 && budget == i32::from(BUDGET)
                        || matches!(scope, Scope::Everything(_))
                    {
                        assert_eq!(bounds[0], bounds[1], "{position:?} {scope:?} {problem:?}");
                        compared += 1;
                    }
                }
            }
        }
    }
    assert!(
        different > 100 && compared > 10_000,
        "{different} {compared}"
    );
}

#[test]
fn matches_brute_force() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(1);
    let [mut possible, mut impossible, mut not_covered] = [0; 3];
    for _ in 0..1_000 {
        let problem = Problem::random(&mut rng, 1);
        let graph = problem.graph();
        for complete in COMPLETES {
            let question = |budget, demand| Question {
                complete,
                budget,
                demand,
                score: 0,
            };
            let costed = graph
                .costs_by_least(Scope::Everything(BUDGET), complete, |_, edge, _| {
                    edge.cost()
                })
                .unwrap();
            for target in 0..=TARGET {
                let shape = costed.covers(target, &scratch(&stop), Edge::cover);
                let shape = shape.unwrap();
                let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
                let own = plan.reserve().unwrap().fill(&stop).unwrap();
                let shape = shape.move_storage(MoveStorage::SharedShape).unwrap();
                let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
                let mut growing = plan.into_growing().unwrap();
                let target = i32::from(target);
                let mut is_covered = false;
                for budget in 0..=BUDGET {
                    growing.extend_to(budget, &stop).unwrap();
                    let budget = i32::from(budget);
                    is_covered |= own.bound(at(0, budget, target)) != Bound::NoWalk;
                    for &node in &graph.parts.nodes {
                        for demand in 0..=target {
                            let question = question(budget, demand);
                            let value = problem.best(node, question);
                            let context = || format!("{node} {question:?} {problem:?}");
                            let bound = as_bound(value);
                            let position = at(node, budget, demand);
                            assert_eq!(own.bound(position), bound, "{}", context());
                            let shared = growing.table();
                            assert_eq!(shared.bound(position), bound, "{}", context());
                            let place = shape.place(graph.find(&node).unwrap()).unwrap();
                            let number = shared.bound_at(at(place, budget, demand), i32::MIN);
                            assert_eq!(number, value.unwrap_or(i32::MIN));
                            let walk = growing.best_walk(position);
                            assert_eq!(walk.is_ok(), value.is_some());
                            if let (Ok(walk), Some(value)) = (walk, value) {
                                let walk: Vec<_> = walk.edges(&graph).copied().collect();
                                check_walk(&problem, &walk, node, question, value);
                                possible += 1;
                            } else {
                                impossible += 1;
                            }
                        }
                        // The bound of a demand above the one of the root must not be too low.
                        let most = own.bound(at(node, budget, target));
                        for demand in target + 1..=target + 3 {
                            assert_eq!(own.bound(at(node, budget, demand)), most);
                            if let Some(value) = problem.best(node, question(budget, demand)) {
                                assert!(matches!(most, Bound::AtMost(most) if most >= value));
                            }
                        }
                    }
                }
                not_covered += usize::from(!is_covered);
            }
        }
    }
    // The random graphs must not leave out one of the answers.
    println!("{possible} possible, {impossible} impossible, {not_covered} targets not covered");
    assert!(possible > 10_000 && impossible > 10_000 && not_covered > 1_000);
}

/// Moves that cost nothing or give budget back, with both scopes.
#[test]
fn matches_brute_force_with_refunds() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(7);
    let [
        mut refused,
        mut no_walk,
        mut read,
        mut unread,
        mut unknown,
        mut shifted,
    ] = [0; 6];
    for _ in 0..1_000 {
        let problem = Problem::random(&mut rng, -1);
        let graph = problem.graph();
        let is_refused = problem.has_cheap_cycle(0, 1, 0, &mut Vec::new());
        let has_refund = graph.parts.edges.iter().any(|edge| edge.spends <= 0);
        for budget in 0..=3 {
            for (from_root, scope) in [
                (true, Scope::FromRoot(budget)),
                (false, Scope::Everything(budget)),
            ] {
                if has_refund {
                    let exact =
                        graph.costs_by_least(scope, Complete::Exactly, |_, edge, _| edge.cost());
                    let error = Refusal::RefundWithExactBudget.into();
                    assert_eq!(exact.err(), Some(error));
                }
                for complete in [Complete::WithLeftovers, Complete::Whenever] {
                    let costed = graph.costs_by_least(scope, complete, |_, edge, _| edge.cost());
                    if is_refused {
                        assert!(is_wrong_order(costed), "{problem:?}");
                        refused += 1;
                        continue;
                    }
                    let costed = costed.unwrap();
                    let shape = match costed.covers(TARGET, &scratch(&stop), Edge::cover) {
                        Ok(shape) => shape,
                        Err(error) => {
                            assert_eq!(error, BuildError::NoWalk(NoWalk(())));
                            let question = Question {
                                complete,
                                budget: budget.into(),
                                demand: TARGET.into(),
                                score: 0,
                            };
                            assert!(from_root && problem.best(0, question).is_none());
                            no_walk += 1;
                            continue;
                        }
                    };
                    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
                    let table = plan.reserve().unwrap().fill(&stop).unwrap();
                    let mut in_scope = HashSet::new();
                    for &node in &graph.parts.nodes {
                        for (budget, demand) in (0..=i32::from(budget))
                            .flat_map(|budget| (0..=TARGET.into()).map(move |d| (budget, d)))
                        {
                            if !from_root || (node, budget, demand) == (0, budget, TARGET.into()) {
                                problem.read_positions(node, budget, demand, &mut in_scope);
                            }
                        }
                        let place = shape.place(graph.find(&node).unwrap());
                        shifted += usize::from(place.is_some_and(|place| place.layers.shift > 0));
                    }
                    for &node in &graph.parts.nodes {
                        // Refunds can lead to more budget than the root has.
                        for budget in 0..=i32::from(budget) + 5 {
                            for demand in 0..=i32::from(TARGET) {
                                let question = Question {
                                    complete,
                                    budget,
                                    demand,
                                    score: 0,
                                };
                                let value = problem.best(node, question);
                                let bound = table.bound(at(node, budget, demand));
                                let context =
                                    || format!("{node} {question:?} {scope:?} {problem:?}");
                                if in_scope.contains(&(node, budget, demand)) {
                                    assert_eq!(bound, as_bound(value), "{}", context());
                                    read += 1;
                                } else if bound == Bound::Unknown {
                                    unknown += 1;
                                } else {
                                    assert!(bound != Bound::NoWalk || value.is_none());
                                    if let (Bound::AtMost(bound), Some(value)) = (bound, value) {
                                        assert!(bound >= value, "{}", context());
                                    }
                                    unread += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{refused} refused, {no_walk} without a walk, {read} read");
    println!("{unread} not read, {unknown} unknown, {shifted} shifted");
    assert!(
        [refused, no_walk, read, unread, unknown, shifted]
            .iter()
            .all(|&count| count > 1_000)
    );
}

/// A cycle of `k` moves must cost at least `k`.
#[test]
fn cheap_cycle_is_refused() {
    for length in 1..=5 {
        for (total, is_refused) in [(length, false), (length - 1, true)] {
            // One move spends almost everything, and the others spend nothing.
            let moves = (0..length).map(|node| {
                let spends = if node == 0 { total } else { 0 };
                let to = (node + 1) % length;
                vec![Outcomes::Single(Edge {
                    spends,
                    ..step(to as usize, 0)
                })]
            });
            let graph = Problem(moves.collect()).graph();
            for scope in [Scope::FromRoot(9), Scope::Everything(9)] {
                let costed = graph.costs_by_least(scope, Complete::WithLeftovers, |_, edge, _| {
                    Cost::new(edge.spends)
                });
                assert_eq!(is_wrong_order(costed), is_refused, "{length} {scope:?}");
            }
        }
    }
}

/// The bounds of `Reserved::fill` and `Plan::fill_plain` must be equal for every position that a walk
/// in the scope reads. The bounds of the others can depend on demands that the table leaves out, and
/// must be those of `Plan::fill_clipped`.
#[test]
fn fill_matches_plain_fill() {
    /// `in_scope` has the positions that a walk in the scope reads, or `None` if it reads all. Return
    /// the number of positions that the table leaves out, and of the others with a higher bound.
    fn compare<C: Encoding<Score: PartialEq + Debug>>(
        plan: &Plan<usize, C>,
        nodes: &[usize],
        in_scope: Option<&HashSet<(usize, i32, i32)>>,
        is_at_least: impl Fn(C::Score, C::Score) -> bool,
    ) -> [usize; 2] {
        let table = plan.reserve().unwrap().fill(&AtomicFlag::new()).unwrap();
        let [plain, clipped] = [plan.fill_plain(), plan.fill_clipped()];
        let [mut left_out, mut higher] = [0; 2];
        for &node in nodes {
            for budget in -1..=i32::from(BUDGET) + 1 {
                for demand in -1..=plan.most_demand as i32 + 1 {
                    let position = at(node, budget, demand);
                    let [bound, exact] = [table.bound(position), plain.bound(position)];
                    if bound == exact {
                        continue;
                    }
                    let is_read =
                        in_scope.is_none_or(|read| read.contains(&(node, budget, demand)));
                    assert!(!is_read, "{position:?} {bound:?} {exact:?}");
                    if bound == Bound::Unknown {
                        left_out += 1;
                        continue;
                    }
                    assert_eq!(bound, clipped.bound(position), "{position:?}");
                    match (bound, exact) {
                        (Bound::AtMost(_), Bound::NoWalk) => {}
                        (Bound::AtMost(bound), Bound::AtMost(exact)) => {
                            assert!(is_at_least(bound, exact), "{position:?}");
                        }
                        _ => panic!("{position:?} {bound:?} {exact:?}"),
                    }
                    higher += 1;
                }
            }
        }
        [left_out, higher]
    }
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(5);
    let [mut compared, mut left_out, mut higher] = [0; 3];
    for least_cost in [1, -1] {
        for scope in [Scope::Everything(BUDGET), Scope::FromRoot(BUDGET)] {
            for _ in 0..1_000 {
                let problem = Problem::random(&mut rng, least_cost).with_copies(&mut rng);
                if problem.has_cheap_cycle(0, 1, 0, &mut Vec::new()) {
                    continue;
                }
                // Rows with several blocks and a rest.
                let mut wide = Problem(problem.0.clone());
                for outcomes in wide.0.iter_mut().flatten() {
                    *outcomes = outcomes.map(|edge| Edge {
                        covers: 5 * edge.covers,
                        ..edge
                    });
                }
                for (problem, target) in [
                    (&problem, Some(TARGET - 1)),
                    (&wide, Some(5 * TARGET - 1)),
                    (&wide, Some(8 * TARGET)),
                    (&problem, None),
                ] {
                    let graph = problem.graph_of_copies();
                    let mut read = HashSet::new();
                    let in_scope = matches!(scope, Scope::FromRoot(_)).then(|| {
                        let demand = target.unwrap_or(0).into();
                        problem.read_positions(0, BUDGET.into(), demand, &mut read);
                        &read
                    });
                    for complete in COMPLETES {
                        let costed =
                            graph.costs_by_least(scope, complete, |_, edge, _| edge.cost());
                        let costed = match costed {
                            Ok(costed) => costed,
                            Err(error) => {
                                let expected = Refusal::RefundWithExactBudget.into();
                                assert_eq!((least_cost, error), (-1, expected));
                                continue;
                            }
                        };
                        let shape = match target {
                            Some(target) => costed.covers(target, &scratch(&stop), Edge::cover),
                            None => costed.without_demand(&scratch(&stop)),
                        };
                        let Ok(shape) = shape else {
                            assert!(matches!(scope, Scope::FromRoot(_)));
                            assert_eq!(shape.err(), Some(BuildError::NoWalk(NoWalk(()))));
                            continue;
                        };
                        let points = shape.earns(Points, |edge| edge.scores[0]).unwrap();
                        let counts = compare(&points, &graph.parts.nodes, in_scope, |a, b| a >= b);
                        left_out += counts[0];
                        higher += counts[1];
                        let four = shape.earns(FourPoints, |edge| edge.scores).unwrap();
                        compare(&four, &graph.parts.nodes, in_scope, |a, b| {
                            a.iter().zip(b).all(|(&a, b)| a >= b)
                        });
                        compared += 1;
                    }
                }
            }
        }
    }
    println!("{compared} shapes, {left_out} positions left out, {higher} higher bounds");
    assert!(compared > 20_000 && left_out > 1_000 && higher > 1_000);
}

#[test]
fn without_demand_matches_brute_force() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(2);
    for _ in 0..200 {
        let mut problem = Problem::random(&mut rng, 1);
        let graph = problem.graph();
        // A walk can end with every move.
        for outcomes in problem.0.iter_mut().flatten() {
            *outcomes = outcomes.map(|edge| Edge { ends: true, ..edge });
        }
        for complete in COMPLETES {
            let costed = graph.costs_by_least(Scope::Everything(BUDGET), complete, |_, edge, _| {
                edge.cost()
            });
            let shape = costed
                .unwrap()
                .without_demand(&scratch(&AtomicFlag::new()))
                .unwrap();
            let plan = shape.earns(FourPoints, |edge| edge.scores).unwrap();
            let table = plan.reserve().unwrap().fill(&stop).unwrap();
            for &node in &graph.parts.nodes {
                for budget in 0..=i32::from(BUDGET) {
                    let values = [0, 1, 2, 3].map(|score| {
                        let question = Question {
                            complete,
                            budget,
                            demand: 0,
                            score,
                        };
                        problem.best(node, question)
                    });
                    let values = values[0].map(|_| values.map(Option::unwrap));
                    assert_eq!(table.bound(at(node, budget, 0)), as_bound(values));
                }
            }
        }
    }
}

#[test]
fn may_have_walk_matches_brute_force() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(3);
    let [mut no, mut yes, mut refused] = [0; 3];
    // The positions without a walk for which the answer is `Yes`.
    let [mut missed, mut missed_with_demand] = [0; 2];
    for _ in 0..1_000 {
        let problem = Problem::random(&mut rng, -1);
        let graph = problem.graph();
        let simplified = problem.simplified();
        for &from in &graph.parts.nodes {
            let is_refused = problem.has_cheap_cycle(from, 0, 0, &mut Vec::new());
            for budget in 0..=3 {
                for demand in 0..=i32::from(TARGET) {
                    let position = at(from, budget, demand);
                    let read = |_: &_, edge: &Edge, _: &_| (edge.cost(), edge.cover());
                    let answer = graph.may_have_walk(position, &scratch(&stop), read);
                    if is_refused {
                        assert_eq!(answer, Err(Refusal::CheapCycle.into()), "{problem:?}");
                        refused += 1;
                        continue;
                    }
                    let has_walk = |problem: &Problem| {
                        problem.can_cover(from, budget, demand, &mut Vec::new())
                    };
                    let expected = demand == 0 || has_walk(&simplified);
                    let expected_answer = if expected {
                        MayHaveWalk::Yes
                    } else {
                        MayHaveWalk::No(NoWalk(()))
                    };
                    assert_eq!(answer, Ok(expected_answer), "{position:?} {problem:?}");
                    match (expected, has_walk(&problem)) {
                        (false, has_walk) => {
                            assert!(!has_walk, "{position:?} {problem:?}");
                            no += 1;
                        }
                        (true, true) => yes += 1,
                        (true, false) => {
                            missed += 1;
                            missed_with_demand += usize::from(demand > 0);
                        }
                    }
                }
            }
        }
    }
    println!("{no} no, {yes} yes, {refused} refused");
    println!("{missed} yes without a walk, {missed_with_demand} of them with a demand above 0");
    assert!([no, yes, refused].iter().all(|&count| count > 1_000));
}

#[test]
fn a_walk_needs_a_budget_that_fits_in_u16() {
    let stop = AtomicFlag::new();
    let graph = Graph::explore(0, 2, &MemoryBudget::unlimited(), &stop, |node, out| {
        if node == 0 {
            out.to(1, ());
        }
    });
    let graph = graph.unwrap();
    // The move gives back 1, which the largest budget must have room for.
    let answer = |budget| {
        graph.may_have_walk(at(0, budget, 1), &scratch(&stop), |_, (), _| {
            (Cost::new(-1), Cover::new(1, End::Allowed))
        })
    };
    let most = i32::from(u16::MAX) - 1;
    assert_eq!(answer(most), Ok(MayHaveWalk::Yes));
    assert_eq!(answer(most + 1), Err(Refusal::TooLarge.into()));
}

#[test]
fn stand_ins_are_never_too_low() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(4);
    let [mut merged_nodes, mut kept_nodes] = [0; 2];
    // With a move from the stand-in to the root that costs nothing, the stand-in has a larger shift.
    for (least_cost, spends) in [(1, 1), (-1, 1), (-1, 0)] {
        for _ in 0..500 {
            let mut problem = Problem::random(&mut rng, least_cost);
            // The last node has the moves of the root with better scores, and one more move.
            let better = problem.0.len();
            let mut moves: Vec<_> = (problem.0[0].iter())
                .map(|outcomes| {
                    outcomes.map(|edge| Edge {
                        scores: edge.scores.map(|score| score + 1),
                        ..edge
                    })
                })
                .collect();
            moves.push(Outcomes::Single(Edge {
                spends,
                ..step(0, 5)
            }));
            problem.0.push(moves);
            // The cycle through both nodes costs 2.
            problem.0[0].push(Outcomes::Single(Edge {
                spends: 2 - spends,
                needs: 2 - spends,
                ..step(better, 0)
            }));
            problem.0[better].push(Outcomes::Single(step(better, 0)));
            if problem.has_cheap_cycle(0, 1, 0, &mut Vec::new()) {
                continue;
            }
            let graph = problem.graph();
            for complete in COMPLETES {
                if least_cost < 1 && complete == Complete::Exactly {
                    continue;
                }
                let costed =
                    graph.costs_by_least(Scope::Everything(BUDGET), complete, |_, edge, _| {
                        edge.cost()
                    });
                let shape = costed.unwrap().covers(2, &scratch(&stop), Edge::cover);
                let shape = shape.unwrap();
                let merged = shape
                    .stand_in(|&node| if node == 0 { better } else { node })
                    .unwrap();
                let [row, better_row] =
                    [0, better].map(|node| merged.place(graph.find(&node).unwrap()).unwrap().index);
                assert_eq!(row == better_row, spends == 1);
                merged_nodes += usize::from(row == better_row);
                kept_nodes += usize::from(row != better_row);
                let plan = merged.earns(Points, |edge| edge.scores[0]).unwrap();
                let table = plan.reserve().unwrap().fill(&stop).unwrap();
                let plain = plan.fill_plain();
                for &node in &graph.parts.nodes {
                    for budget in 0..=i32::from(BUDGET) {
                        for demand in 0..=2 {
                            let question = Question {
                                complete,
                                budget,
                                demand,
                                score: 0,
                            };
                            let bound = table.bound(at(node, budget, demand));
                            assert_eq!(bound, plain.bound(at(node, budget, demand)));
                            if let Some(value) = problem.best(node, question) {
                                assert!(
                                    matches!(bound, Bound::AtMost(bound) if bound >= value),
                                    "{node} {question:?} {bound:?} {value} {problem:?}"
                                );
                            }
                            if node == 0 && row == better_row {
                                assert_eq!(bound, table.bound(at(better, budget, demand)));
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{merged_nodes} merged, {kept_nodes} kept");
    assert!(merged_nodes > 500 && kept_nodes > 200);
}

/// After a refund, a node can have more budget than its stand-in ever has. The nodes after the stand-in
/// then need more budget too.
#[test]
fn stand_in_keeps_the_budget_of_a_refund() {
    let stop = AtomicFlag::new();
    let to = |to, spends| {
        Outcomes::Single(Edge {
            spends,
            needs: spends.max(0),
            ..step(to, 1)
        })
    };
    // Node 1 is the stand-in of node 0, and its move to node 2 is cheaper. Node 3 gives 2 back.
    let problem = Problem(vec![
        vec![to(1, 1), to(2, 2), to(3, 4)],
        vec![to(1, 1), to(2, 1), to(3, 4)],
        vec![to(2, 1)],
        vec![to(0, -2)],
    ]);
    let graph = problem.graph();
    let costed = graph.costs_by_least(
        Scope::Everything(BUDGET),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed.unwrap().covers(TARGET, &scratch(&stop), Edge::cover);
    let shape = shape.unwrap().stand_in(|&node| node.max(1)).unwrap();
    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
    let table = fill(&plan);
    let last = |node| {
        let place = shape.place(graph.find(&node).unwrap()).unwrap();
        place.layers.last - place.layers.shift
    };
    assert_eq!(
        [0, 1, 2, 3].map(last),
        [BUDGET + 2, BUDGET + 1, BUDGET + 1, BUDGET]
    );
    for (node, last) in [0, 1, 2, 3].map(|node| (node, last(node))) {
        for budget in 0..=i32::from(last) {
            for demand in 0..=i32::from(TARGET) {
                let question = Question {
                    complete: Complete::WithLeftovers,
                    budget,
                    demand,
                    score: 0,
                };
                let bound = table.bound(at(node, budget, demand));
                match problem.best(node, question) {
                    Some(value) => assert!(matches!(bound, Bound::AtMost(b) if b >= value)),
                    None => assert_ne!(bound, Bound::Unknown),
                }
            }
        }
    }
}

#[test]
fn stand_in_from_root_panics() {
    let graph = Problem(vec![vec![Outcomes::Single(step(0, 0))]]).graph();
    let costed = graph.costs_by_least(Scope::FromRoot(3), Complete::WithLeftovers, |_, edge, _| {
        edge.cost()
    });
    let shape = costed
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    assert_panics("a stand-in needs a recurrence over `all` nodes", || {
        shape.stand_in(|&node| node).unwrap()
    });
}

#[test]
fn keys_with_equal_hashes_get_different_classes() {
    #[derive(PartialEq, Eq)]
    struct Key(u32);
    impl std::hash::Hash for Key {
        fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
    }
    let memory = MemoryBudget::unlimited();
    let split = |keys: &[u32], is_alone: fn(usize) -> bool| {
        let key = |node| std::iter::once(Key(keys[node]));
        let classes = stages::split(&memory, keys.len(), is_alone, key).unwrap();
        (classes.of_nodes.to_vec(), classes.firsts.to_vec())
    };
    let keys = [3, 1, 3, 2, 1, 2, 3, 3];
    assert_eq!(
        split(&keys, |_| false),
        (vec![0, 1, 0, 2, 1, 2, 0, 0], vec![0, 1, 3])
    );
    assert_eq!(
        split(&keys, |node| node == 2),
        (vec![0, 1, 2, 3, 1, 3, 0, 0], vec![0, 1, 2, 3])
    );
    // A hash map has room for exactly 7 entries.
    let keys = [0, 1, 2, 3, 4, 5, 6];
    assert_eq!(split(&keys, |_| false), (keys.to_vec(), (0..7).collect()));
}

/// Nodes 1 and 2 are equal, so the two moves of the root become one.
#[test]
fn merge_equal_joins_equal_moves_of_a_node() {
    let (memory, stop) = (MemoryBudget::unlimited(), AtomicFlag::new());
    let graph = Graph::explore(0_u32, 10, &memory, &stop, |node, out| match node {
        0 => {
            out.to(1, 'a');
            out.to(2, 'a');
            out.to(2, 'b');
            out.worst_of([(2, 'a'), (3, 'c')]);
        }
        1 | 2 => out.to(3, 'd'),
        _ => {}
    });
    let merged = graph.unwrap().merge_equal().unwrap();
    let moves = |(&node, moves): (&u32, _)| (node, Iterator::collect::<Vec<_>>(moves));
    let single = Outcomes::Single;
    let root = vec![
        single((&1, &'a')),
        single((&1, &'b')),
        Outcomes::Worst([(&1, &'a'), (&3, &'c')]),
    ];
    let expected = vec![(0, root), (1, vec![single((&3, &'d'))]), (3, vec![])];
    assert_eq!(merged.nodes().map(moves).collect::<Vec<_>>(), expected);
}

#[test]
fn merge_equal_changes_no_value() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(8);
    let [mut with_half_the_nodes, mut compared] = [0; 2];
    for least_cost in [1, -1] {
        for scope in [Scope::Everything(BUDGET), Scope::FromRoot(BUDGET)] {
            for _ in 0..500 {
                let problem = Problem::random(&mut rng, least_cost).with_copies(&mut rng);
                let graph = problem.graph_of_copies();
                let merged = graph.merge_equal().unwrap();
                with_half_the_nodes += usize::from(2 * merged.node_count() <= graph.node_count());
                for complete in COMPLETES {
                    let [table, merged_table] = [&graph, &merged].map(|graph| {
                        let costed =
                            graph.costs_by_least(scope, complete, |_, edge, _| edge.cost())?;
                        let shape = costed.covers(2 * TARGET, &scratch(&stop), Edge::cover)?;
                        let plan = shape.earns(Points, |edge| edge.scores[0])?;
                        Ok::<_, BuildError>(plan.reserve()?.fill(&stop).unwrap())
                    });
                    let (table, merged_table) = match (table, merged_table) {
                        (Ok(table), Ok(merged_table)) => (table, merged_table),
                        // The places of the nodes differ in the two graphs.
                        (
                            Err(BuildError::Refused(Refusal::WrongOrder { .. })),
                            Err(BuildError::Refused(Refusal::WrongOrder { .. })),
                        ) => continue,
                        (table, merged_table) => {
                            assert_eq!(table.err(), merged_table.err(), "{problem:?}");
                            continue;
                        }
                    };
                    for &node in &graph.parts.nodes {
                        for budget in -1..=i32::from(BUDGET) {
                            for demand in 0..=i32::from(2 * TARGET) {
                                let position = at(node, budget, demand);
                                // With `Scope::FromRoot`, only the root is in both tables for sure.
                                let is_root = position == at(0, BUDGET.into(), (2 * TARGET).into());
                                if is_root || matches!(scope, Scope::Everything(_)) {
                                    let bounds = [&table, &merged_table].map(|t| t.bound(position));
                                    assert_eq!(bounds[0], bounds[1], "{position:?} {problem:?}");
                                    compared += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{with_half_the_nodes} graphs with half the nodes, {compared} bounds");
    assert!(with_half_the_nodes > 500 && compared > 10_000);
}

/// Every shape of some random graphs, with both scopes, with and without refunds. In every other
/// shape of all nodes, each node shares a row with its copy.
fn for_random_shapes(
    seed: u64,
    count: usize,
    mut f: impl FnMut(&Graph<usize, Edge>, Shape<usize, Edge>),
) {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(seed);
    let mut share = false;
    for least_cost in [1, -1] {
        for scope in [Scope::Everything(BUDGET), Scope::FromRoot(BUDGET)] {
            for _ in 0..count {
                let problem = Problem::random(&mut rng, least_cost).with_copies(&mut rng);
                let graph = problem.graph_of_copies();
                for complete in COMPLETES {
                    let Ok(costed) =
                        graph.costs_by_least(scope, complete, |_, edge, _| edge.cost())
                    else {
                        assert!(least_cost < 1);
                        continue;
                    };
                    let costed = costed.node_order(|&node| Reverse(node));
                    let shape = costed.covers(4 * TARGET, &scratch(&stop), |edge| {
                        let covers = 2 * edge.covers;
                        Edge { covers, ..*edge }.cover()
                    });
                    match shape {
                        Ok(shape) if share && matches!(scope, Scope::Everything(_)) => f(
                            &graph,
                            shape
                                .stand_in(|&node| node % (problem.0.len() / 2))
                                .unwrap(),
                        ),
                        Ok(shape) => f(&graph, shape),
                        Err(error) => assert_eq!(error, BuildError::NoWalk(NoWalk(()))),
                    }
                    share = !share;
                }
            }
        }
    }
}

/// Every position of a table of `for_random_shapes`, and some outside of it.
fn all_positions(graph: &Graph<usize, Edge>) -> impl Iterator<Item = Position<usize>> {
    graph.parts.nodes.iter().flat_map(|&node| {
        (-1..=i32::from(BUDGET) + 5).flat_map(move |budget| {
            (0..=i32::from(4 * TARGET) + 1).map(move |demand| at(node, budget, demand))
        })
    })
}

fn fill<C: Encoding>(plan: &Plan<usize, C>) -> Table<usize, C> {
    plan.reserve().unwrap().fill(&AtomicFlag::new()).unwrap()
}

#[test]
fn first_write_changes_no_bound() {
    for_random_shapes(13, 100, |graph, shape| {
        let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
        for amounts in 1..=3 {
            let mut plan = (plan.clone())
                .share_budgets(NonZeroUsize::new(amounts).unwrap())
                .unwrap();
            let tables = [FirstWrite::System, FirstWrite::Fill].map(|first_write| {
                plan.first_write = first_write;
                fill(&plan)
            });
            let [system, own] = &tables;
            assert_eq!(system.own_bytes(), own.own_bytes());
            for position in all_positions(graph) {
                assert_eq!(system.bound(position), own.bound(position), "{position:?}");
            }
        }
    });
}

/// The buffers must give the values of a table that reads its own layers.
#[test]
fn buffers_change_no_value() {
    // The fills in which a move reads an old layer without its last rows.
    let [mut with_single, mut with_pair] = [0; 2];
    for_random_shapes(9, 500, |graph, mut shape| {
        for storage in STORAGES {
            shape = shape.move_storage(storage).unwrap();
            let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
            let window = plan.window();
            if window.old_rows < plan.rows.nodes.len() {
                let is_old = |m: &&stages::Move<i32>| {
                    let mut outcomes = m.as_slice().iter();
                    outcomes.any(|(packed, _)| usize::from(packed.cost) > window.full)
                };
                let moves = (0..plan.rows.nodes.len()).flat_map(|row| plan.moves.with_edges(row));
                let moves: Vec<_> = moves.collect();
                let old: Vec<_> = moves.iter().filter(is_old).collect();
                let is_pair = |m: &&&_| matches!(m, Outcomes::Worst(_));
                with_pair += usize::from(old.iter().any(|m| is_pair(&m)));
                with_single += usize::from(old.iter().any(|m| !is_pair(&m)));
            }
            let mut reserved = plan.reserve().unwrap();
            let needs_buffers = reserved.buffers.is_some();
            let mut buffers = Buffers::new(window);
            buffers
                .reserve(&MemoryBudget::new(usize::MAX), &plan.layout)
                .unwrap();
            reserved.buffers = Some(buffers);
            let buffered = reserved.fill(&AtomicFlag::new()).unwrap();
            let clipped = plan.fill_clipped();
            let direct = (!needs_buffers).then(|| fill(&plan));
            for position in all_positions(graph) {
                let bound = buffered.bound(position);
                if let Some(direct) = &direct {
                    assert_eq!(bound, direct.bound(position), "{position:?}");
                }
                if bound != Bound::Unknown {
                    assert_eq!(bound, clipped.bound(position), "{position:?}");
                }
            }
        }
    });
    println!("{with_single} fills with old single moves, {with_pair} with old pairs");
    assert!(with_single > 0 && with_pair > 0);
}

/// Each cell has the best bound of its group of layers, over the layers that need the cell.
#[test]
fn shared_budgets_are_the_best_of_their_group() {
    let mut higher = 0;
    for_random_shapes(10, 200, |graph, shape| {
        let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
        let table = fill(&plan);
        // The last ones are more than the layers of most tables.
        for amounts in 1..=10 {
            let shared = (plan.clone())
                .share_budgets(NonZeroUsize::new(amounts).unwrap())
                .unwrap();
            let shared = fill(&shared);
            for position in all_positions(graph) {
                let own = table.bound(position);
                let Bound::AtMost(value) = own else {
                    let bound = shared.bound(position);
                    let is_higher = own == Bound::NoWalk && matches!(bound, Bound::AtMost(_));
                    assert!(bound == own || is_higher, "{position:?}");
                    if position.budget < 0 || own == Bound::Unknown || amounts == 1 {
                        assert_eq!(bound, own);
                    }
                    continue;
                };
                let node = graph.find(&position.node).unwrap();
                let place = shape.place(node).unwrap();
                let row = plan.rows.fill_row(place) as usize;
                let layer = position.budget as usize + usize::from(place.layers.shift);
                let demand = position.demand.min((4 * TARGET).into()) as usize;
                let group = layer.div_ceil(amounts);
                let layers = (0..=usize::from(plan.rows.last[row]))
                    .filter(|t| t.div_ceil(amounts) == group)
                    .filter(|&t| {
                        let strip = plan.layout.layers[t].needed;
                        (strip.lo()..strip.lo() + strip.width()).contains(&demand)
                    });
                let values = layers.filter_map(|t| {
                    let cell = table.cell(t, place.index, demand)?;
                    Points.score(cell)
                });
                let best = values.max().unwrap();
                assert_eq!(shared.bound(position), Bound::AtMost(best), "{position:?}");
                higher += usize::from(best > value);
            }
        }
    });
    println!("{higher} higher bounds");
    assert!(higher > 1_000);
}

#[test]
fn task_cells_change_no_bound() {
    for_random_shapes(12, 50, |graph, shape| {
        let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
        let expected = fill(&plan);
        for (cells, rows) in [
            (0, 0),
            (1, 1),
            (64, 7),
            (usize::MAX, usize::MAX.div_ceil(10)),
        ] {
            let plan = plan.clone().task_cells(cells);
            assert_eq!(plan.rows_per_task(10), rows);
            let table = fill(&plan);
            for position in all_positions(graph) {
                assert_eq!(
                    table.bound(position),
                    expected.bound(position),
                    "{position:?}"
                );
            }
        }
    });
}

#[test]
fn cells_are_bounds_without_a_fixed_number_for_no_walk() {
    const NO_WALK: i32 = i32::MIN;
    let mut without_walk = 0;
    for_random_shapes(13, 200, |graph, shape| {
        let table = fill(&shape.earns(Points, |edge| edge.scores[0]).unwrap());
        let most_demand = table.most_demand as i32;
        for position in all_positions(graph) {
            let place = table.place(table.find(&position.node).unwrap());
            let Some(place) = place else { continue };
            let bounds = table.row(place, position.budget);
            let demand = [position.demand.clamp(0, most_demand); 8];
            let [bound, ..] = bounds.upper8(demand, NO_WALK);
            let [cell, ..] = bounds.cells_x8(demand);
            if bound == NO_WALK {
                assert!(cell < Points.no_walk() / 2, "{position:?}");
                without_walk += 1;
            } else {
                assert_eq!(cell, bound, "{position:?}");
            }
        }
    });
    assert!(without_walk > 1_000);
}

#[test]
fn growing_with_buffers() {
    let stop = AtomicFlag::new();
    let stopped = AtomicFlag::new();
    stopped.set();
    let mut with_buffers = 0;
    for_random_shapes(11, 200, |graph, shape| {
        let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
        let expected = fill(&plan);
        let mut growing = plan.into_growing().unwrap();
        with_buffers += usize::from(growing.buffers.is_some());
        growing.extend_to(2, &stop).unwrap();
        assert_eq!(
            growing.extend_to(BUDGET, &stopped),
            Err(BuildError::Interrupted)
        );
        growing.extend_to(4, &stop).unwrap();
        for shorter in [None, Some(3), Some(5), Some(0)] {
            if let Some(shorter) = shorter {
                growing.shorten_to(shorter);
                growing.extend_to(1, &stop).unwrap();
            }
            growing.extend_to(BUDGET, &stop).unwrap();
            let table = growing.table();
            for position in all_positions(graph) {
                assert_eq!(table.bound(position), expected.bound(position));
            }
        }
    });
    println!("{with_buffers} tables with buffers");
    assert!(with_buffers > 100);
}

/// The levers of `Costed` change no bound that a walk from the root reads.
#[test]
fn node_order_and_reach_group_change_no_value() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(13);
    let [mut other_order, mut wider] = [0; 2];
    for least_cost in [1, -1] {
        for scope in [Scope::Everything(BUDGET), Scope::FromRoot(BUDGET)] {
            for _ in 0..1_000 {
                let problem = Problem::random(&mut rng, least_cost).with_copies(&mut rng);
                // Rows with several blocks, so that a group can need another one.
                let moves = problem.0.iter().map(|moves| {
                    let moves = moves.iter().map(|outcomes| {
                        outcomes.map(|edge| Edge {
                            covers: 5 * edge.covers,
                            ..edge
                        })
                    });
                    moves.collect()
                });
                let problem = Problem(moves.collect());
                let costed = || {
                    let graph = problem.graph();
                    let complete = Complete::WithLeftovers;
                    graph
                        .costs_by_least(scope, complete, |_, edge, _| edge.cost())
                        .ok()
                };
                let Some(plain) = costed() else {
                    assert!(least_cost < 1);
                    continue;
                };
                let target = 8 * TARGET;
                let mut read = HashSet::new();
                problem.read_positions(0, BUDGET.into(), target.into(), &mut read);
                let plan = |costed: &Costed<usize, Edge>| {
                    let shape = costed.covers(target, &scratch(&stop), Edge::cover).ok()?;
                    Some(shape.earns(Points, |edge| edge.scores[0]).unwrap())
                };
                let expected = plan(&plain).map(|plan| (fill(&plan), plan));
                let costed = || costed().unwrap();
                for (is_group, costed) in [
                    (false, costed().node_order(|&node| Reverse(node))),
                    (false, costed().node_order(|&node| (node % 3, node))),
                    (true, costed().reach_group(|&node| node % 4)),
                    (true, costed().reach_group(|_| ())),
                ] {
                    let Some(plan) = plan(&costed) else {
                        assert!(expected.is_none());
                        continue;
                    };
                    let table = fill(&plan);
                    // The nodes of a group can cover more together than each of them.
                    let Some((expected, plain)) = &expected else {
                        assert!(is_group);
                        let root = at(0, BUDGET.into(), target.into());
                        assert_eq!(table.bound(root), Bound::NoWalk);
                        continue;
                    };
                    other_order += usize::from(plan.rows.nodes[..] != plain.rows.nodes[..]);
                    let width = |plan: &Plan<_, _>| -> usize {
                        let layers = plan.layout.layers.iter();
                        layers.map(|layer| layer.needed.width()).sum()
                    };
                    assert!(width(&plan) >= width(plain));
                    assert!(is_group || width(&plan) == width(plain));
                    wider += usize::from(width(&plan) > width(plain));
                    for &(node, budget, demand) in &read {
                        let position = at(node, budget, demand);
                        assert_eq!(table.bound(position), expected.bound(position));
                    }
                }
            }
        }
    }
    println!("{other_order} other orders, {wider} wider tables");
    assert!(other_order > 1_000 && wider > 100);
}

#[test]
fn capped_rounds_up() {
    let stop = AtomicFlag::new();
    // One move with this score, or two of them.
    for cap in [1, 12_000, u16::MAX - 1, u16::MAX] {
        for score in [-1, 0, i32::from(cap) - 1, cap.into(), 65_535, 65_536] {
            let problem = Problem(vec![vec![Outcomes::Single(step(0, score))]]);
            let costed = problem.graph().costs_by_least(
                Scope::Everything(2),
                Complete::WithLeftovers,
                |_, edge, _| edge.cost(),
            );
            let shape = costed.unwrap().covers(2, &scratch(&stop), Edge::cover);
            let plan = shape.unwrap().earns(Capped { cap }, |edge| edge.scores[0]);
            let table = plan.unwrap().reserve().unwrap().fill(&stop).unwrap();
            assert_eq!(table.bound(at(0, 1, 2)), Bound::NoWalk);
            for moves in 1..=2 {
                let exact = moves * score.max(0);
                // The value 0 of a cell means that there is no walk, so with the largest cap every score
                // is one too high.
                let expected = (exact + i32::from(cap == u16::MAX)).min(cap.into());
                let bound = table.bound(at(0, moves, moves));
                assert_eq!(bound, Bound::AtMost(expected), "{cap} {score} {moves}");
            }
        }
    }
}

/// The estimate must have the numbers of the table.
#[test]
fn estimate_matches_the_table() {
    for_random_shapes(12, 50, |_, mut shape| {
        for storage in STORAGES {
            shape = shape.move_storage(storage).unwrap();
            let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
            let mut growing = plan.clone().into_growing().unwrap();
            growing.extend_to(BUDGET, &AtomicFlag::new()).unwrap();
            let estimate = plan.estimate();
            assert_eq!(estimate.updates, growing.update_count());
            assert_eq!(estimate.cells, growing.filled_cells());
            for amounts in 1..=3 {
                let plan = (plan.clone())
                    .share_budgets(NonZeroUsize::new(amounts).unwrap())
                    .unwrap();
                let estimate = plan.estimate();
                let table = fill(&plan);
                assert_eq!(estimate.own_bytes, table.own_bytes());
                let amounts = NonZeroUsize::new(amounts).unwrap();
                let cell_bytes = shape.cell_bytes::<Points>(amounts).unwrap();
                assert_eq!(cell_bytes, estimate.cells * size_of::<i32>());
                assert_eq!(estimate.budget_rounding, amounts.get() - 1);
                let reserved = plan.reserve().unwrap();
                let buffers = reserved.buffers.as_ref().map_or(0, Buffers::bytes);
                let moves = plan.moves.bytes();
                let parts = estimate.own_bytes + estimate.shared_bytes + buffers + moves;
                // The estimate leaves out the lists of the buffers.
                let lists = parts - estimate.peak_bytes;
                assert!(lists < 1_000, "{lists}");
            }
        }
    });
}

/// Each case is a line of "Lookups outside the table" in the design.
#[test]
fn outside_the_table() {
    let stop = AtomicFlag::new();
    let problem = Problem(vec![vec![Outcomes::Single(step(0, 10))]]);
    let graph = problem.graph();
    let costed = graph.costs_by_least(
        Scope::Everything(5),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed.unwrap().covers(3, &scratch(&stop), Edge::cover);
    let shape = shape.unwrap();
    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
    let root = graph.find(&0).unwrap();
    let place = shape.place(root).unwrap();
    let unknown = Points.score(Points.most()).unwrap();

    let mut growing = plan.clone().into_growing().unwrap();
    growing.extend_to(2, &stop).unwrap();
    assert_eq!(growing.table().bound(at(0, 2, 1)), Bound::AtMost(20));
    assert_panics("not filled up to budget 3", || {
        growing.table().bound(at(0, 3, 1))
    });
    assert_panics("not filled up to budget 3", || {
        growing.table().row(place, 3)
    });

    let table = plan.reserve().unwrap().fill(&stop).unwrap();
    // A budget below 0.
    assert_eq!(table.bound(at(0, -1, 0)), Bound::NoWalk);
    assert_eq!(table.bound(at(7, -1, 0)), Bound::NoWalk);
    assert_eq!(table.bound_at(at(place, -1, 0), -7), -7);
    // A node that no walk reaches.
    assert!(graph.find(&7).is_none() && table.find(&7).is_none());
    assert_eq!(table.bound(at(7, 5, 0)), Bound::Unknown);
    // A budget above the scope.
    assert_eq!(table.bound(at(0, 6, 0)), Bound::Unknown);
    assert_eq!(table.bound_at(at(place, 6, 0), -7), unknown);
    // A demand below 0.
    assert_eq!(table.bound(at(0, 5, -3)), table.bound(at(0, 5, 0)));
    assert_eq!(table.bound_at(at(place, 5, -3), -7), 50);
    // Demands below and above the ones that the table has with this budget. With
    // `Scope::Everything`, it has all of them.
    let view = Bounds {
        cells: Points,
        most_demand: 4,
        first: 2,
        row: &[20, 30],
        above: Points.no_walk(),
    };
    let demands = [1, 2, 3, 4].map(|demand| view.bound(demand, -7));
    assert_eq!(demands, [unknown, 20, 30, -7]);
    // A demand above the one of the root.
    assert_eq!(table.bound(at(0, 5, 4)), table.bound(at(0, 5, 3)));
    assert_eq!(table.bound_at(at(place, 5, 4), -7), 50);
    let view = Bounds {
        most_demand: 3,
        ..view
    };
    assert_eq!(view.bound(9, -7), 30);
}

#[test]
fn first_move_wins_ties() {
    let stop = AtomicFlag::new();
    // Moves of one outcome come before those of two. The scores tell the edges apart.
    let edge = |id| Edge {
        scores: [10, id, 0, 0],
        ..step(0, 0)
    };
    let problem = Problem(vec![vec![
        Outcomes::Worst([edge(0), edge(0)]),
        Outcomes::Single(edge(1)),
        Outcomes::Single(edge(2)),
        Outcomes::Single(edge(3)),
    ]]);
    let graph = problem.graph();
    for complete in [Complete::WithLeftovers, Complete::Exactly] {
        let costed = graph.costs_by_least(Scope::Everything(3), complete, |_, edge, _| edge.cost());
        let shape = costed.unwrap().covers(3, &scratch(&stop), Edge::cover);
        let mut shape = shape.unwrap();
        for storage in STORAGES {
            shape = shape.move_storage(storage).unwrap();
            let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
            let mut growing = plan.into_growing().unwrap();
            growing.extend_to(3, &stop).unwrap();
            let walk = growing.best_walk(at(0, 3, 3)).unwrap();
            let ids: Vec<_> = walk.edges(&graph).map(|edge| edge.scores[1]).collect();
            assert_eq!(ids, [1, 1, 1], "{complete:?} {storage:?}");
        }
    }
}

#[test]
fn equal_moves_are_dropped() {
    let [a, b] = [1, 2].map(|score| step(0, score));
    let problem = Problem(vec![vec![
        Outcomes::Single(a),
        Outcomes::Worst([a, b]),
        Outcomes::Single(b),
        Outcomes::Single(a),
        Outcomes::Worst([a, b]),
        Outcomes::Worst([b, a]),
    ]]);
    let graph = problem.graph();
    let (_, moves) = graph.nodes().next().unwrap();
    let moves: Vec<_> = moves.map(|m| m.map(|(_, &edge)| edge)).collect();
    let expected = [
        Outcomes::Single(a),
        Outcomes::Worst([a, b]),
        Outcomes::Single(b),
        Outcomes::Worst([b, a]),
    ];
    assert_eq!(moves, expected);
}

/// `Packed` has a `u16` for a cost, and `u16::MAX` stands for more than any budget.
#[test]
fn largest_budget_is_refused() {
    let problem = Problem(vec![vec![Outcomes::Single(step(0, 0))]]);
    let costs = |budget| {
        let complete = Complete::WithLeftovers;
        let costed =
            (problem.graph()).costs_by_least(Scope::Everything(budget), complete, |_, edge, _| {
                edge.cost()
            });
        costed.err()
    };
    assert_eq!(costs(u16::MAX - 1), None);
    assert_eq!(costs(u16::MAX), Some(Refusal::TooLarge.into()));
}

#[test]
fn exact_budget_keeps_expensive_moves() {
    let stop = AtomicFlag::new();
    let cheap = step(1, 10);
    let expensive = Edge {
        spends: 2,
        needs: 2,
        ..cheap
    };
    let problem = Problem(vec![
        vec![Outcomes::Single(cheap), Outcomes::Single(expensive)],
        vec![],
    ]);
    let graph = problem.graph();
    // The last number is the updates for the budgets 1 and 2 with the demands 0 and 1.
    for (complete, updates) in [(Complete::WithLeftovers, 4), (Complete::Exactly, 8)] {
        let costed = graph.costs_by_least(Scope::Everything(2), complete, |_, edge, _| edge.cost());
        let shape = costed.unwrap().covers(1, &scratch(&stop), Edge::cover);
        let shape = shape.unwrap();
        assert_eq!(shape.update_count(2), 8);
        let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
        let mut growing = plan.into_growing().unwrap();
        growing.extend_to(2, &stop).unwrap();
        assert_eq!(growing.table().bound(at(0, 1, 1)), Bound::AtMost(10));
        assert_eq!(growing.table().bound(at(0, 2, 1)), Bound::AtMost(10));
        assert_eq!(growing.update_count(), updates, "{complete:?}");
    }
}

#[cfg(debug_assertions)]
#[test]
fn false_stand_in_panics() {
    let stop = AtomicFlag::new();
    // Node 1 claims that node 2 is worth as much.
    let earn = |of_1: Outcomes<Edge>, of_2: Outcomes<Edge>| {
        let problem = Problem(vec![
            vec![Outcomes::Single(step(1, 0)), Outcomes::Single(step(2, 0))],
            vec![of_1],
            vec![of_2],
        ]);
        let costed = problem.graph().costs_by_least(
            Scope::Everything(3),
            Complete::WithLeftovers,
            |_, edge, _| edge.cost(),
        );
        let shape = costed.unwrap().covers(1, &scratch(&stop), Edge::cover);
        let shape = shape.unwrap();
        let shape = shape
            .stand_in(|&node| if node == 1 { 2 } else { node })
            .unwrap();
        shape.earns(Points, |edge| edge.scores[0]).map(|_| ())
    };
    let [low, high] = [3, 4].map(|score| step(0, score));
    let is_worse = "a stand-in is worse than its node";

    let single = Outcomes::Single;
    assert_eq!(earn(single(low), single(high)), Ok(()));
    assert_panics(is_worse, || earn(single(high), single(low)));

    let pair = |a, b| Outcomes::Worst([a, b]);
    assert_eq!(earn(pair(low, high), pair(high, low)), Ok(()));
    assert_eq!(earn(pair(low, high), single(low)), Ok(()));
    assert_panics(is_worse, || earn(pair(high, high), pair(high, low)));
    assert_panics(is_worse, || earn(single(high), pair(high, low)));

    // The budget is 3, so a walk can never make the better move.
    let too_expensive = Edge { needs: 4, ..high };
    assert_eq!(earn(single(too_expensive), single(low)), Ok(()));

    // Node 0 reads node 1, which reads node 2.
    let next = |node| vec![single(step(node, 0))];
    let problem = Problem(vec![next(1), next(2), next(2)]);
    let costed = problem.graph().costs_by_least(
        Scope::Everything(3),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    assert_panics("a stand-in has another node as its own stand-in", || {
        shape.stand_in(|&node| (node + 1).min(2)).unwrap()
    });
}

#[cfg(debug_assertions)]
#[test]
fn place_of_another_shape_panics() {
    let stop = AtomicFlag::new();
    let problem = Problem(vec![vec![Outcomes::Single(step(0, 0))]]);
    let graph = problem.graph();
    let node = graph.find(&0).unwrap();
    let costed = graph.costs_by_least(
        Scope::Everything(3),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    let other = shape.stand_in(|&node| node).unwrap();
    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
    let table = plan.reserve().unwrap().fill(&stop).unwrap();
    assert_eq!(table.bound_at(at(shape.place(node).unwrap(), 3, 0), -7), 0);
    let place = other.place(node).unwrap();
    assert_panics("the place is from another shape", || table.row(place, 3));
    assert_panics("the place is from another shape", || {
        table.bound_at(at(place, 3, 0), -7)
    });
}

#[cfg(debug_assertions)]
#[test]
fn node_of_another_graph_panics() {
    let stop = AtomicFlag::new();
    let problem = Problem(vec![vec![Outcomes::Single(step(0, 0))]]);
    let costed = problem.graph().costs_by_least(
        Scope::Everything(3),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
    let table = plan.reserve().unwrap().fill(&stop).unwrap();
    // The graph and its tables have the same nodes.
    assert!(shape.place(table.find(&0).unwrap()).is_some());
    let node = problem.graph().find(&0).unwrap();
    assert_panics("the node is from another graph", || shape.place(node));
    assert_panics("the node is from another graph", || table.place(node));
}

#[test]
fn no_headroom_is_refused() {
    let stop = AtomicFlag::new();
    let graph = Graph::explore((), 1, &MemoryBudget::unlimited(), &stop, |(), out| {
        out.to((), ())
    })
    .unwrap();
    let shape = graph
        .costs_by_least(
            Scope::Everything(10),
            Complete::WithLeftovers,
            |(), (), ()| Cost::new(1),
        )
        .unwrap()
        .covers(10, &scratch(&stop), |()| Cover::new(1, End::Allowed))
        .unwrap();
    // Ten moves with these scores stay just below a third of the value of an impossible cell.
    let largest = 33_333_333;
    for score in [-largest, largest] {
        let plan = shape.earns(Points, |()| score).unwrap();
        let table = plan.reserve().unwrap().fill(&stop).unwrap();
        for budget in 0..=10 {
            for demand in 0..=10 {
                let is_possible = budget > 0 && demand <= budget;
                let moves = if score > 0 { budget } else { demand.max(1) };
                let best = as_bound(is_possible.then_some(moves * score));
                assert_eq!(table.bound(at((), budget, demand)), best);
            }
        }
        let refused = Some(BuildError::Refused(Refusal::NoHeadroom));
        let score = score + score.signum();
        assert_eq!(shape.earns(Points, |()| score).err(), refused);
        assert_eq!(
            shape.earns(FourPoints, |()| [0, 0, 0, score]).err(),
            refused
        );
    }
}

#[test]
fn growing_keeps_finished_layers() {
    let problem = Problem(vec![vec![Outcomes::Single(step(0, 10))]]);
    let costed = problem.graph().costs_by_least(
        Scope::Everything(5),
        Complete::WithLeftovers,
        |_, edge, _| edge.cost(),
    );
    let shape = costed
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    let plan = shape.earns(Points, |edge| edge.scores[0]).unwrap();
    let mut growing = plan.into_growing().unwrap();
    growing.extend_to(3, &AtomicFlag::new()).unwrap();
    assert_eq!((growing.filled_cells(), growing.update_count()), (4, 3));
    let stopped = AtomicFlag::new();
    stopped.set();
    assert_eq!(growing.extend_to(5, &stopped), Err(BuildError::Interrupted));
    assert_eq!(growing.table().bound(at(0, 3, 0)), Bound::AtMost(30));
    growing.shorten_to(1);
    assert_eq!((growing.filled_cells(), growing.update_count()), (2, 1));
    growing.extend_to(5, &AtomicFlag::new()).unwrap();
    assert_eq!(growing.table().bound(at(0, 5, 0)), Bound::AtMost(50));
    assert_panics("the demand is above the one of the root", || {
        growing.best_walk(at(0, 5, 1))
    });
    assert_panics("budget 6 is above the scope", || {
        growing.extend_to(6, &AtomicFlag::new())
    });
}

/// A solver tries a smaller table after `TooLarge`, and the same one again after `OutOfMemory`.
#[test]
fn scratch_says_whether_its_own_limit_was_too_small() {
    let stop = AtomicFlag::new();
    let scratch = Scratch {
        bytes: 10,
        stop: &stop,
    };
    let run = |left, needed: Option<usize>| {
        scratch.run(&MemoryBudget::new(left), |memory| match needed {
            Some(bytes) => memory.reserve(bytes).map(drop).map_err(BuildError::from),
            None => Err(Refusal::OutOfMemory.into()),
        })
    };
    assert_eq!(run(20, Some(10)), Ok(()));
    assert_eq!(run(20, Some(11)), Err(Refusal::TooLarge.into()));
    assert_eq!(run(5, Some(11)), Err(Refusal::TooLarge.into()));
    assert_eq!(run(5, Some(10)), Err(Refusal::OutOfMemory.into()));
    // The allocator refused the memory.
    assert_eq!(run(20, None), Err(Refusal::OutOfMemory.into()));
}

/// The moves of node `id` in a graph with `nodes` nodes, so many that several threads get some. No two
/// nodes have equal edges, and no two moves of a node lead to the same nodes.
fn row_of_many(id: u32, nodes: u32) -> Vec<Outcomes<(u32, [u32; 2])>> {
    let to = |k| ((id + 1 + k) % nodes, [id, k]);
    let pairs = (1..1 + id % 3).map(|k| Outcomes::Worst([to(2 * k), to(2 * k + 1)]));
    std::iter::once(Outcomes::Single(to(0)))
        .chain(pairs)
        .collect()
}

#[test]
fn merge_equal_keeps_the_moves_of_many_nodes() {
    const NODES: u32 = 3000;
    let (memory, stop) = (MemoryBudget::unlimited(), AtomicFlag::new());
    // Nodes `2 * id` and `2 * id + 1` are equal, but their moves lead to different ones.
    let graph = Graph::explore(0_u32, 10_000, &memory, &stop, |node, out| {
        for outcomes in row_of_many(node / 2, NODES) {
            let copy = |(to, edge): (u32, [u32; 2])| (2 * to + (node + edge[1]) % 2, edge);
            match outcomes.map(copy) {
                Outcomes::Single((to, edge)) => out.to(to, edge),
                Outcomes::Worst(pair) => out.worst_of(pair),
            }
        }
    });
    let graph = graph.unwrap();
    assert_eq!(graph.node_count(), 2 * NODES as usize);
    let merged = graph.merge_equal().unwrap();
    let mut ids = HashSet::new();
    for (&node, moves) in merged.nodes() {
        let moves = moves.map(|outcomes| outcomes.map(|(&to, &edge)| (to / 2, edge)));
        assert_eq!(moves.collect::<Vec<_>>(), row_of_many(node / 2, NODES));
        ids.insert(node / 2);
    }
    assert_eq!((merged.node_count(), ids.len()), (3000, 3000));
}

#[test]
fn a_plan_has_the_moves_of_many_nodes() {
    const NODES: u32 = 3000;
    let (memory, stop) = (MemoryBudget::unlimited(), AtomicFlag::new());
    let mut graph = GraphBuilder::new(0, 10_000, &memory, &stop).unwrap();
    while let Some(batch) = graph.next_batch() {
        batch.expand(|node| row_of_many(node, NODES)).unwrap();
    }
    let graph = graph.finish().unwrap();
    let rule = all(&graph)
        .budget(BUDGET)
        .max_plus(|moves, b, value| one() + moves.best(|a| a.gain * value(a.to, b - 1)));
    for storage in STORAGES {
        let shape = rule.as_ref().unwrap().layout(&scratch(&stop)).unwrap();
        let shape = shape.move_storage(storage).unwrap();
        let plan = shape.earns(Points, |_| 1).unwrap();
        assert_eq!(plan.rows.nodes.len(), NODES as usize);
        for (row, &node) in plan.rows.nodes.iter().enumerate() {
            let edges = plan.moves.with_edges(row).map(|m| m.map(|(_, edge)| edge));
            let expected = graph.parts.moves.of(node).iter();
            let expected = expected.map(|m| m.map(|(_, edge)| edge));
            assert!(edges.eq(expected), "{row}");
        }
    }
}
