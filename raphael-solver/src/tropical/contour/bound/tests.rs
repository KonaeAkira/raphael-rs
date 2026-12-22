use super::*;

#[test]
fn read_cell_distinguishes_missing_lanes_from_zero() {
    let strip = Strip { lo: 3, width: 0 };
    let cell = |demand| Lookup {
        row: RowId(0),
        demand,
        earned: 0,
    };
    assert_eq!(read_cell(&[], 0, strip, cell(2), 13), 13);
    assert_eq!(read_cell(&[], 0, strip, cell(3), 13), -1);
    let one = Strip { lo: 3, width: 1 };
    assert_eq!(read_cell(&[65522], 0, one, cell(3), 13), 0);
}

#[test]
fn read_cell_retains_signed_deficit_and_raw_quality() {
    let strip = Strip { lo: 0, width: 1 };
    let cell = |earned| Lookup {
        row: RowId(0),
        demand: 0,
        earned,
    };
    assert_eq!(read_cell(&[0], 0, strip, cell(0), 0), -65535);
    assert_eq!(read_cell(&[65535], 0, strip, cell(65535), 65535), 131070);
}

#[test]
fn read_cell_subtracts_the_strip_origin_before_adding_the_row_offset() {
    let values = [0, 0, 0, 65534, 65535];
    let lo = usize::MAX - 1;
    let strip = Strip { lo, width: 2 };
    let cell = |demand| Lookup {
        row: RowId(1),
        demand,
        earned: 4,
    };
    assert_eq!(read_cell(&values, 1, strip, cell(lo), 5), 8);
    assert_eq!(read_cell(&values, 1, strip, cell(usize::MAX), 5), 9);
}

#[test]
fn shifted_budget_covers_refunds_and_zero_balance() {
    for step in [1, 2] {
        let b = Budget {
            num: 17,
            den: 2,
            grid: Grid {
                cp_step: step,
                progress_scale: 300,
            },
            base: 100,
            extra: 0,
            refund: 1,
        };
        let m = step * b.den;
        for i in 0..m {
            for j in 0..m {
                for cp in [-20, 0, 7, 18, 25] {
                    for d in 0..=4 {
                        let raw = cp * b.den + d * b.num;
                        for c in raw.max(0)..=raw.max(0) + m {
                            let next = (c + i) / m - b.cost(cp, d, i - j);
                            assert!(next >= (c - raw + j) / m);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn active_rows_reorder_nodes_and_keep_discovery_order_at_ties() {
    let active = BudgetSchedule::active(&[10, -1, 5, 9, 5]);
    assert_eq!(active, [NodeId(0), NodeId(3), NodeId(2), NodeId(4)]);
}

#[test]
fn assigning_children_preserves_first_discovery_and_duplicate_edges() {
    let root = Effects::initial(&crate::tropical::tests::settings(&[]).simulator_settings);
    let mut other = root;
    other.set_great_strides(3);
    let mut nodes = EffectIndex::new(root);
    let raw = [other, root, other].map(|child| Edge {
        child,
        progress: 0,
        cp: 0,
        dur: 0,
        quality: 0,
    });
    let row = nodes.assign_child_ids(raw.to_vec());
    assert_eq!(nodes.by_id, [root, other]);
    assert_eq!(
        row.iter().map(|edge| edge.child).collect::<Vec<_>>(),
        [NodeId(1), NodeId(0), NodeId(1)]
    );
}

#[test]
fn packing_declines_the_first_row_that_would_wrap() {
    let last = usize::from(u16::MAX);
    let nodes: Vec<_> = (0..=last + 1).map(NodeId).collect();
    let sim = crate::tropical::tests::settings(&[]).simulator_settings;
    let grid = Grid {
        cp_step: 1,
        progress_scale: policy::REGULAR,
    };
    let schedule = BudgetSchedule {
        budget: Budget::new(&sim, grid),
        phase: vec![0; nodes.len()],
        offset: vec![0; nodes.len()],
        root_budget: 0,
    };
    let vertices = schedule.vertices(&nodes[..=last]).unwrap();
    assert_eq!(vertices[last].row, Some(RowId(u16::MAX)));
    assert_eq!(vertices[last + 1].row, None);
    assert!(schedule.vertices(&nodes).is_none());
}
