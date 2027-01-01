use dp_tables::{
    AtomicFlag, BuildError, Graph, GraphBuilder,
    Outcomes::{self, Single, Worst},
    Refusal,
    memory::{MemoryBudget, OutOfMemory},
};
use rayon::ThreadPoolBuilder;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Explore with the same calls of `Batch::expand_with` for all batches.
fn explore_batches<R: Send, I: Iterator<Item = Outcomes<(u32, ())>>>(
    limit: usize,
    stop: &AtomicFlag,
    expand: impl Fn(u32) -> R + Sync,
    mut append: impl FnMut(R) -> I,
) -> Result<Graph<u32, ()>, BuildError> {
    let mut graph = GraphBuilder::new(0, limit, &MemoryBudget::unlimited(), stop)?;
    while let Some(batch) = graph.next_batch() {
        batch.expand_with(&expand, |result| Ok(append(result)))?;
    }
    Ok(graph.finish()?)
}

fn moves(node: u8) -> Vec<Outcomes<(u8, u8)>> {
    match node {
        0 => vec![Single((8, 1)), Worst([(3, 2), (8, 3)]), Single((0, 4))],
        8 => vec![Single((2, 5)), Single((2, 6)), Single((9, 7))],
        3 => vec![Worst([(9, 8), (4, 9)])],
        4 => vec![Single((0, 10))],
        _ => Vec::new(),
    }
}

#[test]
fn both_explorers_preserve_discovery_and_move_order_at_the_limit() {
    let stop = AtomicFlag::new();
    let order = [0, 8, 3, 2, 9, 4];
    let serial = Graph::explore(
        0,
        order.len(),
        &MemoryBudget::unlimited(),
        &stop,
        |node, out| {
            for m in moves(node) {
                match m {
                    Single((to, edge)) => out.to(to, edge),
                    Worst(pair) => out.worst_of(pair),
                }
            }
            if node == 0 {
                out.to(8, 1);
            }
        },
    )
    .unwrap();
    let mut appended = Vec::new();
    let memory = MemoryBudget::unlimited();
    let mut parallel = GraphBuilder::new(0, order.len(), &memory, &stop).unwrap();
    while let Some(batch) = parallel.next_batch() {
        let expand = |node| (node, moves(node));
        let append = |(node, row)| {
            appended.push(node);
            Ok(row)
        };
        batch.expand_with(expand, append).unwrap();
    }
    assert_eq!(appended, order);
    for graph in [serial, parallel.finish().unwrap()] {
        assert_eq!(graph.node_count(), order.len());
        for ((&node, row), expected) in graph.nodes().zip(order) {
            assert_eq!(node, expected);
            let row = row.map(|m| m.map(|(&to, &edge)| (to, edge)));
            assert_eq!(row.collect::<Vec<_>>(), moves(node), "moves of {node}");
        }
    }
}

#[test]
fn nodes_that_several_threads_find_have_the_same_numbers_as_without_threads() {
    let moves = |node: u32| {
        (0..=node % 7).map(move |i| {
            let to = (node * 7 + i) % 10_000 + 1;
            if i % 3 == 0 {
                Single((to, i))
            } else {
                // The node before is often the one that the last move leads to.
                Worst([(to - 1, i), ((node + 31 * i) % 10_000, node)])
            }
        })
    };
    let stop = AtomicFlag::new();
    let memory = MemoryBudget::unlimited();
    let serial = Graph::explore(1, 10_001, &memory, &stop, |node, out| {
        for m in moves(node) {
            match m {
                Single((to, edge)) => out.to(to, edge),
                Worst(pair) => out.worst_of(pair),
            }
        }
    });
    let in_batches = |threads| {
        let pool = ThreadPoolBuilder::new().num_threads(threads).build();
        pool.unwrap().install(|| {
            let mut graph = GraphBuilder::new(1, 10_001, &memory, &stop).unwrap();
            while let Some(batch) = graph.next_batch() {
                batch.expand(moves).unwrap();
            }
            graph.finish().unwrap()
        })
    };
    let [serial, one, four] = [serial.unwrap(), in_batches(1), in_batches(4)].map(|graph| {
        let rows = graph.nodes().map(|(&node, row)| {
            (
                node,
                row.map(|m| m.map(|(&to, &edge)| (to, edge))).collect(),
            )
        });
        rows.collect::<Vec<(u32, Vec<_>)>>()
    });
    assert!(serial.len() > 5_000);
    assert_eq!(serial, one);
    assert_eq!(serial, four);
}

#[test]
fn the_root_counts_towards_the_limit() {
    let stop = AtomicFlag::new();
    let memory = MemoryBudget::unlimited();
    let serial = Graph::<(), ()>::explore((), 0, &memory, &stop, |_, _| unreachable!());
    let refused = Some(BuildError::Refused(Refusal::TooManyNodes));
    assert_eq!(serial.err(), refused);
    let batches = GraphBuilder::<(), ()>::new((), 0, &memory, &stop);
    assert_eq!(batches.err(), refused);
}

