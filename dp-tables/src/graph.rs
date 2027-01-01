//! Nodes, and the moves between them, in the solver's own types.
use crate::{
    AtomicFlag, BuildError, Refusal,
    memory::{Buffer, MemoryBudget, OutOfMemory, Reservation, map_bytes},
    stages::{split, split_by_children},
};
use rayon::{iter::repeat_n, prelude::*};
use rustc_hash::FxHashMap;
use std::{
    hash::Hash,
    mem,
    ops::Range,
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

    /// The moves of the next node are all in `all`.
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

    /// The number of edges that the first `nodes` nodes have.
    pub fn edges_before(&self, nodes: usize) -> usize {
        let last = self.all[..self.ends[nodes]].last();
        let last = last.and_then(|outcomes| outcomes.as_slice().last());
        last.map_or(0, |&(_, EdgeId(edge))| edge as usize + 1)
    }

    /// The nodes in groups for parallel work.
    pub fn groups(&self) -> impl Iterator<Item = Range<usize>> + Clone + use<> {
        let nodes = self.len();
        let starts = (0..nodes).step_by(GROUP);
        starts.map(move |start| start..nodes.min(start + GROUP))
    }

    fn shrink_to_fit(&mut self) {
        self.all.shrink_to_fit();
        self.ends.shrink_to_fit();
    }

    fn bytes(&self) -> usize {
        self.all.bytes() + self.ends.bytes()
    }
}

/// The most nodes in a group of `NodeMoves::groups`.
const GROUP: usize = 1 << 10;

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

// Later stages store the counts as u32 too, so the largest ID is u32::MAX - 1.
fn next_id(len: usize) -> Result<u32, Refusal> {
    match u32::try_from(len) {
        Ok(id) if id < u32::MAX => Ok(id),
        _ => Err(Refusal::TooLarge),
    }
}

/// The most nodes in a `Batch`.
const BATCH: usize = 1 << 12;

/// The most items in a part of `InParts`.
const PART: usize = 1 << 14;

/// A list that grows without moving its items. A `Buffer` copies all items each time, and it then needs
/// memory for both copies.
struct InParts<T> {
    full: Vec<Buffer<T>>,
    /// The number of items in `full`.
    before: usize,
    last: Buffer<T>,
}

impl<T> InParts<T> {
    fn new(memory: &MemoryBudget) -> Result<Self, OutOfMemory> {
        Ok(Self {
            full: Vec::new(),
            before: 0,
            last: memory.buffer(0)?,
        })
    }

    fn len(&self) -> usize {
        self.before + self.last.len()
    }

    #[inline]
    fn push(&mut self, memory: &MemoryBudget, item: T) -> Result<(), OutOfMemory> {
        if self.last.is_full() {
            self.start_part(memory)?;
        }
        self.last.push(item);
        Ok(())
    }

    #[cold]
    fn start_part(&mut self, memory: &MemoryBudget) -> Result<(), OutOfMemory> {
        let len = self.len();
        let next = memory.buffer(len.clamp(4, PART))?;
        self.full.push(std::mem::replace(&mut self.last, next));
        self.before = len;
        Ok(())
    }

    /// Copy the items to one buffer. This frees each part after its items are copied.
    fn join(self, memory: &MemoryBudget) -> Result<Buffer<T>, OutOfMemory> {
        let mut all = memory.buffer(self.len())?;
        for mut part in self.full.into_iter().chain([self.last]) {
            all.extend(part.drain(..));
        }
        Ok(all)
    }
}

/// `Batch::expand` collects the moves of this many nodes in the same lists, so that the lists need few
/// allocations.
const EXPAND_CHUNK: usize = 1 << 5;

/// Where a move leads before all nodes of a batch have numbers.
#[derive(Clone, Copy)]
enum Target {
    Known(NodeId),
    /// An index in `Found::new_nodes`.
    New(u32),
}

