//! One node in place of several that no later stage can tell apart.
use super::{
    EdgeId, Graph, Moves, NODES_PER_TASK, Node, NodeId, NodeMap, NodeMoves, Outcomes, Parts,
    split_at_ends,
};
use crate::memory::{Buffer, Counted, MemoryBudget, OutOfMemory};
use rayon::{iter::repeat_n, prelude::*};
use rustc_hash::FxHasher;
use std::{
    hash::{Hash, Hasher},
    iter::once,
    sync::Arc,
};

impl<N: Node, E> Graph<N, E> {
    /// Lever, speed and memory only. Nodes with equal edges to equal nodes become one node. The graph
    /// still finds all of them, and `Graph::nodes` has the first one.
    ///
    /// `E` must have everything that the rule and the later stages read, because a rule sees only one of
    /// the equal nodes.
    pub fn merge_equal(&self) -> Result<Self, OutOfMemory>
    where
        N: Send + Sync,
        E: Counted + Clone + Eq + Hash + Send + Sync,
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
        let Classes {
            of_nodes: classes,
            firsts,
        } = split_by_children(memory, classes, children)?;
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
        let counted = firsts.par_iter().with_min_len(NODES_PER_TASK);
        ends.par_extend(counted.map_init(none, |found, &node| {
            find_moves(node, found);
            let count = found.0.len();
            let outcomes = found.0.drain(..);
            [count, outcomes.map(|moves| moves.as_slice().len()).sum()]
        }));
        let [mut move_count, mut edge_count] = [0; 2];
        for end in ends.iter_mut() {
            move_count += end[0];
            edge_count += end[1];
            *end = [move_count, edge_count];
        }
        let mut edges = memory.buffer(edge_count)?;
        // Every edge gets its own value below.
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
            node_map: Arc::new(NodeMap::collect(memory, ids)?),
            edges,
            moves: merged,
            memory: memory.clone(),
        };
        Ok(Self {
            parts: Arc::new(parts),
        })
    }
}

pub(crate) struct Classes {
    pub of_nodes: Buffer<u32>,
    /// The first node of each class. These are in ascending order.
    pub firsts: Buffer<usize>,
}

/// The nodes of a class have equal keys. Each node with `is_alone` gets its own class, and its key is
/// not read.
pub(crate) fn split<I: Iterator<Item: Eq + Hash>>(
    memory: &MemoryBudget,
    nodes: usize,
    is_alone: impl Fn(usize) -> bool,
    key: impl Fn(usize) -> I + Sync,
) -> Result<Classes, OutOfMemory> {
    let others = (0..nodes).filter(|&node| !is_alone(node));
    // The nodes that do not have their class yet, and the hashes of their keys.
    let mut open = memory.buffer(others.clone().count())?;
    others.for_each(|node| open.push((node, 0)));
    let hashed = open.par_iter_mut().with_min_len(NODES_PER_TASK);
    hashed.for_each(|(node, hash)| {
        let mut hasher = FxHasher::default();
        key(*node).for_each(|part| part.hash(&mut hasher));
        *hash = hasher.finish();
    });
    let mut found = memory.map(open.len())?;
    // The first node of the class of each node. The last loop replaces it with the class.
    let mut of_nodes = memory.collect(0..nodes as u32)?;
    while !open.is_empty() {
        for (node, hash) in open.iter_mut() {
            of_nodes[*node] = found.get_or_insert(*hash, *node)? as u32;
            // Different keys can have the same hash. Those nodes look for their class at the next one.
            *hash = hash.wrapping_add(1);
        }
        let mut differs = memory.buffer(open.len())?;
        let compared = open.par_iter().with_min_len(NODES_PER_TASK);
        differs.par_extend(compared.map(|&(node, _)| {
            let first = of_nodes[node] as usize;
            first != node && !key(node).eq(key(first))
        }));
        let mut differs = differs.iter();
        open.retain(|_| differs.next() == Some(&true));
    }
    let count = (0..).zip(&of_nodes).filter(|(node, first)| node == *first);
    let mut firsts = memory.buffer(count.count())?;
    for node in 0..nodes {
        let first = of_nodes[node] as usize;
        of_nodes[node] = if first == node {
            firsts.push(node);
            firsts.len() as u32 - 1
        } else {
            of_nodes[first]
        };
    }
    Ok(Classes { of_nodes, firsts })
}

/// Split the classes of `split` until the moves of the nodes of a class lead to nodes of the same
/// classes. `children` has the nodes that the moves of a node lead to.
pub(crate) fn split_by_children<I: Iterator<Item = NodeId>>(
    memory: &MemoryBudget,
    mut classes: Classes,
    children: impl Fn(usize) -> I + Sync,
) -> Result<Classes, OutOfMemory> {
    loop {
        let Classes { of_nodes, firsts } = &classes;
        let mut sizes = memory.zeroed::<u32>(firsts.len())?;
        for &class in of_nodes {
            sizes[class as usize] += 1;
        }
        // A class with one node cannot be split.
        let is_alone = |node: usize| sizes[of_nodes[node] as usize] == 1;
        let key = |node| {
            let children = children(node).map(|NodeId(to)| of_nodes[to as usize]);
            once(of_nodes[node]).chain(children)
        };
        let next = split(memory, of_nodes.len(), is_alone, key)?;
        let is_stable = next.firsts.len() == firsts.len();
        classes = next;
        if is_stable {
            return Ok(classes);
        }
    }
}
