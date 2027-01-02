//! The cells that a table needs. Each stage from the graph to the plan fixes one part of a move, so a
//! solver that tries several values of a later part does the earlier work once.
use crate::{
    AtomicFlag, BuildError, Complete, Cost, Encoding, NoWalk, Node, Plan, Refusal, Scope,
    buffers::{highest_costs, long_reads},
    fill::{MoveList, Moves, TASK_CELLS},
    graph::{EdgeId, KnownNode, NODES_PER_TASK, NodeId, Outcomes, Parts},
    layout::{Layout, Strip},
    memory::{Buffer, MemoryBudget, OutOfMemory},
    most_cover::{self, Merged, Reach},
    packed_moves::{Packing, possible_moves, without_beaten},
    plan::FirstWrite,
    rows::{Place, Rows},
    schedule::{Layers, NodeLayers, Schedule, layers_to_read},
};
use rayon::prelude::*;
use std::{iter::repeat_n, num::NonZeroUsize, sync::Arc};

/// Whether a walk can end with a move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Allowed,
    Forbidden,
}

/// How much of the demand a move covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cover {
    pub(crate) demand: i32,
    pub(crate) end: End,
}

impl Cover {
    pub fn new(demand: i32, end: End) -> Self {
        Self { demand, end }
    }
}

/// The limits for work that is thrown away again. This does not limit the table.
pub struct Scratch<'a> {
    /// Work that needs more returns `Refusal::TooLarge`. It returns `Refusal::OutOfMemory` if the
    /// `MemoryBudget` has less, or if an allocation fails.
    pub bytes: usize,
    pub stop: &'a AtomicFlag,
}

impl Scratch<'_> {
    pub(crate) fn run<T>(
        &self,
        memory: &MemoryBudget,
        work: impl FnOnce(&MemoryBudget) -> Result<T, BuildError>,
    ) -> Result<T, BuildError> {
        let part = memory.part(self.bytes);
        work(&part).map_err(|error| match error {
            BuildError::Refused(Refusal::OutOfMemory) if part.has_refused() => {
                Refusal::TooLarge.into()
            }
            error => error,
        })
    }
}

impl<N: Node, E: Send + Sync> Schedule<N, E> {
    pub fn layout(
        &self,
        demand: u16,
        scratch: &Scratch<'_>,
        limits: Arc<Buffer<(Cost, Cover)>>,
    ) -> Result<Shape<N, E>, BuildError> {
        debug_assert_eq!(limits.len(), self.graph.parts.edges.len());
        let memory = self.memory();
        let owners = memory.collect((0..self.graph.parts.nodes.len() as u32).map(NodeId))?;
        let nodes = &self.graph.parts.node_map;
        let rows = |order: &[NodeId]| {
            let order = order.iter().copied();
            Rows::new(memory, nodes, &owners, &self.node_layers, order)
        };
        let rows = match self.scope {
            Scope::FromRoot(_) => rows(&self.fill_order(&limits)?)?,
            Scope::Everything(_) => rows(&self.order)?,
        };
        let packing = Packing {
            graph: self.graph.clone(),
            rows: Arc::new(rows),
            limits,
            demand,
        };
        let layout = match (self.scope, self.complete) {
            (Scope::Everything(_), _) | (_, Complete::Whenever) => packing.rows.layout(
                memory,
                repeat_n(Strip::up_to(demand.into()), self.layers.count),
            )?,
            (Scope::FromRoot(_), _) => {
                let strips =
                    scratch.run(memory, |memory| self.strips(&packing, memory, scratch.stop))?;
                packing.rows.layout(memory, strips.into_iter())?
            }
        };
        Ok(Shape {
            packing,
            layout: Arc::new(layout),
            scope: self.scope,
            complete: self.complete,
            layers: self.layers,
            owners,
            shared_moves: None,
        })
    }