/// The moves of some nodes of a batch. Threads can collect them at the same time, because they only
/// read the graph.
struct Found<N, E> {
    /// The nodes that the graph did not have before the batch, in the order of the moves. A node can
    /// occur more than once.
    new_nodes: Buffer<N>,
    /// The edges of all moves, in the order of the moves.
    edges: Buffer<E>,
    moves: Buffer<Outcomes<Target>>,
    /// Where the moves of each node end in `moves`.
    ends: Buffer<usize>,
}

impl<N: Node, E> Found<N, E> {
    fn new(memory: &MemoryBudget, nodes: usize) -> Result<Self, OutOfMemory> {
        Ok(Self {
            new_nodes: memory.buffer(0)?,
            edges: memory.buffer(0)?,
            moves: memory.buffer(0)?,
            ends: memory.buffer(nodes)?,
        })
    }

    /// Add the moves of the next node.
    fn push_row(
        &mut self,
        node_map: &NodeMap<N>,
        row: impl IntoIterator<Item = Outcomes<(N, E)>>,
    ) -> Result<(), Refusal> {
        // Consecutive outcomes often lead to the same node. Skip the second lookup.
        let mut last = None;
        for outcomes in row {
            let mut target = |found: &mut Self, (to, edge)| {
                let target = match last {
                    Some((node, target)) if node == to => target,
                    _ => found.find(node_map, to)?,
                };
                last = Some((to, target));
                found.edges.push_or_grow(edge)?;
                Ok::<_, Refusal>(target)
            };
            let targets = match outcomes {
                Outcomes::Single(a) => Outcomes::Single(target(self, a)?),
                Outcomes::Worst([a, b]) => Outcomes::Worst([target(self, a)?, target(self, b)?]),
            };
            self.moves.push_or_grow(targets)?;
        }
        self.ends.push(self.moves.len());
        Ok(())
    }

    fn find(&mut self, node_map: &NodeMap<N>, node: N) -> Result<Target, Refusal> {
        if let Some(&id) = node_map.ids.get(&node) {
            return Ok(Target::Known(id));
        }
        let index = next_id(self.new_nodes.len())?;
        self.new_nodes.push_or_grow(node)?;
        Ok(Target::New(index))
    }
}

/// A graph that the solver explores in batches, for example to prepare something for the next nodes or
/// to use several threads. [`Graph::explore`] is simpler if it needs neither.
///
/// ```
/// # use dp_tables::{AtomicFlag, GraphBuilder, Outcomes::Single, memory::MemoryBudget};
/// # let (memory, stop) = (MemoryBudget::unlimited(), AtomicFlag::new());
/// let mut graph = GraphBuilder::new(1_u32, 100, &memory, &stop)?;
/// while let Some(batch) = graph.next_batch() {
///     batch.expand(|node| (2 * node..2 * node + 2).filter(|&to| to <= 20).map(|to| Single((to, ()))))?;
/// }
/// assert_eq!(graph.finish()?.node_count(), 20);
/// # Ok::<_, dp_tables::BuildError>(())
/// ```
pub struct GraphBuilder<'s, N, E> {
    memory: MemoryBudget,
    stop: &'s AtomicFlag,
    /// In the order in which they were found. Those without an end in `ends` are not expanded yet.
    nodes: Buffer<N>,
    node_map: NodeMap<N>,
    edges: InParts<E>,
    moves: InParts<Outcomes<(NodeId, EdgeId)>>,
    /// See `NodeMoves::ends`.
    ends: Buffer<usize>,
    // Consecutive outcomes often lead to the same node. Skip the second lookup.
    last: (N, NodeId),
    limit: usize,
    /// Set while a batch expands. It stays set if the batch returns an error.
    poisoned: bool,
}

/// The next nodes that a solver expands.
///
/// It borrows the graph and `expand` consumes it, so the moves of a node cannot be added twice or to
/// another node. If it is dropped, the next batch has the same nodes.
#[must_use]
pub struct Batch<'a, 's, N, E> {
    graph: &'a mut GraphBuilder<'s, N, E>,
}

