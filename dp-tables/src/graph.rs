//! Nodes, and the moves between them, in the solver's own types.
use crate::{
    AtomicFlag, BuildError, Refusal,
    memory::{Buffer, MemoryBudget, OutOfMemory, Reservation, map_bytes},
    stages::{split, split_by_children},
};
use rustc_hash::FxHashMap;
use std::{
    collections::hash_map::Entry,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

pub(crate) type Map<K, V> = FxHashMap<K, V>;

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
    ids: Map<N, NodeId>,
    /// A different number for every graph.
    graph: u32,
    /// The memory of `ids`.
    counted: Reservation,
}

impl<N: Node> NodeMap<N> {
    /// `nodes` must have the number of its nodes.
    fn collect(
        memory: &MemoryBudget,
        nodes: impl ExactSizeIterator<Item = (N, NodeId)>,
    ) -> Result<Arc<Self>, OutOfMemory> {
        let counted = memory.reserve(map_bytes::<N, NodeId>(nodes.len()))?;
        let mut ids = Map::default();
        ids.try_reserve(nodes.len())?;
        ids.extend(nodes);
        Ok(Arc::new(Self {
            ids,
            graph: unique_number(),
            counted,
        }))
    }

    /// `None` if the graph does not have the node. This hashes the node.
    pub fn find(&self, node: &N) -> Option<KnownNode> {
        let id = *self.ids.get(node)?;
        let graph = self.graph;
        Some(KnownNode { id, graph })
    }

    /// At least the memory of the map, without what the nodes allocate.
    pub fn bytes(&self) -> usize {
        self.counted.bytes()
    }

    /// The number of `node` in the graph.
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
    all: Buffer<Outcomes<(NodeId, EdgeId)>>,
    /// Where the moves of each node end in `all`. The first entry is for the moves before the root.
    ends: Buffer<usize>,
}

impl NodeMoves {
    /// The lists have memory for this many nodes and moves. They grow if there are more.
    fn new(memory: &MemoryBudget, nodes: usize, moves: usize) -> Result<Self, OutOfMemory> {
        let mut ends = memory.buffer(nodes + 1)?;
        ends.push(0);
        Ok(Self {
            all: memory.buffer(moves)?,
            ends,
        })
    }

    /// Add the moves of the next node.
    fn push(
        &mut self,
        mut moves: impl Iterator<Item = Outcomes<(NodeId, EdgeId)>>,
    ) -> Result<(), OutOfMemory> {
        moves.try_for_each(|outcomes| self.all.push_or_grow(outcomes))?;
        self.finish_node()
    }

    fn finish_node(&mut self) -> Result<(), OutOfMemory> {
        self.ends.push_or_grow(self.all.len())
    }

    /// The number of nodes.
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

    fn shrink_to_fit(&mut self) {
        self.all.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    fn bytes(&self) -> usize {
        self.all.bytes() + self.ends.bytes()
    }
}

// Later stages store the counts as u32 too, so the largest ID is u32::MAX - 1.
fn next_id(len: usize) -> Result<u32, Refusal> {
    match u32::try_from(len) {
        Ok(id) if id < u32::MAX => Ok(id),
        _ => Err(Refusal::TooLarge),
    }
}

/// The nodes in discovery order double as the queue of nodes left to expand.
struct GraphBuilder<N, E> {
    memory: MemoryBudget,
    nodes: Buffer<N>,
    node_map: NodeMap<N>,
    edges: Buffer<E>,
    moves: NodeMoves,
    // Consecutive outcomes often lead to the same node. Skip the second lookup.
    last: (N, NodeId),
    limit: usize,
}

impl<N: Node, E> GraphBuilder<N, E> {
    fn new(root: N, limit: usize, memory: &MemoryBudget) -> Result<Self, Refusal> {
        if limit == 0 {
            return Err(Refusal::TooManyNodes);
        }
        let first = (root, NodeId(0));
        let node_map = NodeMap {
            ids: Map::from_iter([first]),
            graph: unique_number(),
            counted: memory.reserve(map_bytes::<N, NodeId>(1))?,
        };
        Ok(Self {
            memory: memory.clone(),
            nodes: memory.collect([root].into_iter())?,
            node_map,
            edges: memory.buffer(0)?,
            moves: NodeMoves::new(memory, 0, 0)?,
            last: first,
            limit,
        })
    }

    fn pending(&self) -> &[N] {
        &self.nodes[self.moves.len()..]
    }

