use super::*;

#[test]
fn read_cell_distinguishes_missing_lanes_from_zero() {
    let strip = Strip { lo: 3, width: 0 };
    let cell = |demand| Lookup {
        row: 0,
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
        row: 0,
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
        row: 1,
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