    /// The nodes in the scope, in the order in which their rows are filled. Put the rows that expensive
    /// moves read first.
    fn fill_order(&self, limits: &[(Cost, Cover)]) -> Result<Buffer<NodeId>, OutOfMemory> {
        let memory = self.memory();
        let layers = |NodeId(node): NodeId| self.node_layers[node as usize];
        let costs = |node: usize| {
            let node = NodeId(node as u32);
            let moves = layers(node).map(|from| {
                let moves = possible_moves(&self.graph, limits, node, from);
                let outcomes = moves.flat_map(Outcomes::as_slice);
                outcomes.map(move |&(to, EdgeId(edge))| {
                    let child = layers(to).expect("a possible move stays in the scope");
                    (to.0, limits[edge as usize].0.layers_between(from, child))
                })
            });
            moves.into_iter().flatten()
        };
        let count = self.node_layers.len();
        // The costs of all nodes, those of the nodes in the scope, and the copy that `long_reads` sorts.
        let _counted = memory.reserve(3 * count * size_of::<u16>())?;
        let highest = highest_costs(count, costs);
        let in_scope = self.order.iter().filter(|&&node| layers(node).is_some());
        let mut reads = Vec::with_capacity(count);
        reads.extend((in_scope.clone()).map(|&NodeId(node)| highest[node as usize]));
        let is_long = long_reads(&reads);
        let mut order = memory.buffer(reads.len())?;
        for long in [true, false] {
            let nodes = (in_scope.clone().enumerate()).filter(|&(row, _)| is_long(row) == long);
            nodes.for_each(|(_, &node)| order.push(node));
        }
        Ok(order)
    }

    /// The demands of each layer that a walk from the root needs.
    fn strips(
        &self,
        packing: &Packing<N, E>,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Vec<Strip>, BuildError> {
        let nodes = &packing.rows.nodes;
        // Only the root reaches the last layer, so storage order puts it first as `Merged` requires.
        let rows = &packing.rows.stored;
        let counts = nodes.par_iter().with_min_len(NODES_PER_TASK);
        let counts = counts.map(|&node| packing.move_count_of(node));
        let groups = rows.iter().map(|&row| {
            let NodeId(node) = nodes[row as usize];
            let group = self.reach_groups[node as usize];
            (most_cover::RowId(row as usize), group)
        });
        let moves_of = |most_cover::RowId(row)| {
            let node = nodes[row];
            let layers = packing.rows.row_layers(node);
            let moves = possible_moves(&packing.graph, &packing.limits, node, layers);
            let outcomes = moves.flat_map(Outcomes::as_slice);
            outcomes.map(move |&outcome| {
                let packed = packing.pack(layers, outcome, |_| ());
                most_cover::Move {
                    child: most_cover::RowId(packed.child.row() as usize),
                    cover: packed.cover,
                    cost: packed.cost,
                    needs: packed.needs,
                }
            })
        };
        let merged = Merged::new(memory, groups, counts.sum(), moves_of)?;
        let reach = Reach::new(&merged, self.layers.count - 1, memory, stop)?;
        let strips = reach.strips(packing.demand.into());
        strips.ok_or(BuildError::NoWalk(NoWalk(())))
    }
}

/// Everything about a table except what its moves are worth.
pub struct Shape<N, E> {
    packing: Packing<N, E>,
    scope: Scope,
    complete: Complete,
    layers: Layers,
    /// The cells of a table in which no layers share cells.
    layout: Arc<Layout>,
    /// The node whose row each node reads.
    owners: Buffer<NodeId>,
    /// The moves with `MoveStorage::SharedShape`.
    shared_moves: Option<Arc<MoveList<()>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveStorage {
    /// Each plan has its own finished moves, without the beaten ones.
    Own,
    /// The plans of a shape share all moves, and each plan has only its weights. This keeps the
    /// beaten moves, because other weights can beat other moves. `Growing::best_walk` can then return
    /// another walk with the same score.
    SharedShape,
}

impl<N: Node, E: Send + Sync> Shape<N, E> {
    /// Changes only the speed and the memory.
    pub fn move_storage(self, storage: MoveStorage) -> Result<Self, OutOfMemory> {
        let shared_moves = match storage {
            MoveStorage::Own => None,
            MoveStorage::SharedShape => Some(self.packing.move_list()?),
        };
        Ok(Self {
            shared_moves,
            ..self
        })
    }

