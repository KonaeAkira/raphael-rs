use super::*;
use crate::{all, done_if, from_root, one};
use std::sync::atomic::{AtomicUsize, Ordering};

fn check_plan<C: Encoding>(
    graph: &Graph<usize, Edge>,
    expected: &Plan<usize, C>,
    actual: &Plan<usize, C>,
    stop: &AtomicFlag,
) where
    C::Weight: PartialEq + Debug,
    C::Score: PartialEq + Debug,
{
    assert_eq!(expected.complete, actual.complete);
    assert_eq!(expected.rows.nodes[..], actual.rows.nodes[..]);
    assert_eq!(expected.estimate().cells, actual.estimate().cells);
    assert_eq!(expected.estimate().updates, actual.estimate().updates);
    assert_eq!(expected.estimate().peak_bytes, actual.estimate().peak_bytes);
    for row in 0..expected.rows.nodes.len() {
        let moves = |plan: &Plan<usize, C>| plan.moves.with_edges(row).collect::<Vec<_>>();
        assert_eq!(moves(expected), moves(actual));
    }
    let fill = |plan: &Plan<usize, C>| plan.reserve().unwrap().fill(stop).unwrap();
    let (old, new) = (fill(expected), fill(actual));
    for (&node, _) in graph.nodes() {
        for budget in 0..=i32::from(BUDGET) {
            for need in 0..=i32::from(TARGET) {
                let pos = at(node, budget, need);
                assert_eq!(old.bound(pos), new.bound(pos), "{pos:?}");
            }
        }
    }
}

#[test]
fn exact_spending_preserves_packed_moves_and_every_bound_when_rescored() {
    let stop = AtomicFlag::new();
    let mut rng = StdRng::seed_from_u64(123);
    for _ in 0..32 {
        let problem = Problem::random(&mut rng, 1);
        let graph = problem.graph();
        let old = graph
            .costs(
                Scope::Everything(BUDGET),
                Complete::Exactly,
                Time::budget(),
                |_, edge, _| {
                    let reserve = edge.spends + i32::from(!edge.ends);
                    edge.cost().needs(reserve)
                },
            )
            .unwrap()
            .covers(TARGET, &scratch(&stop), Edge::cover)
            .unwrap();
        let calls = AtomicUsize::new(0);
        let rule = all(&graph)
            .budget(BUDGET)
            .demand(TARGET)
            .max_plus(|moves, budget, need, best| {
                calls.fetch_add(1, Ordering::Relaxed);
                moves.best(|a| {
                    let left = budget.require(a.edge.needs) - a.edge.spends;
                    let missing = need.saturating_sub(a.edge.covers);
                    let finish = left.is_zero() & missing.is_zero() & a.edge.ends;
                    a.gain * (best(a.to, left, missing) + done_if(finish))
                })
            })
            .unwrap();
        let new = rule.layout(&scratch(&stop)).unwrap();
        let old = old.move_storage(MoveStorage::SharedShape).unwrap();
        let new = new.move_storage(MoveStorage::SharedShape).unwrap();
        for index in [0, 1] {
            let plan =
                |shape: &Shape<usize, Edge>| shape.earns(Points, |e| e.scores[index]).unwrap();
            let (before, after) = (plan(&old), plan(&new));
            check_plan(&graph, &before, &after, &stop);
            let mut growing = after.into_growing().unwrap();
            for end in [BUDGET, 3, BUDGET] {
                growing.shorten_to(end);
                growing.extend_to(end, &stop).unwrap();
                let pos = at(0, end.into(), TARGET.into());
                let query = Question {
                    budget: pos.budget,
                    demand: pos.demand,
                    complete: Complete::Exactly,
                    score: index,
                };
                assert_eq!(growing.table().bound(pos), as_bound(problem.best(0, query)));
            }
        }
        assert_eq!(calls.load(Ordering::Relaxed), graph.node_count());
    }
}

