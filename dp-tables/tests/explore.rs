use dp_tables::{
    AtomicFlag, BuildError, Graph,
    Outcomes::{self, Single, Worst},
    Refusal,
    memory::MemoryBudget,
};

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
    let parallel = Graph::explore_levels(
        0,
        order.len(),
        &MemoryBudget::unlimited(),
        &stop,
        |node| (node, moves(node)),
        |(node, row)| {
            appended.push(node);
            row.into_iter()
        },
    )
    .unwrap();
    assert_eq!(appended, order);
    for graph in [serial, parallel] {
        assert_eq!(graph.node_count(), order.len());
        for ((&node, row), expected) in graph.nodes().zip(order) {
            assert_eq!(node, expected);
            let row = row.map(|m| m.map(|(&to, &edge)| (to, edge)));
            assert_eq!(row.collect::<Vec<_>>(), moves(node), "moves of {node}");
        }
    }
}

#[test]
fn the_root_counts_towards_the_limit() {
    let stop = AtomicFlag::new();
    let serial = Graph::<(), ()>::explore(
        (),
        0,
        &MemoryBudget::unlimited(),
        &stop,
        |_, _| unreachable!(),
    );
    let parallel = Graph::<(), ()>::explore_levels(
        (),
        0,
        &MemoryBudget::unlimited(),
        &stop,
        |_| unreachable!(),
        |()| std::iter::empty(),
    );
    for result in [serial, parallel] {
        assert_eq!(
            result.err(),
            Some(BuildError::Refused(Refusal::TooManyNodes))
        );
    }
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
    let graph = Graph::explore_levels(
        0,
        1,
        &MemoryBudget::unlimited(),
        &AtomicFlag::new(),
        |_| (),
        row,
    );
    assert_eq!(
        graph.err(),
        Some(BuildError::Refused(Refusal::TooManyNodes))
    );
}

#[test]
fn interruption_during_expansion_skips_append() {
    let stop = AtomicFlag::new();
    let mut appended = false;
    let result = Graph::<(), ()>::explore_levels(
        (),
        1,
        &MemoryBudget::unlimited(),
        &stop,
        |()| stop.set(),
        |()| {
            appended = true;
            std::iter::empty()
        },
    );
    assert_eq!(result.err(), Some(BuildError::Interrupted));
    assert!(!appended);
}

#[test]
fn interruption_on_the_last_level_skips_the_remaining_rows() {
    let stop = AtomicFlag::new();
    let mut appended = Vec::new();
    let result = Graph::explore_levels(
        0,
        4,
        &MemoryBudget::unlimited(),
        &stop,
        |node| node,
        |node| {
            appended.push(node);
            if node == 1 {
                stop.set();
            }
            let children = if node == 0 { 1..4 } else { 0..0 };
            children.map(|to| Single((to, ())))
        },
    );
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
    let parallel = Graph::explore_levels(
        0,
        1,
        &MemoryBudget::unlimited(),
        &stop,
        |_| (),
        |()| {
            stop.set();
            std::iter::once(Single((1, ())))
        },
    );
    assert_eq!(parallel.err(), Some(BuildError::Interrupted));
}

#[test]
fn interruption_on_the_last_row_is_reported() {
    let stop = AtomicFlag::new();
    let serial =
        Graph::<(), ()>::explore((), 1, &MemoryBudget::unlimited(), &stop, |(), _| stop.set());
    assert_eq!(serial.err(), Some(BuildError::Interrupted));

    stop.clear();
    let parallel = Graph::<(), ()>::explore_levels(
        (),
        1,
        &MemoryBudget::unlimited(),
        &stop,
        |()| (),
        |()| {
            stop.set();
            std::iter::empty()
        },
    );
    assert_eq!(parallel.err(), Some(BuildError::Interrupted));
}