impl<'s, N: Node, E> Batch<'_, 's, N, E> {
    /// In the order in which the graph found them.
    pub fn nodes(&self) -> &[N] {
        let nodes = self.graph.pending();
        &nodes[..nodes.len().min(BATCH)]
    }

    /// Add the moves that `expand` returns for each node. This calls `expand` in parallel. The moves of a
    /// node must all be different.
    ///
    /// # Errors
    ///
    /// The same as [`Self::expand_with`], but this checks `stop` only after the moves of several nodes,
    /// and the budget counts the collected moves.
    pub fn expand<R>(self, expand: impl Fn(N) -> R + Sync) -> Result<(), BuildError>
    where
        R: IntoIterator<Item = Outcomes<(N, E)>>,
        E: Send,
    {
        let memory = self.graph.memory.clone();
        let collect = |node_map: &NodeMap<N>, nodes: &[N]| {
            let mut found = Found::new(&memory, nodes.len())?;
            for &node in nodes {
                found.push_row(node_map, expand(node))?;
            }
            Ok::<_, BuildError>(found)
        };
        self.expand_chunks(EXPAND_CHUNK, collect, |graph, found| {
            graph.push_found(found?)
        })
    }

    /// Call `expand` for each node in parallel. Then call `append` for each result, one after the other
    /// in the order of the nodes. It returns the moves of the node, which must all be different, and it
    /// can store other data.
    ///
    /// The budget does not count what a result allocates until its moves are in the graph.
    ///
    /// # Errors
    ///
    /// Returns [`BuildError::Interrupted`] if `stop` is set before or after the calls of `expand`, or after
    /// the moves of any node. This takes priority over an error with the same node.
    /// Returns the errors of `append`. The graph is refused with [`Refusal::TooManyNodes`] on discovering
    /// more nodes than the limit, or [`Refusal::TooLarge`] if the node or edge count would exceed
    /// `u32::MAX`.
    ///
    /// The graph cannot be used after an error.
    pub fn expand_with<R: Send, M: IntoIterator<Item = Outcomes<(N, E)>>>(
        self,
        expand: impl Fn(N) -> R + Sync,
        mut append: impl FnMut(R) -> Result<M, BuildError>,
    ) -> Result<(), BuildError> {
        self.expand_chunks(
            1,
            |_, nodes| expand(nodes[0]),
            |graph, result| graph.push_row(append(result)?),
        )
    }

    /// Call `expand` in parallel for each `size` nodes. Then call `add` for each result in the order of
    /// the nodes.
    fn expand_chunks<R: Send>(
        self,
        size: usize,
        expand: impl Fn(&NodeMap<N>, &[N]) -> R + Sync,
        mut add: impl FnMut(&mut GraphBuilder<'s, N, E>, R) -> Result<(), BuildError>,
    ) -> Result<(), BuildError> {
        self.graph.poisoned = true;
        check_stop(self.graph.stop)?;
        let chunks = self.nodes().par_chunks(size);
        let mut results = self.graph.memory.buffer(chunks.len())?;
        let node_map = &self.graph.node_map;
        results.par_extend(chunks.map(|nodes| expand(node_map, nodes)));
        let graph = self.graph;
        check_stop(graph.stop)?;
        for result in results.drain(..) {
            let added = add(graph, result);
            check_stop(graph.stop)?;
            added?;
        }
        graph.poisoned = false;
        Ok(())
    }
}

impl<'s, N: Node, E> GraphBuilder<'s, N, E> {
    /// A graph with only the root. The graph keeps a clone of `memory`, as in [`Graph::explore`].
    ///
    /// # Errors
    ///
    /// Returns [`BuildError::Interrupted`] if `stop` is set, and refuses a `limit` of 0.
    pub fn new(
        root: N,
        limit: usize,
        memory: &MemoryBudget,
        stop: &'s AtomicFlag,
    ) -> Result<Self, BuildError> {
        check_stop(stop)?;
        if limit == 0 {
            return Err(Refusal::TooManyNodes.into());
        }
        let first = (root, NodeId(0));
        let node_map = NodeMap {
            ids: Map::from_iter([first]),
            graph: unique_number(),
            counted: memory.reserve(map_bytes::<N, NodeId>(1))?,
        };
        Ok(Self {
            memory: memory.clone(),
            stop,
            nodes: memory.collect([root].into_iter())?,
            node_map,
            edges: InParts::new(memory)?,
            moves: InParts::new(memory)?,
            ends: memory.collect([0].into_iter())?,
            last: first,
            limit,
            poisoned: false,
        })
    }

