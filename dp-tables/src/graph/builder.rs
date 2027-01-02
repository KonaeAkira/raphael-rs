//! Find the nodes and the moves of a graph, one batch of nodes after the other.
use super::{EdgeId, Graph, Node, NodeId, NodeMap, NodeMoves, Outcomes, Parts};
use crate::{
    AtomicFlag, BuildError, Refusal,
    memory::{Buffer, ChunkList, Counted, MemoryBudget, OutOfMemory},
};
use rayon::prelude::*;
use std::sync::Arc;

// Later stages store the counts as u32 too, so the largest ID is u32::MAX - 1.
fn next_id(len: usize) -> Result<u32, Refusal> {
    match u32::try_from(len) {
        Ok(id) if id < u32::MAX => Ok(id),
        _ => Err(Refusal::TooLarge),
    }
}

/// The most nodes in a `Batch`.
const BATCH: usize = 1 << 12;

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

impl<N: Node, E: Counted> Found<N, E> {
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
    edges: ChunkList<E>,
    moves: ChunkList<Outcomes<(NodeId, EdgeId)>>,
    /// See `NodeMoves::ends`.
    ends: Buffer<usize>,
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

impl<'s, N: Node, E: Counted> Batch<'_, 's, N, E> {
    /// In the order in which the graph found them.
    pub fn nodes(&self) -> &[N] {
        let nodes = self.graph.pending();
        &nodes[..nodes.len().min(BATCH)]
    }

    /// Add the moves that `expand` returns for each node. This calls `expand` and reads its moves in
    /// parallel. The moves of a node must all be different.
    ///
    /// # Errors
    ///
    /// The same as [`Self::expand_with`], but this checks `stop` only after the moves of several nodes,
    /// and the budget counts the collected moves. Each thread has lists that grow, so the number of
    /// threads can decide whether the last bytes of the budget are enough.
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
        let mut results = self.graph.memory.list(chunks.len())?;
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

impl<'s, N: Node, E: Counted> GraphBuilder<'s, N, E> {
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
        Ok(Self {
            memory: memory.clone(),
            stop,
            nodes: memory.collect([root].into_iter())?,
            node_map: NodeMap::collect(memory, [first].into_iter())?,
            edges: ChunkList::new(memory),
            moves: ChunkList::new(memory),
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

    pub(super) fn pending(&self) -> &[N] {
        &self.nodes[self.ends.len() - 1..]
    }

    #[inline]
    fn add_edge(&mut self, (to, edge): (N, E)) -> Result<(NodeId, EdgeId), Refusal> {
        if self.last.0 != to {
            self.last = (to, self.find_or_add_node(to)?);
        }
        let id = EdgeId(next_id(self.edges.count())?);
        self.edges.push_or_grow(edge)?;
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
        self.nodes.push_or_grow(node)?;
        self.node_map.ids.insert(node, id)?;
        Ok(id)
    }

    pub(super) fn push_row(
        &mut self,
        row: impl IntoIterator<Item = Outcomes<(N, E)>>,
    ) -> Result<(), BuildError> {
        for outcomes in row {
            // A method that takes `add_edge` as a closure makes solvers with small graphs 4 to 5%
            // slower in Chrome.
            let numbered = match outcomes {
                Outcomes::Single(a) => Outcomes::Single(self.add_edge(a)?),
                Outcomes::Worst([a, b]) => Outcomes::Worst([self.add_edge(a)?, self.add_edge(b)?]),
            };
            self.moves.push_or_grow(numbered)?;
        }
        Ok(self.ends.push_or_grow(self.moves.count())?)
    }

    fn push_found(&mut self, mut found: Found<N, E>) -> Result<(), BuildError> {
        let mut new_ids = self.memory.buffer(found.new_nodes.len())?;
        for &node in &found.new_nodes {
            new_ids.push(self.find_or_add_node(node)?);
        }
        let first_edge = self.edges.count();
        if let Some(last) = found.edges.len().checked_sub(1) {
            next_id(first_edge + last)?;
        }
        self.edges.extend(found.edges.drain(..))?;
        let mut edges = (first_edge as u32..).map(EdgeId);
        let first_move = self.moves.count();
        let numbered = found.moves.iter().map(|&outcomes| {
            outcomes.map(|target| {
                let to = match target {
                    Target::Known(id) => id,
                    Target::New(index) => new_ids[index as usize],
                };
                (to, edges.next().expect("every edge has a number"))
            })
        });
        self.moves.extend(numbered)?;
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
            edges: self.edges.join()?,
            moves: NodeMoves {
                all: self.moves.join()?,
                ends: self.ends,
            },
            memory: self.memory,
        };
        Ok(Graph {
            parts: Arc::new(parts),
        })
    }
}

pub(super) fn check_stop(stop: &AtomicFlag) -> Result<(), BuildError> {
    if stop.is_set() {
        return Err(BuildError::Interrupted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ChunkList, EdgeId, GraphBuilder, MemoryBudget, NodeId, Outcomes, Refusal};

    #[test]
    fn the_edge_count_must_fit_after_insertion() {
        let memory = MemoryBudget::new(1 << 10);
        let stop = crate::AtomicFlag::new();
        let mut graph = GraphBuilder::new((), 1, &memory, &stop).unwrap();
        // Unit edges let us exercise the actual limit without allocating storage for them.
        let edges = memory.zeroed(u32::MAX as usize - 1).unwrap();
        graph.edges = ChunkList::with_chunk(&memory, edges);
        let edge = ((), ());
        assert_eq!(graph.add_edge(edge), Ok((NodeId(0), EdgeId(u32::MAX - 1))));
        assert_eq!(graph.add_edge(edge), Err(Refusal::TooLarge));
    }

    #[test]
    fn the_edges_of_a_batch_must_fit() {
        let memory = MemoryBudget::new(1 << 10);
        let stop = crate::AtomicFlag::new();
        for (count, expected) in [(1, Ok(())), (2, Err(Refusal::TooLarge.into()))] {
            let mut graph = GraphBuilder::new(0, 2, &memory, &stop).unwrap();
            let edges = memory.zeroed(u32::MAX as usize - 1).unwrap();
            graph.edges = ChunkList::with_chunk(&memory, edges);
            let batch = graph.next_batch().unwrap();
            let moves = |_| (0..count).map(|to| Outcomes::Single((to, ())));
            assert_eq!(batch.expand(moves), expected);
        }
    }
}