    /// The memory of this shape, without `cost_and_cover_bytes`. With `MoveStorage::SharedShape`, this
    /// has the moves of all its tables.
    pub fn bytes(&self) -> usize {
        let moves = self.shared_moves.as_ref().map_or(0, |moves| moves.bytes());
        self.owners.bytes() + self.packing.rows.bytes() + self.layout.bytes() + moves
    }

    /// The memory of the costs and the covers. All shapes that `stand_in` makes from the same
    /// shape share it, so a solver that adds up several shapes counts it once.
    pub fn cost_and_cover_bytes(&self) -> usize {
        self.packing.limits.bytes()
    }

    /// Where the tables have a node, or `None` if no walk in the scope reaches it. The place is valid
    /// for every table of this shape, so a search can find it once and then read many tables.
    pub fn place(&self, node: KnownNode) -> Option<Place> {
        self.packing.rows.place(self.packing.rows.node_map.id(node))
    }

    /// The memory of only the cells of a table with `Plan::share_budgets(amounts)`. A solver can use this
    /// to refuse a table before `earns`.
    pub fn cell_bytes<C: Encoding>(&self, amounts: NonZeroUsize) -> Result<usize, OutOfMemory> {
        let memory = &self.packing.graph.parts.memory;
        let layout = self.layout.share(memory, amounts)?;
        let cells = layout.group_cells().fold(0, usize::saturating_add);
        Ok(cells.saturating_mul(size_of::<C::Cell>()))
    }

    /// At least the cell updates that fill a table up to `budget`. This includes the moves that `earns`
    /// drops with `MoveStorage::Own`.
    pub fn update_count(&self, budget: u16) -> u64 {
        let filled = self.layers.up_to(budget).min(self.layers.count);
        let packing = &self.packing;
        let rows = packing.rows.nodes.iter().zip(&packing.rows.last);
        let rows = rows.map(|(&node, &last)| (last, packing.move_count_of(node)));
        self.layout.updates(filled, rows)
    }

    /// The most cells that a table has for one amount of budget. A solver uses this to decide how many
    /// tables it wants.
    pub fn cells_per_budget(&self) -> usize {
        let cells = self.layout.group_cells().max();
        cells.expect("a table has a layer")
    }

    /// Drop the row of each node `s` and read the row of `stand_in(s)` instead. `stand_in(s)` must
    /// be worth at least as much as `s` with the weights of `earns`, or the bounds are too low. A
    /// debug build checks this in `earns`. A node keeps its row if the graph does not have its
    /// stand-in, or if the stand-in has another offset in the fill order.
    ///
    /// # Panics
    ///
    /// Panics if a stand-in has another node as its own stand-in. Panics with `from_root`,
    /// because a stand-in can cover more than its node and then need other demands.
    pub fn stand_in(&self, stand_in: impl Fn(&N) -> N) -> Result<Self, OutOfMemory> {
        let has_all_demands = matches!(self.scope, Scope::Everything(_));
        assert!(
            has_all_demands,
            "a stand-in needs a recurrence over `all` nodes"
        );
        let packing = &self.packing;
        let shift = |node| packing.rows.place(node).map(|place| place.layers.shift);
        let find = |node: NodeId| {
            let stand_in = packing
                .graph
                .find(&stand_in(&packing.graph.parts.nodes[node.0 as usize]));
            let stand_in = stand_in.map(|stand_in| {
                let NodeId(stand_in) = packing.graph.parts.node_map.id(stand_in);
                self.owners[stand_in as usize]
            });
            // All nodes that share a row have the same shift.
            let stand_in = stand_in.filter(|&stand_in| shift(stand_in) == shift(node));
            stand_in.unwrap_or(node)
        };
        let memory = &packing.graph.parts.memory;
        let owners = memory.collect(self.owners.iter().map(|&owner| find(owner)))?;
        for &NodeId(owner) in &owners {
            let is_last = owners[owner as usize] == NodeId(owner);
            assert!(is_last, "a stand-in has another node as its own stand-in");
        }
        // After a refund, a node can have more budget than its stand-in had before, and then the nodes
        // after the stand-in need more layers too.
        let layers = packing.rows.places.iter().map(|place| {
            let place = place.expect("a recurrence over `all` nodes has every node");
            place.layers
        });
        let shifts = memory.collect(layers.clone().map(|layers| layers.shift.into()))?;
        let starts = layers.map(|layers| layers.last.into());
        let cost = |EdgeId(edge)| packing.limits[edge as usize].0;
        let node_layers = layers_to_read(&packing.graph, cost, &shifts, &owners, starts)?;
        self.with_owners(owners, &node_layers)
    }

