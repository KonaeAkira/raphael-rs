//! Nodes, and the moves between them, in the solver's own types.
pub(crate) mod builder;
pub(crate) mod merge_equal;

use crate::{
    AtomicFlag, BuildError, GraphBuilder,
    memory::{Buffer, Counted, CountedMap, MemoryBudget, OutOfMemory},
};
use builder::check_stop;
use std::{
    hash::Hash,
    mem,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

/// Anything that can be a key.
pub trait Node: Copy + Eq + Hash + Send + Sync {}
impl<T: Copy + Eq + Hash + Send + Sync> Node for T {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeId(pub(crate) u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EdgeId(pub(crate) u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcomes<T> {
    Single(T),
    /// The move has the worse value of the two.
    Worst([T; 2]),
}

impl<T> Outcomes<T> {
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Outcomes<U> {
        match self {
            Self::Single(outcome) => Outcomes::Single(f(outcome)),
            Self::Worst(pair) => Outcomes::Worst(pair.map(f)),
        }
    }

    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Self::Single(outcome) => std::slice::from_ref(outcome),
            Self::Worst(pair) => pair,
        }
    }
}

/// A different number for each call. Debug builds use it to check that an index is from the right
/// graph or shape.
pub(crate) fn unique_number() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Where the nodes of a graph are. The graph and all of its tables share one map, which stays until
/// the last of them is dropped.
pub struct NodeMap<N> {
    ids: CountedMap<N, NodeId>,
    /// A different number for every graph.
    graph: u32,
}

impl<N: Node> NodeMap<N> {
    /// `nodes` must have the number of its nodes.
    fn collect(
        memory: &MemoryBudget,
        nodes: impl ExactSizeIterator<Item = (N, NodeId)>,
    ) -> Result<Self, OutOfMemory> {
        let mut ids = memory.map(nodes.len())?;
        for (node, id) in nodes {
            ids.insert(node, id)?;
        }
        Ok(Self {
            ids,
            graph: unique_number(),
        })
    }

    /// `None` if the graph does not have the node. This hashes the node.
    pub fn find(&self, node: &N) -> Option<KnownNode> {
        let id = *self.ids.get(node)?;
        let graph = self.graph;
        Some(KnownNode { id, graph })
    }

    /// At least the memory of the map, without what the nodes allocate.
    pub fn bytes(&self) -> usize {
        self.ids.bytes()
    }

    pub(crate) fn id(&self, node: KnownNode) -> NodeId {
        debug_assert_eq!(node.graph, self.graph, "the node is from another graph");
        node.id
    }
}

/// A node that a graph has. `Shape::place` and `Table::place` turn it into a `Place` without hashing. In
/// a debug build, they check that the node is from their graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KnownNode {
    id: NodeId,
    /// See `NodeMap::graph`.
    graph: u32,
}

/// The moves that `Graph::explore` collects for one node.
pub struct Moves<N, E>(Vec<Outcomes<(N, E)>>);

impl<N: Node, E: PartialEq> Moves<N, E> {
    pub fn to(&mut self, node: N, edge: E) {
        self.push(Outcomes::Single((node, edge)));
    }

    pub fn worst_of(&mut self, outcomes: [(N, E); 2]) {
        self.push(Outcomes::Worst(outcomes));
    }

    fn push(&mut self, m: Outcomes<(N, E)>) {
        if !self.0.contains(&m) {
            self.0.push(m);
        }
    }
}

/// What a table has a bound for: a node, the budget that is left and the demand that is left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position<N> {
    pub node: N,
    pub budget: i32,
    pub demand: i32,
}

/// The moves of a walk, from the first one to the last one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Walk {
    edges: Vec<EdgeId>,
    /// See `NodeMap::graph`.
    graph: u32,
}

impl Walk {
    pub(crate) fn new<N>(edges: Vec<EdgeId>, node_map: &NodeMap<N>) -> Self {
        let graph = node_map.graph;
        Self { edges, graph }
    }

    /// `graph` must be the one that the walk is from. A debug build checks this.
    pub fn edges<'a, N: Node, E>(&self, graph: &'a Graph<N, E>) -> impl Iterator<Item = &'a E> {
        let is_same = self.graph == graph.parts.node_map.graph;
        debug_assert!(is_same, "the walk is from another graph");
        self.edges.iter().map(|&id| graph.edge(id))
    }
}

/// Every node that the root can reach. `E` is whatever the solver wants to know about a move. The
/// stages after this one read it with closures, so one graph can serve several tables.
///
/// The stages keep the graph. A clone shares its memory.
pub struct Graph<N, E> {
    pub(crate) parts: Arc<Parts<N, E>>,
}

pub(crate) struct Parts<N, E> {
    /// The root is the first one.
    pub nodes: Buffer<N>,
    pub node_map: Arc<NodeMap<N>>,
    pub edges: Buffer<E>,
    pub moves: NodeMoves,
    /// The graph and everything that is made from it use this memory.
    pub memory: MemoryBudget,
}

/// The moves of each node, one node after the other.
pub(crate) struct NodeMoves {
    /// The edges have the numbers from 0 in this order.
    all: Buffer<Outcomes<(NodeId, EdgeId)>>,
    /// Where the moves of each node end in `all`. The first entry is for the moves before the root.
    ends: Buffer<usize>,
}

impl NodeMoves {
    pub fn len(&self) -> usize {
        self.ends.len() - 1
    }