#[test]
fn the_second_outcome_can_exceed_the_node_limit() {
    let graph = Graph::explore(
        0,
        2,
        &MemoryBudget::unlimited(),
        &AtomicFlag::new(),
        |_, out| {
            out.worst_of([(1, ()), (2, ())]);
        },
    );
    assert_eq!(
        graph.err(),
        Some(BuildError::Refused(Refusal::TooManyNodes))
    );
}

#[test]
fn the_first_excess_child_stops_the_row() {
    let row = |()| {
        (1..=10_000).map(|child| {
            assert_eq!(child, 1, "read past the first excess child");
            Single((child, ()))
        })
    };
    let graph = explore_batches(1, &AtomicFlag::new(), |_| (), row);
    assert_eq!(
        graph.err(),
        Some(BuildError::Refused(Refusal::TooManyNodes))
    );
}

#[test]
fn a_large_level_has_several_batches() {
    let stop = AtomicFlag::new();
    let mut graph = GraphBuilder::new(0, usize::MAX, &MemoryBudget::unlimited(), &stop).unwrap();
    let mut sizes = Vec::new();
    let mut nodes = Vec::new();
    while let Some(batch) = graph.next_batch() {
        sizes.push(batch.nodes().len());
        nodes.extend_from_slice(batch.nodes());
        let row = |node| if node == 0 { 1..10_001 } else { 0..0 };
        batch
            .expand(|node| row(node).map(|to| Single((to, ()))))
            .unwrap();
    }
    assert_eq!(graph.finish().unwrap().node_count(), 10_001);
    assert_eq!(sizes, [1, 4096, 4096, 1808]);
    assert!(nodes.into_iter().eq(0..10_001));
}

#[test]
fn a_dropped_batch_is_returned_again() {
    let stop = AtomicFlag::new();
    let mut graph = GraphBuilder::new(7, 1, &MemoryBudget::unlimited(), &stop).unwrap();
    let _ = graph.next_batch();
    let batch = graph.next_batch().unwrap();
    assert_eq!(batch.nodes(), [7]);
    batch.expand(|_| [Single((7, ()))]).unwrap();
    assert!(graph.next_batch().is_none());
}

#[test]
#[should_panic(expected = "a node is not expanded")]
fn a_graph_with_unexpanded_nodes_does_not_finish() {
    let stop = AtomicFlag::new();
    GraphBuilder::<_, ()>::new(0, 1, &MemoryBudget::unlimited(), &stop)
        .unwrap()
        .finish()
        .unwrap();
}

#[test]
fn a_graph_cannot_be_used_after_an_error_and_frees_its_memory() {
    const BYTES: usize = 16 << 10;
    let stop = AtomicFlag::new();
    // The first is refused in the middle of a row, and the second before the row.
    for (children, refuse) in [(1..10_000, false), (1..2, true)] {
        let memory = MemoryBudget::new(BYTES);
        let mut graph = GraphBuilder::new(0, usize::MAX, &memory, &stop).unwrap();
        let batch = graph.next_batch().unwrap();
        let result = batch.expand_with(
            |_| children.clone().map(|to| Single((to, ()))),
            |row| {
                if refuse {
                    Err(OutOfMemory.into())
                } else {
                    Ok(row)
                }
            },
        );
        assert_eq!(result, Err(BuildError::Refused(Refusal::OutOfMemory)));
        assert!(catch_unwind(AssertUnwindSafe(|| graph.next_batch().is_some())).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| graph.finish())).is_err());
        assert_eq!(memory.left(), BYTES);
    }
}

#[test]
fn a_batch_without_enough_memory_frees_what_it_found() {
    let stop = AtomicFlag::new();
    let [mut refused, mut expanded] = [0; 2];
    // Each step of the expansion is the first one without enough memory for some of the budgets.
    for bytes in (1 << 10..32 << 10).step_by(64) {
        let memory = MemoryBudget::new(bytes);
        let mut graph = GraphBuilder::new(0, usize::MAX, &memory, &stop).unwrap();
        let batch = graph.next_batch().unwrap();
        match batch.expand(|_| (1..300).map(|to| Single((to, ())))) {
            Ok(()) => expanded += 1,
            Err(error) => {
                assert_eq!(error, Refusal::OutOfMemory.into());
                assert!(catch_unwind(AssertUnwindSafe(|| graph.next_batch().is_some())).is_err());
                refused += 1;
            }
        }
        drop(graph);
        assert_eq!(memory.left(), bytes);
    }
    assert!(refused > 50 && expanded > 50, "{refused} {expanded}");
}

#[test]
#[should_panic(expected = "an earlier batch returned an error")]
fn a_graph_does_not_finish_after_an_interruption_even_with_all_moves() {
    let stop = AtomicFlag::new();
    let mut graph = GraphBuilder::new(0, 1, &MemoryBudget::unlimited(), &stop).unwrap();
    let append = |()| {
        stop.set();
        Ok([Single((0, ()))])
    };
    let result = graph.next_batch().unwrap().expand_with(|_| (), append);
    assert_eq!(result, Err(BuildError::Interrupted));
    graph.finish().unwrap();
}