    /// The next nodes to expand, or `None` if all nodes have their moves.
    ///
    /// # Panics
    ///
    /// Panics if an earlier batch returned an error.
    pub fn next_batch(&mut self) -> Option<Batch<'_, 's, N, E>> {
        self.assert_usable();
        (!self.pending().is_empty()).then_some(Batch { graph: self })
    }

    fn assert_usable(&self) {
        assert!(!self.poisoned, "an earlier batch returned an error");
    }

    fn pending(&self) -> &[N] {
        &self.nodes[self.ends.len() - 1..]
    }

    #[inline]
    fn add_edge(&mut self, (to, edge): (N, E)) -> Result<(NodeId, EdgeId), Refusal> {
        if self.last.0 != to {
            self.last = (to, self.find_or_add_node(to)?);
        }
        let id = EdgeId(next_id(self.edges.len())?);
        self.edges.push(&self.memory, edge)?;
        Ok((self.last.1, id))
    }

    fn find_or_add_node(&mut self, node: N) -> Result<NodeId, Refusal> {
        match self.node_map.ids.get(&node) {
            Some(&id) => Ok(id),
            None => self.add_node(node),
        }
    }

    fn add_node(&mut self, node: N) -> Result<NodeId, Refusal> {
        if self.nodes.len() >= self.limit {
            return Err(Refusal::TooManyNodes);
        }
        let id = NodeId(next_id(self.nodes.len())?);
        if self.node_map.ids.len() == self.node_map.ids.capacity() {
            self.grow_node_map()?;
        }
        self.nodes.push_or_grow(node)?;
        self.node_map.ids.insert(node, id);
        Ok(id)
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

    fn push_row(
        &mut self,
        row: impl IntoIterator<Item = Outcomes<(N, E)>>,
    ) -> Result<(), BuildError> {
        for outcomes in row {
            let numbered = match outcomes {
                Outcomes::Single(a) => Outcomes::Single(self.add_edge(a)?),
                Outcomes::Worst([a, b]) => Outcomes::Worst([self.add_edge(a)?, self.add_edge(b)?]),
            };
            self.moves.push(&self.memory, numbered)?;
        }
        Ok(self.ends.push_or_grow(self.moves.len())?)
    }

    fn push_found(&mut self, mut found: Found<N, E>) -> Result<(), BuildError> {
        let mut new_ids = self.memory.buffer(found.new_nodes.len())?;
        for &node in &found.new_nodes {
            new_ids.push(self.find_or_add_node(node)?);
        }
        let first_edge = self.edges.len();
        // Check the number of the last edge.
        next_id(first_edge + found.edges.len().saturating_sub(1))?;
        for edge in found.edges.drain(..) {
            self.edges.push(&self.memory, edge)?;
        }
        let mut edges = (first_edge as u32..).map(EdgeId);
        let first_move = self.moves.len();
        for &outcomes in &found.moves {
            let numbered = outcomes.map(|target| {
                let to = match target {
                    Target::Known(id) => id,
                    Target::New(index) => new_ids[index as usize],
                };
                (to, edges.next().expect("every edge has a number"))
            });
            self.moves.push(&self.memory, numbered)?;
        }
        for end in &found.ends {
            self.ends.push_or_grow(first_move + end)?;
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns [`OutOfMemory`] if the budget has no room for a copy of the edges or the moves.
    ///
    /// # Panics
    ///
    /// Panics if a node is not expanded, or if a batch returned an error.
    pub fn finish(mut self) -> Result<Graph<N, E>, OutOfMemory> {
        self.assert_usable();
        assert!(self.pending().is_empty(), "a node is not expanded");
        self.nodes.shrink_to_fit();
        self.ends.shrink_to_fit();
        let parts = Parts {
            nodes: self.nodes,
            node_map: Arc::new(self.node_map),
            edges: self.edges.join(&self.memory)?,
            moves: NodeMoves {
                all: self.moves.join(&self.memory)?,
                ends: self.ends,
            },
            memory: self.memory,
        };
        Ok(Graph {
            parts: Arc::new(parts),
        })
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
        let classes = split(memory, nodes.len(), |_| false, edges)?;
        let (classes, count) = split_by_children(memory, classes, children)?;
        // The number of a class is the number of classes before its first node.
        let mut firsts = memory.buffer::<usize>(count as usize)?;
        for (node, &class) in classes.iter().enumerate() {
            if class as usize == firsts.len() {
                firsts.push(node);
            }
        }
        // Equal moves become one.
        let find_moves = |node: usize, found: &mut Moves<_, _>| {
            for &outcomes in moves_of(node) {
                found.push(
                    outcomes
                        .map(|(NodeId(to), edge)| (NodeId(classes[to as usize]), self.edge(edge))),
                );
            }
        };
        // Where the moves and the edges of each node end. The first entry is for what is before the root.
        let mut ends = memory.buffer::<[usize; 2]>(firsts.len() + 1)?;
        ends.push([0; 2]);
        let none = || Moves(Vec::new());
        ends.par_extend(firsts.par_iter().map_init(none, |found, &node| {
            find_moves(node, found);
            let count = found.0.len();
            let outcomes = found.0.drain(..);
            [count, outcomes.map(|moves| moves.as_slice().len()).sum()]
        }));
        for i in 1..ends.len() {
            let [moves, edges] = ends[i - 1];
            ends[i][0] += moves;
            ends[i][1] += edges;
        }
        let [move_count, edge_count] = ends[firsts.len()];
        let mut edges = memory.buffer(edge_count)?;
        if let Some(edge) = self.parts.edges.first() {
            edges.par_extend(repeat_n(edge.clone(), edge_count));
        }
        let mut merged = NodeMoves {
            all: memory.buffer(move_count)?,
            ends: memory.collect(ends.iter().map(|&[moves, _]| moves))?,
        };
        let unset = Outcomes::Single((NodeId(0), EdgeId(0)));
        merged.all.par_extend(repeat_n(unset, move_count));
        let groups = merged.groups();
        let group_ends = groups.clone().map(|nodes| ends[nodes.end]);
        let groups: Vec<_> = groups
            .zip(split_at_ends(
                &mut merged.all,
                group_ends.clone().map(|[moves, _]| moves),
            ))
            .zip(split_at_ends(
                &mut edges,
                group_ends.map(|[_, edges]| edges),
            ))
            .collect();
        groups
            .into_par_iter()
            .for_each_init(none, |found, ((nodes, moves), edges)| {
                let mut moves = moves.iter_mut();
                let mut edges = edges.iter_mut().zip(ends[nodes.start][1] as u32..);
                for &node in &firsts[nodes] {
                    find_moves(node, found);
                    for (outcomes, new) in found.0.drain(..).zip(&mut moves) {
                        *new = outcomes.map(|(to, edge)| {
                            let (new, id) = edges.next().expect("every edge was counted");
                            new.clone_from(edge);
                            (to, EdgeId(id))
                        });
                    }
                }
            });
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
        let stop = crate::AtomicFlag::new();
        let mut graph = GraphBuilder::new((), 1, &memory, &stop).unwrap();
        // Unit edges let us exercise the actual limit without allocating storage for them.
        graph.edges.before = u32::MAX as usize - 1;
        let edge = ((), ());
        assert_eq!(graph.add_edge(edge), Ok((NodeId(0), EdgeId(u32::MAX - 1))));
        assert_eq!(graph.add_edge(edge), Err(Refusal::TooLarge));
    }
}