#[test]
fn a_refund_requires_a_falling_key_and_reuses_the_rule_at_each_resolution() {
    let stop = AtomicFlag::new();
    let mut refund = step(1, 7);
    refund.spends = -2;
    refund.needs = 3;
    refund.ends = false;
    refund.covers = 3;
    let mut last = step(2, 10);
    last.spends = 5;
    last.needs = 5;
    last.covers = 4;
    let graph = Problem(vec![
        vec![Outcomes::Single(refund)],
        vec![Outcomes::Worst([last, step(2, 8)])],
        vec![],
    ])
    .graph();
    let calls = AtomicUsize::new(0);
    let build = |offset: u16| {
        from_root(&graph)
            .budget(BUDGET)
            .fill_order(|n, b| b + if n == 0 { offset } else { 0 })
            .demand(4)
            .max_plus(|moves, budget, need, best| {
                moves.best(|a| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let left = budget.require(a.edge.needs) - a.edge.spends;
                    let missing = need.saturating_sub(a.edge.covers);
                    a.gain * (best(a.to, left, missing) + done_if(missing.is_zero() & a.edge.ends))
                })
            })
    };
    assert_eq!(
        build(2).err(),
        Some(Refusal::WrongOrder { from: 0, to: 1 }.into())
    );
    calls.store(0, Ordering::Relaxed);
    let rule = build(3).unwrap();
    let old = graph
        .costs(
            Scope::FromRoot(BUDGET),
            Complete::WithLeftovers,
            Time::budget_plus(|&n: &usize| if n == 0 { 3 } else { 0 }),
            |_, e, _| e.cost(),
        )
        .unwrap();
    let cells = Capped { cap: 100 };
    for step in [1, 2, 3] {
        let units = |x: i32| (x + step - 1) / step;
        let demand = units(4) as u16;
        let before = old
            .covers(demand, &scratch(&stop), |e| {
                Cover::new(units(e.covers), e.cover().end)
            })
            .unwrap();
        let after = rule.layout_at(step, &scratch(&stop)).unwrap();
        for width in 1..=3 {
            let plan = |shape: &Shape<usize, Edge>| {
                shape
                    .earns(cells, |e| e.scores[0])
                    .unwrap()
                    .share_budgets(NonZeroUsize::new(width).unwrap())
                    .unwrap()
            };
            check_plan(&graph, &plan(&before), &plan(&after), &stop);
            let table = plan(&after).reserve().unwrap().fill(&stop).unwrap();
            assert_eq!(
                table.bound(at(0, BUDGET.into(), demand.into())),
                Bound::AtMost(15)
            );
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

#[test]
fn stopping_anywhere_takes_the_best_for_each_score_independently() {
    let stop = AtomicFlag::new();
    let problem = Problem(vec![vec![
        Outcomes::Single(Edge {
            scores: [-1, 8, 2, 4],
            ..step(0, 0)
        }),
        Outcomes::Single(Edge {
            scores: [-3, 5, 9, 4],
            ..step(0, 0)
        }),
    ]]);
    let graph = problem.graph();
    let old = graph
        .costs(
            Scope::Everything(BUDGET),
            Complete::Whenever,
            Time::budget(),
            |_, e, _| e.cost(),
        )
        .unwrap()
        .without_demand(&scratch(&AtomicFlag::new()))
        .unwrap();
    let new = all(&graph)
        .budget(BUDGET)
        .max_plus(|moves, b, score| one() + moves.best(|a| a.gain * score(a.to, b - a.edge.spends)))
        .unwrap()
        .layout(&scratch(&stop))
        .unwrap();
    let plan = |shape: &Shape<usize, Edge>| shape.earns(FourPoints, |e| e.scores).unwrap();
    check_plan(&graph, &plan(&old), &plan(&new), &stop);
    let table = plan(&new).reserve().unwrap().fill(&stop).unwrap();
    assert_eq!(table.bound(at(0, 2, 0)), Bound::AtMost([0, 16, 18, 8]));
}

#[test]
fn a_rule_cannot_redirect_an_edge_or_test_another_position() {
    let graph = Problem(vec![vec![Outcomes::Single(step(0, 10))]]).graph();
    for (child, spend, cover) in [(1, 1, 1), (0, 2, 1), (0, 1, 2)] {
        let result = all(&graph)
            .budget(3)
            .demand(1)
            .max_plus(|moves, b, d, value| {
                moves.best(|a| {
                    let test = (b - spend).is_zero() & d.saturating_sub(cover).is_zero();
                    a.gain * (value(child, b - 1, d.saturating_sub(1)) + done_if(test))
                })
            });
        assert_eq!(result.err(), Some(Refusal::InvalidRule { node: 0 }.into()));
    }
}

#[test]
fn the_first_wrong_node_is_reported() {
    let nodes = 5000;
    let (memory, stop) = (MemoryBudget::unlimited(), AtomicFlag::new());
    let graph = Graph::explore(0, nodes, &memory, &stop, |node, out| {
        if node + 1 < nodes {
            out.to(node + 1, ());
        }
    });
    let graph = graph.unwrap();
    for first in [0, 1023, 1024, 3000] {
        let is_wrong = |node| node == first || node == 4000;
        let rule = all(&graph).budget(3).max_plus(|moves, b, value| {
            one()
                + moves.best(|a| {
                    let child = if is_wrong(a.to - 1) { a.to - 1 } else { a.to };
                    a.gain * value(child, b - 1)
                })
        });
        let wrong = Refusal::InvalidRule { node: first };
        assert_eq!(rule.err(), Some(wrong.into()));
        let order = all(&graph).budget(3).max_plus(|moves, b, value| {
            one() + moves.best(|a| a.gain * value(a.to, b - i32::from(!is_wrong(a.to - 1))))
        });
        let (from, to) = (first, first + 1);
        assert_eq!(order.err(), Some(Refusal::WrongOrder { from, to }.into()));
    }
}

#[test]
fn exact_completion_rejects_a_nonzero_offset() {
    let graph = Problem(vec![vec![Outcomes::Single(step(0, 1))]]).graph();
    let result = all(&graph)
        .budget(3)
        .fill_order(|_, b| b + 1)
        .demand(1)
        .max_plus(|moves, b, d, value| {
            moves.best(|a| {
                let left = b - 1;
                let need = d.saturating_sub(1);
                a.gain * (value(a.to, left, need) + done_if(left.is_zero() & need.is_zero()))
            })
        });
    assert_eq!(result.err(), Some(Refusal::KeyWithExactBudget.into()));
}

#[test]
fn an_empty_row_keeps_its_completion_rule() {
    let stop = AtomicFlag::new();
    let graph = Problem(vec![vec![]]).graph();
    let exact = all(&graph)
        .budget(1)
        .demand(0)
        .max_plus(|moves, b, d, value| {
            moves.best(|a| {
                let left = b - 1;
                a.gain * (value(a.to, left, d) + done_if(left.is_zero() & d.is_zero()))
            })
        })
        .unwrap();
    let whenever = all(&graph)
        .budget(1)
        .max_plus(|moves, b, value| one() + moves.best(|a| a.gain * value(a.to, b - 1)))
        .unwrap();
    let plan = |rule: crate::Recurrence<usize, Edge>| {
        rule.layout(&scratch(&stop))
            .unwrap()
            .earns(Points, |_| 0)
            .unwrap()
    };
    let exact = plan(exact);
    assert_eq!(exact.complete, Complete::Exactly);
    let fill = |plan: Plan<usize, Points>| plan.reserve().unwrap().fill(&stop).unwrap();
    let root = at(0, 1, 0);
    assert_eq!(fill(exact).bound(root), Bound::NoWalk);
    assert_eq!(fill(plan(whenever)).bound(root), Bound::AtMost(0));
}

#[test]
fn mixed_lanes_distinguish_missing_positions_from_impossible_walks() {
    let stop = AtomicFlag::new();
    let graph = Problem(vec![
        vec![Outcomes::Single(step(1, 3))],
        vec![Outcomes::Single(step(0, 8))],
    ])
    .graph();
    let plan = all(&graph)
        .budget(3)
        .demand(3)
        .max_plus(|moves, b, d, value| {
            moves.best(|a| {
                let need = d.saturating_sub(1);
                a.gain * (value(a.to, b - 1, need) + done_if(need.is_zero()))
            })
        })
        .unwrap()
        .layout(&scratch(&stop))
        .unwrap()
        .earns(Capped { cap: 30 }, |e| e.scores[0])
        .unwrap();
    let mut growing = plan.into_growing().unwrap();
    growing.extend_to(1, &stop).unwrap();
    stop.set();
    assert_eq!(growing.extend_to(3, &stop), Err(BuildError::Interrupted));
    assert_eq!(growing.table().bound(at(0, 1, 1)), Bound::AtMost(3));
    stop.clear();
    growing.extend_to(3, &stop).unwrap();
    let table = growing.table();
    let [a, b] = [0, 1].map(|n| table.place(graph.find(&n).unwrap()).unwrap());
    let positions = [a, b, a, b, a, b, b, a];
    let budgets = [1, 1, 2, 3, 4, -1, 0, 1];
    let demands = [1, 1, 2, 3, 3, 0, 1, 2];
    assert_eq!(
        table.upper8(positions, budgets, demands, -1),
        [3, 8, 11, 19, 30, -1, -1, -1]
    );
    assert_eq!(
        growing.row(a, 1).upper8(demands, -1),
        [3, 3, -1, -1, -1, 3, 3, -1]
    );
}

#[test]
fn independent_lookups_match_rows_across_shared_budgets() {
    let cap = 60;
    for_random_shapes(34, 24, |graph, shape| {
        let plan = shape.earns(Capped { cap }, |e| e.scores[0]).unwrap();
        let table = fill(&plan.share_budgets(NonZeroUsize::new(3).unwrap()).unwrap());
        for (&node, _) in graph.nodes() {
            let Some(place) = table.place(graph.find(&node).unwrap()) else {
                continue;
            };
            for offset in -1..=i32::from(BUDGET) {
                let budgets = std::array::from_fn(|i| offset + i as i32);
                for need in -1..=i32::from(4 * TARGET) {
                    let demands = std::array::from_fn(|i| need + i as i32);
                    let actual = table.upper8([place; 8], budgets, demands, -1);
                    for ((budget, demand), got) in budgets.into_iter().zip(demands).zip(actual) {
                        let pos = at(node, budget, demand);
                        let expected = match table.bound(pos) {
                            Bound::AtMost(score) => score,
                            Bound::NoWalk => -1,
                            Bound::Unknown => i32::from(cap),
                        };
                        assert_eq!(got, expected, "{pos:?}");
                        assert_eq!(got, table.row(place, budget).bound(demand, -1), "{pos:?}");
                    }
                }
            }
        }
    });
}

#[test]
fn exact_spending_does_not_need_a_demand() {
    let stop = AtomicFlag::new();
    let graph = Graph::explore((), 1, &MemoryBudget::unlimited(), &stop, |(), out| {
        for coin in [3, 4] {
            out.to((), coin);
        }
    })
    .unwrap();
    let table = all(&graph)
        .budget(6)
        .max_plus(|moves, amount, change| {
            moves.best(|a| {
                let left = amount - *a.edge;
                a.gain * (change((), left) + done_if(left.is_zero()))
            })
        })
        .unwrap()
        .layout(&scratch(&stop))
        .unwrap()
        .earns(Points, |_| -1)
        .unwrap()
        .reserve()
        .unwrap()
        .fill(&stop)
        .unwrap();
    assert_eq!(table.bound(at((), 6, 0)), Bound::AtMost(-2));
    assert_eq!(table.bound(at((), 5, 0)), Bound::NoWalk);
}

#[test]
fn a_free_move_can_finish_at_a_goal_node() {
    let stop = AtomicFlag::new();
    let graph = Graph::explore(2_u16, 3, &MemoryBudget::unlimited(), &stop, |n, out| {
        if n > 0 {
            out.to(n - 1, ());
        }
    })
    .unwrap();
    let table = from_root(&graph)
        .budget(0)
        .fill_order(|n, b| b + n)
        .max_plus(|moves, b, distance| {
            moves.best(|a| a.gain * (distance(a.to, b - 0) + done_if(a.to == 0)))
        })
        .unwrap()
        .layout(&scratch(&stop))
        .unwrap()
        .earns(Points, |_| -1)
        .unwrap()
        .reserve()
        .unwrap()
        .fill(&stop)
        .unwrap();
    assert_eq!(table.bound(at(2, 0, 0)), Bound::AtMost(-2));
}