#[test]
fn an_interrupted_batch_expands_nothing() {
    let stop = AtomicFlag::new();
    let mut graph = GraphBuilder::<_, ()>::new(0, 1, &MemoryBudget::unlimited(), &stop).unwrap();
    let batch = graph.next_batch().unwrap();
    stop.set();
    let result = batch.expand(|_| -> [_; 0] { unreachable!() });
    assert_eq!(result, Err(BuildError::Interrupted));
}

#[test]
fn a_node_above_the_limit_needs_no_memory() {
    let stop = AtomicFlag::new();
    // The map of the nodes is full with 7 of them, and the budget is too small for a larger one.
    let mut graph = GraphBuilder::new(0, 7, &MemoryBudget::new(600), &stop).unwrap();
    let batch = graph.next_batch().unwrap();
    let result = batch.expand_with(|_| (1..8).map(|to| Single((to, ()))), Ok);
    assert_eq!(result, Err(BuildError::Refused(Refusal::TooManyNodes)));
}

#[test]
fn interruption_during_expansion_skips_append() {
    let stop = AtomicFlag::new();
    let mut appended = false;
    let append = |()| {
        appended = true;
        std::iter::empty()
    };
    let result = explore_batches(1, &stop, |_| stop.set(), append);
    assert_eq!(result.err(), Some(BuildError::Interrupted));
    assert!(!appended);
}

#[test]
fn interruption_on_the_last_level_skips_the_remaining_rows() {
    let stop = AtomicFlag::new();
    let mut appended = Vec::new();
    let append = |node| {
        appended.push(node);
        if node == 1 {
            stop.set();
        }
        let children = if node == 0 { 1..4 } else { 0..0 };
        children.map(|to| Single((to, ())))
    };
    let result = explore_batches(4, &stop, |node| node, append);
    assert_eq!(result.err(), Some(BuildError::Interrupted));
    assert_eq!(appended, [0, 1]);
}

#[test]
fn interruption_takes_priority_over_the_node_limit_in_the_same_row() {
    let stop = AtomicFlag::new();
    let serial = Graph::explore(0, 1, &MemoryBudget::unlimited(), &stop, |_, moves| {
        moves.to(1, ());
        stop.set();
    });
    assert_eq!(serial.err(), Some(BuildError::Interrupted));

    stop.clear();
    let append = |()| {
        stop.set();
        std::iter::once(Single((1, ())))
    };
    let parallel = explore_batches(1, &stop, |_| (), append);
    assert_eq!(parallel.err(), Some(BuildError::Interrupted));
}

#[test]
fn interruption_on_the_last_row_is_reported() {
    let stop = AtomicFlag::new();
    let serial =
        Graph::<(), ()>::explore((), 1, &MemoryBudget::unlimited(), &stop, |(), _| stop.set());
    assert_eq!(serial.err(), Some(BuildError::Interrupted));

    stop.clear();
    let append = |()| {
        stop.set();
        std::iter::empty()
    };
    let parallel = explore_batches(1, &stop, |_| (), append);
    assert_eq!(parallel.err(), Some(BuildError::Interrupted));
}

/// The root has 100 children, so several tasks of `Batch::expand` share the next level.
fn expand_second_level(
    limit: usize,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
    row: impl Fn(u32) -> std::ops::Range<u32> + Sync,
) -> Result<(), BuildError> {
    let mut graph = GraphBuilder::new(0, limit, memory, stop).unwrap();
    let root = graph.next_batch().unwrap();
    root.expand(|_| (1..101).map(|to| Single((to, ()))))
        .unwrap();
    let batch = graph.next_batch().unwrap();
    assert_eq!(batch.nodes().len(), 100);
    let result = batch.expand(|node| row(node).map(|to| Single((to, ()))));
    if result.is_err() {
        assert!(catch_unwind(AssertUnwindSafe(|| graph.next_batch().is_some())).is_err());
    }
    result
}

#[test]
fn a_late_task_can_exceed_the_node_limit() {
    let (memory, stop) = (MemoryBudget::new(1 << 20), AtomicFlag::new());
    // Only node 90 has children that the graph does not know.
    let row = |node| if node == 90 { 100..103 } else { 1..3 };
    let expand = |limit| expand_second_level(limit, &memory, &stop, row);
    assert_eq!(expand(103), Ok(()));
    let too_many = BuildError::Refused(Refusal::TooManyNodes);
    assert_eq!(expand(102), Err(too_many));
    assert_eq!(memory.left(), 1 << 20);
}

#[test]
fn interruption_inside_expand_takes_priority_over_the_node_limit() {
    let (memory, stop) = (MemoryBudget::new(1 << 20), AtomicFlag::new());
    for limit in [101, 1000] {
        stop.clear();
        let result = expand_second_level(limit, &memory, &stop, |node| {
            if node == 50 {
                stop.set();
            }
            node..node + 10
        });
        assert_eq!(result, Err(BuildError::Interrupted));
        assert_eq!(memory.left(), 1 << 20);
    }
}