    /// The same shape, but each node reads the row of its owner.
    fn with_owners(
        &self,
        owners: Buffer<NodeId>,
        node_layers: &[Option<NodeLayers>],
    ) -> Result<Self, OutOfMemory> {
        let packing = &self.packing;
        let Parts {
            node_map, memory, ..
        } = &*packing.graph.parts;
        let order = packing.rows.nodes.iter().copied();
        let rows = Rows::new(memory, node_map, &owners, node_layers, order)?;
        let strips = self.layout.layers.iter().map(|layer| layer.needed);
        let shape = Self {
            layout: Arc::new(rows.layout(memory, strips)?),
            packing: Packing {
                graph: packing.graph.clone(),
                rows: Arc::new(rows),
                limits: Arc::clone(&packing.limits),
                demand: packing.demand,
            },
            scope: self.scope,
            complete: self.complete,
            layers: self.layers,
            owners,
            shared_moves: None,
        };
        match self.shared_moves {
            Some(_) => shape.move_storage(MoveStorage::SharedShape),
            None => Ok(shape),
        }
    }

    /// Fix what the moves are worth and how a cell stores it. The plan does not need the graph.
    ///
    /// This drops beaten moves. The others keep the order of the graph, and the first one of equal
    /// moves stays. `Growing::best_walk` depends on this order.
    pub fn earns<C: Encoding>(
        &self,
        cells: C,
        score: impl Fn(&E) -> C::Score + Sync,
    ) -> Result<Plan<N, C>, BuildError> {
        let packing = &self.packing;
        let Parts { edges, memory, .. } = &*packing.graph.parts;
        let weights = memory.collect(edges.iter().map(|edge| cells.weight(score(edge))))?;
        let weight = |EdgeId(edge)| weights[edge as usize];
        let moves_of = |node| packing.moves_of(node, packing.rows.row_layers(node), weight);
        if cfg!(debug_assertions) {
            let nodes = (0..).map(NodeId).zip(&self.owners);
            let in_scope = nodes.filter_map(|(node, &owner)| {
                let place = packing.rows.place(node)?;
                Some((node, owner, place.layers))
            });
            for (node, owner, layers) in in_scope {
                let better = moves_of(owner);
                for m in packing.moves_of(node, layers, weight) {
                    let is_beaten = better
                        .iter()
                        .any(|other| other.beats(&m, self.complete, cells));
                    assert!(is_beaten, "a stand-in is worse than its node");
                }
            }
        }
        let possible = (packing.rows.nodes.iter())
            .flat_map(|&node| {
                possible_moves(
                    &packing.graph,
                    &packing.limits,
                    node,
                    packing.rows.row_layers(node),
                )
            })
            .flat_map(Outcomes::as_slice)
            .map(|&(_, edge)| weight(edge));
        // Every move costs at least one layer. The weights of all edges are next to each other, so check
        // those first.
        let most_moves = self.layers.count - 1;
        if !cells.has_headroom(most_moves, weights.iter().copied())
            && !cells.has_headroom(most_moves, possible)
        {
            return Err(Refusal::NoHeadroom.into());
        }
        let moves = match &self.shared_moves {
            Some(list) => Moves::shared(memory, list, weight)?,
            None => {
                let moves = |node| without_beaten(&moves_of(node), self.complete, cells);
                Moves::Own(packing.list_moves(moves)?)
            }
        };
        Ok(Plan {
            cells,
            complete: self.complete,
            moves: Arc::new(moves),
            rows: Arc::clone(&packing.rows),
            layers: self.layers,
            layout: Arc::clone(&self.layout),
            most_demand: packing.demand.into(),
            window: Arc::default(),
            task_cells: TASK_CELLS,
            first_write: FirstWrite::DEFAULT,
            memory: memory.clone(),
        })
    }
}