    pub fn of(&self, NodeId(node): NodeId) -> &[Outcomes<(NodeId, EdgeId)>] {
        let node = node as usize;
        &self.all[self.ends[node]..self.ends[node + 1]]
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &[Outcomes<(NodeId, EdgeId)>]> {
        self.ends.windows(2).map(|ends| &self.all[ends[0]..ends[1]])
    }

    /// The number of edges that the first `nodes` nodes have.
    pub fn edges_before(&self, nodes: usize) -> usize {
        let last = self.all[..self.ends[nodes]].last();
        let last = last.and_then(|outcomes| outcomes.as_slice().last());
        last.map_or(0, |&(_, EdgeId(edge))| edge as usize + 1)
    }

    /// The nodes in groups for parallel work.
    pub fn groups(&self) -> impl Iterator<Item = Range<usize>> + Clone + use<> {
        let nodes = self.len();
        let starts = (0..nodes).step_by(NODES_PER_TASK);
        starts.map(move |start| start..nodes.min(start + NODES_PER_TASK))
    }

    fn bytes(&self) -> usize {
        self.all.bytes() + self.ends.bytes()
    }
}

/// A task for the moves of nodes or rows works on this many of them. Starting a task for every node
/// would take longer than most of the work, and a small graph still has enough tasks for all threads.
pub(crate) const NODES_PER_TASK: usize = 1 << 8;

/// Split `items` into slices that end at `ends`.
pub(crate) fn split_at_ends<T>(
    mut items: &mut [T],
    ends: impl Iterator<Item = usize>,
) -> impl Iterator<Item = &mut [T]> {
    let mut start = 0;
    ends.map(move |end| {
        let (slice, rest) = mem::take(&mut items).split_at_mut(end - start);
        (items, start) = (rest, end);
        slice
    })
}

/// `read` for every edge, in the order of `EdgeId`.
pub(crate) fn read_edges<N: Node, E, T: Counted>(
    graph: &Graph<N, E>,
    read: impl Fn(&N, &E, &N) -> T,
) -> Result<Buffer<T>, OutOfMemory> {
    let mut all = graph.parts.memory.buffer(graph.parts.edges.len())?;
    for (from, moves) in graph.nodes() {
        for outcomes in moves {
            outcomes.map(|(to, edge)| all.push(read(from, edge, to)));
        }
    }
    Ok(all)
}

impl<N, E> Clone for Graph<N, E> {
    fn clone(&self) -> Self {
        Self {
            parts: Arc::clone(&self.parts),
        }
    }
}

impl<N: Node, E> Graph<N, E> {
    /// The graph keeps moves in the order `expand` adds them. For tied scores,
    /// [`best_walk`](crate::Growing::best_walk) prefers a single outcome to a pair,
    /// then takes the first move in graph order.
    ///
    /// If two moves of a node are equal, the graph has only the first one. `E` must have everything that
    /// the closures of the later stages read, because moves with equal edges get equal costs, covers
    /// and scores.
    ///
    /// The graph keeps a clone of `memory`. The later stages and the tables take their memory from it
    /// too.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError::Interrupted`] if `stop` is set before exploration or after any node.
    /// Cancellation takes priority over a limit reached in the same row.
    /// The graph is refused with [`Refusal::TooManyNodes`](crate::Refusal::TooManyNodes) on discovering
    /// more than `limit` nodes including the root, or [`Refusal::TooLarge`](crate::Refusal::TooLarge) if
    /// the node or edge count would exceed `u32::MAX`.
    pub fn explore(
        root: N,
        limit: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        mut expand: impl FnMut(N, &mut Moves<N, E>),
    ) -> Result<Self, BuildError>
    where
        E: Counted + PartialEq,
    {
        let mut graph = GraphBuilder::new(root, limit, memory, stop)?;
        let mut found = Moves(Vec::new());
        while let Some(&node) = graph.pending().first() {
            expand(node, &mut found);
            let result = graph.push_row(found.0.drain(..));
            check_stop(stop)?;
            result?;
        }
        Ok(graph.finish()?)
    }

    /// See `NodeMap::find`.
    pub fn find(&self, node: &N) -> Option<KnownNode> {
        self.parts.node_map.find(node)
    }

    pub fn node_map(&self) -> &NodeMap<N> {
        &self.parts.node_map
    }

    pub(crate) fn edge(&self, EdgeId(id): EdgeId) -> &E {
        &self.parts.edges[id as usize]
    }

    /// Every node with its moves, for a solver that computes something of its own from the graph.
    pub fn nodes(&self) -> impl Iterator<Item = (&N, impl Iterator<Item = Outcomes<(&N, &E)>>)> {
        self.nodes_as(&self.parts.nodes)
    }

    /// The same as `nodes`, but with a value in place of each node. `values` has them in the order of
    /// `nodes`.
    ///
    /// # Panics
    ///
    /// Panics if there is not one value for each node.
    pub fn nodes_as<'a, T>(
        &'a self,
        values: &'a [T],
    ) -> impl Iterator<Item = (&'a T, impl Iterator<Item = Outcomes<(&'a T, &'a E)>>)> {
        assert_eq!(values.len(), self.parts.nodes.len());
        values
            .iter()
            .zip(self.parts.moves.iter())
            .map(|(value, moves)| {
                let moves = moves.iter().map(|outcomes| {
                    outcomes.map(|(NodeId(to), edge)| (&values[to as usize], self.edge(edge)))
                });
                (value, moves)
            })
    }

    pub fn node_count(&self) -> usize {
        self.parts.nodes.len()
    }

    /// The memory of the graph, without the `NodeMap` and without what the nodes and the edges
    /// allocate.
    pub fn bytes(&self) -> usize {
        let Parts {
            nodes,
            node_map: _,
            edges,
            moves,
            memory: _,
        } = &*self.parts;
        nodes.bytes() + edges.bytes() + moves.bytes()
    }
}
