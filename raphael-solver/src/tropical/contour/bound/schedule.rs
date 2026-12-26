use super::{
    model::{Budget, Edge, Grid, Potential, Specialists},
    refusal::TableError,
    row::{Added, Scale},
    strip::Strip,
};
use crate::AtomicFlag;
use crate::tropical::CheckedSettings;
use crate::tropical::contour::policy;
use crate::tropical::graph::{self, Moves, NodeId};
use crate::tropical::skyline::{self, Skyline};
use raphael_sim::{Effects, SimulationState, SpecialQualityState};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::num::NonZeroU16;

/// Only reachable nodes get a row, in descending order of remaining budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
struct RowId(u32);

/// A row in the order in which a layer is filled. The table stores the rows in the order of
/// `RowId`. The fill is faster in this order, and lookups in the search are faster in that one.
#[derive(Clone, Copy, Debug, PartialOrd, Ord, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct FillRow(u32);

#[cfg(test)]
impl FillRow {
    pub(super) fn new(row: u32) -> Self {
        Self(row)
    }
}

impl From<FillRow> for usize {
    fn from(row: FillRow) -> Self {
        row.0 as Self
    }
}

impl From<RowId> for usize {
    fn from(row: RowId) -> Self {
        row.0 as Self
    }
}

// The sweeps read every edge many times. In measurements on 64-bit targets they took twice as
// long with a `NodeId`, which makes this 16 bytes.
#[derive(Clone, Copy)]
struct EdgeCost {
    child: u32,
    /// The budget layers that the edge uses, before the offsets of its two nodes.
    layers: i32,
}

/// The costs of the edges of node `i` are `costs[origins[i]..origins[i + 1]]`.
struct EdgeCosts {
    costs: Vec<EdgeCost>,
    origins: Vec<usize>,
}

impl EdgeCosts {
    fn node_count(&self) -> usize {
        self.origins.len() - 1
    }

    fn of(&self, NodeId(i): NodeId) -> &[EdgeCost] {
        &self.costs[self.origins[i]..self.origins[i + 1]]
    }

    fn required_offset(&self, offset: &[i32], i: usize) -> i32 {
        // Compute one maximum against a fixed row input. A self-edge
        // can only increase it if no positive-delay schedule exists.
        let mut best = offset[i];
        for e in self.of(NodeId(i)) {
            best = best.max(offset[e.child as usize] + 1 - e.layers);
        }
        best
    }

    fn sweep(&self, offset: &mut [i32]) -> bool {
        let mut changed = false;
        for i in (0..self.node_count()).rev() {
            let best = self.required_offset(offset, i);
            if best > offset[i] {
                offset[i] = best;
                changed = true;
            }
        }
        changed
    }

    fn offsets(&self) -> Option<Vec<i32>> {
        let mut offset = vec![0; self.node_count()];
        // Every edge needs a positive delay. A sweep with no changes
        // certifies all edges at once, including free ticks and refunds.
        for _ in 0..policy::MAX_RELAXATIONS {
            if !self.sweep(&mut offset) {
                return Some(offset);
            }
        }
        None
    }
}

pub(super) type Nodes = graph::Nodes<Specialists>;

pub(super) struct Graph {
    pub(super) nodes: Nodes,
    edges: Vec<Moves<Edge>>,
}

impl Graph {
    pub(super) fn compile(
        settings: CheckedSettings,
        stop: &AtomicFlag,
        specialists: Specialists,
        node_limit: usize,
    ) -> Result<Self, TableError> {
        let graph::Graph {
            nodes,
            mut edges,
            tick,
        } = graph::Graph::build(specialists, settings, node_limit, stop)?;
        for (i, (row, child)) in edges.iter_mut().zip(tick).enumerate() {
            if child != NodeId(i) {
                row.single.push(Edge {
                    child,
                    ..Edge::default()
                });
            }
        }
        Ok(Self { nodes, edges })
    }

    fn phases(&self, budget: Budget) -> Vec<i32> {
        let mut phase = Vec::with_capacity(self.nodes.by_id().len());
        for node in self.nodes.by_id() {
            phase.push(budget.phase(node.effects));
        }
        phase
    }

    fn edge_costs(&self, budget: Budget, phase: &[i32]) -> Option<EdgeCosts> {
        let mut costs = Vec::with_capacity(self.edges.iter().map(|e| e.iter().count()).sum());
        let mut origins = vec![0];
        for (i, edges) in self.edges.iter().enumerate() {
            for e in edges.iter() {
                let NodeId(child) = e.child;
                costs.push(EdgeCost {
                    child: u32::try_from(child).ok()?,
                    layers: budget.cost(e.cp, e.dur, phase[i] - phase[child]),
                });
            }
            origins.push(costs.len());
        }
        Some(EdgeCosts { costs, origins })
    }

