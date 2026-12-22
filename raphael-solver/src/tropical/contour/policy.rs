//! Performance choices. They determine work, memory and proposal quality.
//! No test in this module can certify feasibility or optimality.

use super::Label;
use std::cmp::Reverse;

// Try whole CP first. A coarser table may fit when a fine one does not.
pub(super) const QUANTA: [i32; 2] = [1, 2];
pub(super) const TABLE_CELLS: usize = 1 << 29; // 1 GiB of u16 scores.
pub(super) const GRAPH_LIMIT: usize = 24_000;
pub(super) const MAX_RELAXATIONS: usize = 65;
// Widths in thousandths of base progress. Five eighths of a base
// progress unit covers Rapid Synthesis in eight columns and the
// Veneration variant in twelve. This only selects a rounding grid.
pub(super) const REGULAR: i32 = 300;
pub(super) const RAPID: i32 = 625;
pub(super) const PROPOSAL: usize = 1_024;
// Only optional work is bounded. Losing a cache restarts at the root.
pub(super) const PROPOSAL_LABELS: usize = 1_800_000;
pub(super) const PROPOSAL_PENDING: usize = 1_500_000;
pub(super) const CACHE_PENDING: usize = 1_500_000;

// Most actions spend durability in pairs of 5-point units. Half CP
// prices can make these transitions integral. The bound independently
// covers any overpayment for legal repairs.
pub(super) fn price(n: i32, d: i32) -> (i32, i32) {
    ((2 * n + d / 2) / d, 2)
}

fn partition(v: &mut [Label], index: usize) {
    v.select_nth_unstable_by_key(index, |x| {
        (
            Reverse(x.upper),
            Reverse(x.state.quality),
            Reverse(x.state.cp),
            x.duration,
        )
    });
}

pub(super) fn propose(v: &mut Vec<Label>) {
    if v.len() > PROPOSAL {
        partition(v, PROPOSAL);
        v.truncate(PROPOSAL);
    }
}

// A narrower interval trades extra restarts for less speculation.
pub(super) fn span(base_quality: u16) -> u16 {
    base_quality.div_ceil(3)
}

// Try a progress price in eighths of a grid cell per CP. A successful
// potential check is mandatory before omitting any lanes.
pub(super) const PROGRESS_RATE: i64 = 3;

// Each reduced budget layer is a barrier. Avoid waking workers for
// small effects graphs and near the top where few rows are live.
pub(super) const ROW_GRAIN: usize = 16;

// Above the ordinary vertex limit, halve the number of columns.
// Both grids still align with the 5x and 7.5x progress multipliers.
pub(super) fn fallback_scale(vertices: usize) -> i32 {
    if vertices > GRAPH_LIMIT {
        RAPID * 2
    } else {
        RAPID
    }
}

// CP tends to be even and ordinary touches spend ten durability
// per stack. Align these steps on whole cells when possible.
pub(super) fn phase(num: i32, stacks: u8) -> i32 {
    2 * num * i32::from(stacks)
}