    #[inline]
    fn add_edge(&mut self, (to, edge): (N, E)) -> Result<(NodeId, EdgeId), Refusal> {
        if self.last.0 != to {
            let ids = &self.node_map.ids;
            if ids.len() == ids.capacity() && !ids.contains_key(&to) {
                self.grow_node_map()?;
            }
            let id = match self.node_map.ids.entry(to) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    if self.nodes.len() >= self.limit {
                        return Err(Refusal::TooManyNodes);
                    }
                    let id = NodeId(next_id(self.nodes.len())?);
                    self.nodes.push_or_grow(to)?;
                    entry.insert(id);
                    id
                }
            };
            self.last = (to, id);
        }
        let id = EdgeId(next_id(self.edges.len())?);
        self.edges.push_or_grow(edge)?;
        Ok((self.last.1, id))
    }

    #[cold]
    fn grow_node_map(&mut self) -> Result<(), OutOfMemory> {
        let NodeMap { ids, counted, .. } = &mut self.node_map;
        // The map moves its entries to a new allocation and then frees the old one.
        let larger = (self.memory).reserve(map_bytes::<N, NodeId>(ids.capacity() + 1))?;
        ids.try_reserve(ids.capacity() + 1 - ids.len())?;
        *counted = larger;
        Ok(())
    }

    fn push_row(&mut self, row: impl Iterator<Item = Outcomes<(N, E)>>) -> Result<(), Refusal> {
        for outcomes in row {
            let numbered = match outcomes {
                Outcomes::Single(a) => Outcomes::Single(self.add_edge(a)?),
                Outcomes::Worst([a, b]) => Outcomes::Worst([self.add_edge(a)?, self.add_edge(b)?]),
            };
            self.moves.all.push_or_grow(numbered)?;
        }
        Ok(self.moves.finish_node()?)
    }

    fn finish(mut self) -> Graph<N, E> {
        self.nodes.shrink_to_fit();
        self.edges.shrink_to_fit();
        self.moves.shrink_to_fit();
        let parts = Parts {
            nodes: self.nodes,
            node_map: Arc::new(self.node_map),
            edges: self.edges,
            moves: self.moves,
            memory: self.memory,
        };
        Graph {
            parts: Arc::new(parts),
        }
    }
}