    /// The schedule and the highest layer of each node, which is negative if the node has no row.
    fn budget_schedule(&self, grid: Grid) -> Option<(BudgetSchedule, Vec<i32>)> {
        let sim = &self.nodes.settings.simulator_settings;
        let budget = Budget::new(sim, grid, self.nodes.relaxation);
        let phase = self.phases(budget);
        let costs = self.edge_costs(budget, &phase)?;
        let offset = costs.offsets()?;
        let root = Potential {
            phase: phase[0],
            offset: offset[0],
        };
        let root_budget = usize::try_from(budget.state(SimulationState::new(sim), root)).ok()?;
        let schedule = BudgetSchedule {
            budget,
            phase,
            offset,
            root_budget,
        };
        let hi = schedule.limits(&costs);
        Some((schedule, hi))
    }

    fn reindex(&self, grid: Grid) -> Option<RowIndex<'_>> {
        let (budget_schedule, hi) = self.budget_schedule(grid)?;
        let active = BudgetSchedule::active(&hi);
        let vertices = budget_schedule.vertices(&active)?;
        // All delays are positive, so the root is the unique maximal row.
        debug_assert!(matches!(
            vertices[0].row,
            Some(ActiveRow { id: RowId(0), .. })
        ));
        // Consecutive rows with similar effects read children that are close in memory. Rows that
        // differ only in Inner Quiet are consecutive, because it is in the lowest bits of
        // `Effects`.
        let mut filled = active;
        filled.sort_unstable_by_key(|&(NodeId(i), _)| {
            let node = self.nodes.by_id()[i];
            (node.after_poor, node.effects)
        });
        let mut by_id = vec![FillRow(0); filled.len()];
        for (row, &(NodeId(i), _)) in (0..).zip(&filled) {
            by_id[usize::from(vertices[i].row?.id)] = FillRow(row);
        }
        Some(RowIndex {
            graph: self,
            budget_schedule,
            hi,
            filled,
            by_id,
            vertices,
        })
    }

    pub(super) fn pack_rows(&self, grid: Grid) -> Option<(Budget, Vec<Vertex>, Rows)> {
        let index = self.reindex(grid)?;
        let filled = index.rows()?;
        let RowIndex {
            budget_schedule: BudgetSchedule { budget, .. },
            vertices,
            by_id,
            ..
        } = index;
        Some((budget, vertices, Rows { filled, by_id }))
    }

    #[cfg(test)]
    pub(super) fn edges(&self) -> &[Moves<Edge>] {
        &self.edges
    }
}

#[derive(Copy, Clone)]
pub(super) struct Arc {
    /// The least budget layer with this arc. It is at least `delay`.
    pub(super) start: u16,
    /// Formal verification needs a positive delay, so that a layer reads only earlier layers.
    pub(super) delay: NonZeroU16,
    pub(super) child: FillRow,
    pub(super) added: Added,
}

// Every budget layer scans these arcs. Keep all fields packed.
const _: () = assert!(size_of::<Arc>() == size_of::<FillRow>() + 4 * size_of::<u16>());

impl Skyline for Arc {
    type Context = ();

    // Each run has one destination.
    fn same_run(self, other: Self) -> bool {
        self.child == other.child
    }

    // In this relaxation more budget and less remaining demand can only
    // increase the best suffix value. A larger positive gain also preserves
    // the terminal option. The real search must still try the original edges.
    fn covers(self, b: Self, (): ()) -> bool {
        self.delay <= b.delay
            && self.start <= b.start
            && self.added.gain >= b.added.gain
            && self.added.quality >= b.added.quality
    }
}

fn covers_pair(a: &[Arc; 2], b: &[Arc; 2]) -> bool {
    (a.iter().zip(b)).all(|(a, b)| a.same_run(*b) && a.covers(*b, ()))
}

/// Keep `new` unless a kept pair covers it, and drop the kept pairs that it covers.
fn insert_pair(either: &mut Vec<[Arc; 2]>, new: [Arc; 2]) {
    if !either.iter().any(|old| covers_pair(old, &new)) {
        either.retain(|old| !covers_pair(&new, old));
        either.push(new);
    }
}