fn check_stop(stop: &AtomicFlag) -> Result<(), BuildError> {
    if stop.is_set() {
        return Err(BuildError::Interrupted);
    }
    Ok(())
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
    /// too. It does not count what a node or an edge allocates.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError::Interrupted`] if `stop` is set before exploration or after any node.
    /// Cancellation takes priority over a limit reached in the same row.
    /// The graph is refused with [`Refusal::TooManyNodes`] on discovering more than `limit` nodes
    /// including the root, or [`Refusal::TooLarge`] if the node or edge count would exceed `u32::MAX`.
    pub fn explore(
        root: N,
        limit: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        mut expand: impl FnMut(N, &mut Moves<N, E>),
    ) -> Result<Self, BuildError>
    where
        E: PartialEq,
    {
        check_stop(stop)?;
        let mut graph = GraphBuilder::new(root, limit, memory)?;
        let mut found = Moves(Vec::new());
        while let Some(&node) = graph.pending().first() {
            expand(node, &mut found);
            let result = graph.push_row(found.0.drain(..));
            check_stop(stop)?;
            result?;
        }
        Ok(graph.finish())
    }

    /// Expand one level at a time, calling `expand` in parallel. Then call `append` serially in
    /// discovery order. It may store extra data and must return distinct moves for each node.
    /// [`best_walk`](crate::Growing::best_walk) breaks ties as in [`Self::explore`].
    ///
    /// # Errors
    ///
    /// The same limits and errors apply as in [`Self::explore`]. The graph checks `stop` before
    /// exploration, after expanding each level and after each appended row, including the last.
    /// An error leaves any changes the callbacks made to external storage in place.
    pub fn explore_levels<R: Send, I: Iterator<Item = Outcomes<(N, E)>>>(
        root: N,
        limit: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        expand: impl Fn(N) -> R + Sync,
        mut append: impl FnMut(R) -> I,
    ) -> Result<Self, BuildError> {
        use rayon::prelude::*;
        check_stop(stop)?;
        let mut graph = GraphBuilder::new(root, limit, memory)?;
        while !graph.pending().is_empty() {
            let mut level = memory.buffer(graph.pending().len())?;
            level.par_extend(graph.pending().par_iter().map(|&node| expand(node)));
            check_stop(stop)?;
            for row in level.drain(..) {
                let result = graph.push_row(append(row));
                check_stop(stop)?;
                result?;
            }
        }
        Ok(graph.finish())
    }

    /// A graph that the solver has explored itself, for example with several threads. The first node is
    /// the root. A move leads to the node with its number. The moves of a node must all be different.
    pub fn from_moves(
        nodes: Vec<N>,
        all: Vec<Vec<Outcomes<(u32, E)>>>,
        memory: &MemoryBudget,
    ) -> Result<Self, OutOfMemory> {
        assert_eq!(nodes.len(), all.len());
        let outcomes = all.iter().flatten().flat_map(Outcomes::as_slice);
        let mut edges = memory.buffer(outcomes.count())?;
        let mut add = |(to, edge)| {
            assert!((to as usize) < nodes.len(), "a move leads to no node");
            edges.push(edge);
            (NodeId(to), EdgeId(edges.len() as u32 - 1))
        };
        let count = all.iter().map(Vec::len).sum();
        let mut moves = NodeMoves::new(memory, nodes.len(), count)?;
        for of_node in all {
            moves.push(of_node.into_iter().map(|outcomes| outcomes.map(&mut add)))?;
        }
        let ids = (0..nodes.len() as u32).map(NodeId);
        let parts = Parts {
            node_map: NodeMap::collect(memory, nodes.iter().copied().zip(ids))?,
            nodes: memory.collect(nodes.into_iter())?,
            edges,
            moves,
            memory: memory.clone(),
        };
        Ok(Self {
            parts: Arc::new(parts),
        })
    }

    /// Lever, speed and memory only. Nodes with equal edges to equal nodes become one node. The graph
    /// still finds all of them, and `Graph::nodes` has the first one.
    ///
    /// `E` must have everything that the rule and the later stages read, because a rule sees only one of
    /// the equal nodes.
    pub fn merge_equal(&self) -> Result<Self, OutOfMemory>
    where
        N: Send + Sync,
        E: Clone + Eq + Hash + Send + Sync,
    {
        let Parts {
            nodes,
            node_map,
            edges: _,
            moves,
            memory,
        } = &*self.parts;
        let moves_of = |node: usize| moves.of(NodeId(node as u32)).iter();
        // Split the nodes by everything except the nodes that their moves lead to.
        let edges =
            |node: usize| moves_of(node).map(|outcomes| outcomes.map(|(_, edge)| self.edge(edge)));
        let children = |node: usize| {
            let outcomes = moves_of(node).flat_map(Outcomes::as_slice);
            outcomes.map(|&(to, _)| to)
        };
        let classes = split(memory, nodes.len(), edges, |_, _| true)?;
        let (classes, count) = split_by_children(memory, classes, children)?;
        // The number of a class is the number of classes before its first node.
        let mut firsts = memory.buffer::<usize>(count as usize)?;
        for (node, &class) in classes.iter().enumerate() {
            if class as usize == firsts.len() {
                firsts.push(node);
            }
        }
        let outcomes = firsts.iter().flat_map(|&node| moves_of(node));
        let mut edges = memory.buffer(outcomes.flat_map(Outcomes::as_slice).count())?;
        let mut found = Moves(Vec::new());
        // Equal moves become one, so this can be more than needed.
        let count = firsts.iter().map(|&node| moves_of(node).len()).sum();
        let mut merged = NodeMoves::new(memory, firsts.len(), count)?;
        for &node in &firsts {
            for &outcomes in moves_of(node) {
                found.push(outcomes.map(|(NodeId(to), edge)| {
                    (NodeId(classes[to as usize]), self.edge(edge).clone())
                }));
            }
            let mut add = |(to, edge)| {
                edges.push(edge);
                (to, EdgeId(edges.len() as u32 - 1))
            };
            let found = found.0.drain(..);
            merged.push(found.map(|outcomes| outcomes.map(&mut add)))?;
        }
        edges.shrink_to_fit();
        merged.shrink_to_fit();
        let ids = node_map.ids.iter();
        let ids = ids.map(|(&node, &NodeId(id))| (node, NodeId(classes[id as usize])));
        let parts = Parts {
            nodes: memory.collect(firsts.iter().map(|&node| nodes[node]))?,
            node_map: NodeMap::collect(memory, ids)?,
            edges,
            moves: merged,
            memory: memory.clone(),
        };
        Ok(Self {
            parts: Arc::new(parts),
        })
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

#[cfg(test)]
mod tests {
    use super::{EdgeId, GraphBuilder, MemoryBudget, NodeId, Refusal};

    #[test]
    fn the_edge_count_must_fit_after_insertion() {
        let memory = MemoryBudget::new(1 << 10);
        let mut graph = GraphBuilder::new((), 1, &memory).unwrap();
        // Unit edges let us exercise the actual limit without allocating storage for them.
        graph.edges = memory.zeroed(u32::MAX as usize - 1).unwrap();
        let edge = ((), ());
        assert_eq!(graph.add_edge(edge), Ok((NodeId(0), EdgeId(u32::MAX - 1))));
        assert_eq!(graph.add_edge(edge), Err(Refusal::TooLarge));
    }
}