/// `reach` merges rows with the same group. Rows with another offset or phase convert CP and
/// durability to budget differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Group {
    effects: Effects,
    potential: Potential,
}

impl Group {
    pub(super) fn new(effects: Effects, potential: Potential) -> Self {
        Self {
            effects: effects
                .strip_quality_effects()
                .with_special_quality_state(SpecialQualityState::Normal),
            potential,
        }
    }
}

pub(super) struct Row {
    pub(super) limit: u32,
    pub(super) group: Group,
    pub(super) arcs: Moves<Arc>,
}

pub(super) struct Rows {
    /// Indexed by `FillRow`.
    pub(super) filled: Vec<Row>,
    /// Indexed by `RowId`. The first one is the root. The limits of these rows never increase.
    pub(super) by_id: Vec<FillRow>,
}

/// A row and its limit. Keeping them together makes formal verification easier, because the limit
/// always belongs to this row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ActiveRow {
    id: RowId,
    /// The highest layer that has this row.
    limit: u32,
}

impl ActiveRow {
    #[cfg(test)]
    pub(super) fn new(id: u32, limit: u32) -> Self {
        let id = RowId(id);
        Self { id, limit }
    }

    #[inline]
    pub(super) fn index(self) -> usize {
        self.id.into()
    }

    #[inline]
    pub(super) fn limit(self) -> usize {
        self.limit as usize
    }
}

// Only active effects have a row. Keep its address and the corresponding
// budget transformation in a single lookup.
#[derive(Clone, Copy)]
pub(super) struct Vertex {
    pub(super) potential: Potential,
    pub(super) row: Option<ActiveRow>,
}

pub(super) struct Schedule {
    pub(super) scale: Scale,
    pub(super) budget: Budget,
    pub(super) vertices: Vec<Vertex>,
    pub(super) strips: Vec<Strip>,
}

struct BudgetSchedule {
    budget: Budget,
    phase: Vec<i32>,
    offset: Vec<i32>,
    root_budget: usize,
}

/// An edge from layer `t` of the parent reads layer `t - delay` of the child. `cost` is
/// `EdgeCost::layers`, which can be negative for a refund.
fn delay(parent_offset: i32, cost: i32, child_offset: i32) -> i32 {
    parent_offset + cost - child_offset
}

impl BudgetSchedule {
    fn potential(&self, NodeId(i): NodeId) -> Potential {
        Potential {
            phase: self.phase[i],
            offset: self.offset[i],
        }
    }

    fn active(hi: &[i32]) -> Vec<(NodeId, u32)> {
        let mut active = Vec::new();
        for (i, &ceiling) in hi.iter().enumerate() {
            // The limit of a node without a row is negative.
            if let Ok(limit) = u32::try_from(ceiling) {
                active.push((NodeId(i), limit));
            }
        }
        // Break ties by discovery ID so equal budgets have a unique layout.
        active.sort_unstable_by_key(|&(node, limit)| (Reverse(limit), node));
        active
    }

    fn vertices(&self, active: &[(NodeId, u32)]) -> Option<Vec<Vertex>> {
        let mut vertices = Vec::with_capacity(self.phase.len());
        for i in 0..self.phase.len() {
            vertices.push(Vertex {
                potential: self.potential(NodeId(i)),
                row: None,
            });
        }
        for (j, &(node, limit)) in active.iter().enumerate() {
            vertices[node.0].row = Some(ActiveRow {
                id: RowId(u32::try_from(j).ok()?),
                limit,
            });
        }
        Some(vertices)
    }

    fn limits(&self, costs: &EdgeCosts) -> Vec<i32> {
        let budget = self.budget;
        let offset = &self.offset;
        let phase = &self.phase;
        let h = self.root_budget;
        let mut hi = vec![-1; costs.node_count()];
        let mut heap = std::collections::BinaryHeap::new();
        hi[0] = h as i32;
        heap.push((hi[0], NodeId(0)));
        // Largest effective budget reachable at each projected effect. Each
        // reduced cost is positive, so the first maximal pop is definitive.
        while let Some((t, NodeId(i))) = heap.pop() {
            if t != hi[i] || t < offset[i] + budget.min_live_cost(phase[i]) {
                continue;
            }
            for e in costs.of(NodeId(i)) {
                let child = e.child as usize;
                let y = t - offset[i] - e.layers;
                let next = y + offset[child];
                if y >= 0 && next > hi[child] {
                    debug_assert!(next < t);
                    hi[child] = next;
                    heap.push((next, NodeId(child)));
                }
            }
        }
        hi
    }
}

// Row numbers, time coordinates and reachability limits belong to a
// single build. Arc packing borrows them together.
struct RowIndex<'a> {
    graph: &'a Graph,
    budget_schedule: BudgetSchedule,
    hi: Vec<i32>,
    /// The node and the limit of each `FillRow`.
    filled: Vec<(NodeId, u32)>,
    /// Indexed by `RowId`.
    by_id: Vec<FillRow>,
    vertices: Vec<Vertex>,
}

enum Packed {
    Inactive,
    Active(Arc),
}

impl RowIndex<'_> {
    fn pack(&self, NodeId(i): NodeId, e: &Edge) -> Option<Packed> {
        let NodeId(child) = e.child;
        let budget_schedule = &self.budget_schedule;
        let Potential { phase, offset } = budget_schedule.potential(NodeId(i));
        let after = budget_schedule.potential(e.child);
        let budget = budget_schedule.budget;
        let cost = budget.cost(e.cp, e.dur, phase - after.phase);
        let start = offset + cost.max(budget.min_live_cost(phase));
        if start > self.hi[i] {
            return Some(Packed::Inactive);
        }
        let delay = delay(offset, cost, after.offset);
        if self.hi[i] - delay > self.hi[child] {
            return None;
        }
        // Every budget layer rereads these fields. A grid that cannot
        // be represented must be declined intact.
        Some(Packed::Active(Arc {
            start: u16::try_from(start).ok()?,
            delay: NonZeroU16::new(u16::try_from(delay).ok()?)?,
            child: self.by_id[usize::from(self.vertices[child].row?.id)],
            added: Added {
                gain: u16::try_from(budget.demand(e.progress)).ok()?,
                quality: u16::try_from(e.quality).ok()?,
            },
        }))
    }

    fn singles(&self, node: NodeId, edges: &[Edge]) -> Option<Vec<Arc>> {
        let mut arcs = Vec::new();
        for e in edges {
            if let Packed::Active(arc) = self.pack(node, e)? {
                arcs.push(arc);
            }
        }
        // Group the smaller, packed arcs after removing inactive edges.
        arcs.sort_unstable_by_key(|e| e.child);
        let kept = skyline::remove_covered(&mut arcs, ());
        arcs.truncate(kept);
        arcs.sort_unstable_by_key(|e| e.start);
        Some(arcs)
    }

    fn pairs(&self, node: NodeId, edges: &[[Edge; 2]]) -> Option<Vec<[Arc; 2]>> {
        let mut either: Vec<[Arc; 2]> = Vec::new();
        for [normal, poor] in edges {
            if let (Packed::Active(normal), Packed::Active(poor)) =
                (self.pack(node, normal)?, self.pack(node, poor)?)
            {
                // The outcomes have the same cost, and `Budget::phase` reads only effects.
                debug_assert_eq!(normal.start, poor.start);
                insert_pair(&mut either, [normal, poor]);
            }
        }
        either.sort_unstable_by_key(|[normal, _]| normal.start);
        Some(either)
    }

    fn row(&self, node: NodeId, limit: u32) -> Option<Row> {
        let NodeId(i) = node;
        let edges = &self.graph.edges[i];
        let arcs = self.singles(node, &edges.single)?;
        let either = self.pairs(node, &edges.either)?;
        Some(Row {
            limit,
            group: Group::new(
                self.graph.nodes.by_id()[i].effects,
                self.budget_schedule.potential(node),
            ),
            arcs: Moves {
                single: arcs,
                either,
            },
        })
    }

    fn rows(&self) -> Option<Vec<Row>> {
        self.filled
            .par_iter()
            .map(|&(node, limit)| self.row(node, limit))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::tests::settings;
    use raphael_sim::{Action, Combo};

    #[test]
    fn active_rows_reorder_nodes_and_keep_discovery_order_at_ties() {
        let active = BudgetSchedule::active(&[10, -1, 5, 9, 5]);
        assert_eq!(
            active,
            [
                (NodeId(0), 10),
                (NodeId(3), 9),
                (NodeId(2), 5),
                (NodeId(4), 5)
            ]
        );
    }

    #[test]
    fn packing_keeps_rows_on_both_sides_of_the_u16_boundary_distinct() {
        let last = usize::from(u16::MAX);
        let nodes: Vec<_> = (0..=last + 1).map(|i| (NodeId(i), 0)).collect();
        let sim = settings(&[]).simulator_settings;
        let grid = Grid {
            cp_step: 1,
            progress_scale: policy::WIDTHS[0],
        };
        let schedule = BudgetSchedule {
            budget: Budget::new(&sim, grid, Specialists::Exact),
            phase: vec![0; nodes.len()],
            offset: vec![0; nodes.len()],
            root_budget: 0,
        };
        let id = |vertices: &[Vertex], i: usize| vertices[i].row.map(|row| row.id);
        let vertices = schedule.vertices(&nodes[..=last]).unwrap();
        assert_eq!(id(&vertices, last), Some(RowId(u32::from(u16::MAX))));
        assert_eq!(id(&vertices, last + 1), None);
        let vertices = schedule.vertices(&nodes).unwrap();
        assert_eq!(id(&vertices, 0), Some(RowId(0)));
        assert_eq!(id(&vertices, last + 1).map(usize::from), Some(last + 1));
    }

    #[test]
    fn a_sufficient_offset_is_one_with_a_positive_delay() {
        for layers in -3..=4 {
            let costs = EdgeCosts {
                costs: vec![EdgeCost { child: 1, layers }],
                origins: vec![0, 1, 1],
            };
            for parent in 0..6 {
                for child in 0..6 {
                    let required = costs.required_offset(&[parent, child], 0);
                    assert!(required >= parent && delay(required, layers, child) > 0);
                    assert_eq!(required == parent, delay(parent, layers, child) > 0);
                }
            }
        }
    }

    #[test]
    fn limits_and_packing_agree_on_the_first_layer_with_an_edge() {
        // A repair makes durability cheap enough for a refund to have a negative cost.
        let settings = CheckedSettings::new(settings(&[Action::MasterMend])).unwrap();
        let stop = AtomicFlag::new();
        let graph =
            Graph::compile(settings, &stop, Specialists::Exact, policy::GRAPH_LIMIT).unwrap();
        for cp_step in policy::QUANTA {
            let grid = Grid {
                cp_step,
                progress_scale: policy::WIDTHS[0],
            };
            let budget = Budget::new(&settings.simulator_settings, grid, Specialists::Exact);
            for phase in [[0, 0], [0, 1], [1, 0]] {
                for (cp, dur) in [(-20, 1), (0, 1), (0, 4), (7, 2), (18, 0), (24, 4)] {
                    let edge = Edge {
                        child: NodeId(1),
                        cp,
                        dur,
                        ..Edge::default()
                    };
                    let layers = budget.cost(cp, dur, phase[0] - phase[1]);
                    let costs = EdgeCosts {
                        costs: vec![EdgeCost { child: 1, layers }],
                        origins: vec![0, 1, 1],
                    };
                    assert_eq!(layers < 0, cp < 0);
                    for child_offset in [0, 3] {
                        let offset =
                            vec![costs.required_offset(&[0, child_offset], 0), child_offset];
                        let start = offset[0] + layers.max(budget.min_live_cost(phase[0]));
                        for root in start - 1..start + 3 {
                            let budget_schedule = BudgetSchedule {
                                budget,
                                phase: phase.to_vec(),
                                offset: offset.clone(),
                                root_budget: root as usize,
                            };
                            let hi = budget_schedule.limits(&costs);
                            let filled = BudgetSchedule::active(&hi);
                            let index = RowIndex {
                                graph: &graph,
                                vertices: budget_schedule.vertices(&filled).unwrap(),
                                by_id: (0..filled.len() as u32).map(FillRow).collect(),
                                budget_schedule,
                                hi,
                                filled,
                            };
                            match index.pack(NodeId(0), &edge).unwrap() {
                                Packed::Inactive => {
                                    assert!(root < start);
                                    assert_eq!(index.hi, [root, -1]);
                                }
                                Packed::Active(arc) => {
                                    assert_eq!(i32::from(arc.start), start);
                                    assert_eq!(index.hi, [root, root - i32::from(arc.delay.get())]);
                                    assert!(arc.start >= arc.delay.get() && index.hi[1] >= 0);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_group_ignores_only_effects_on_quality() {
        let effects = Effects::new();
        let potential = Potential {
            phase: 0,
            offset: 0,
        };
        let same = |other| Group::new(effects, potential) == Group::new(other, potential);
        assert!(same(effects.with_inner_quiet(5)));
        assert!(same(effects.with_innovation(3)));
        assert!(same(effects.with_great_strides(2)));
        assert!(!same(effects.with_veneration(3)));
        assert!(!same(effects.with_waste_not(3)));
        assert!(!same(effects.with_heart_and_soul_active(true)));
        assert!(!same(effects.with_combo(Combo::SynthesisBegin)));
    }
}
