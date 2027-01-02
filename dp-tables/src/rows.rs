//! Where the nodes are in every table of a shape.
use crate::{
    Node,
    graph::{NodeId, NodeMap, unique_number},
    layout::{Layout, Strip},
    memory::{Buffer, MemoryBudget, OutOfMemory},
    schedule::NodeLayers,
};
use std::{cmp::Reverse, num::NonZeroUsize, sync::Arc};

/// Where a node is in every table of one `Shape`. Reading a table with it does not hash the node.
///
/// The place of another shape could give a bound that is too low. In a debug build, every lookup checks
/// the shape.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    pub(crate) index: u32,
    /// See `Rows::shape`.
    pub(crate) shape: u32,
    pub(crate) layers: NodeLayers,
}

/// The rows of a shape. All of its plans and tables use this.
pub(crate) struct Rows<N> {
    pub node_map: Arc<NodeMap<N>>,
    /// Where each node is, or `None` if no walk in the scope reaches it.
    pub places: Buffer<Option<Place>>,
    /// The node whose moves each row has, in the order in which the rows are filled.
    pub nodes: Buffer<NodeId>,
    /// The highest layer that a node of each row needs.
    pub last: Buffer<u16>,
    /// The rows in the order in which the cells are stored, in descending order of `last`. The rows that
    /// a layer needs then come first.
    pub stored: Buffer<u32>,
    /// A different number for every shape. Lookups compare it with `Place::shape`.
    pub shape: u32,
}

impl<N: Node> Rows<N> {
    /// Each node reads the row of its owner, which has the same shift. The rows are filled in this
    /// `order` of their nodes.
    pub fn new(
        memory: &MemoryBudget,
        node_map: &Arc<NodeMap<N>>,
        owners: &[NodeId],
        node_layers: &[Option<NodeLayers>],
        order: impl Iterator<Item = NodeId> + Clone,
    ) -> Result<Self, OutOfMemory> {
        let has_row = |&node: &NodeId| {
            let id = node.0 as usize;
            owners[id] == node && node_layers[id].is_some()
        };
        let order = order.filter(has_row);
        let mut nodes = memory.buffer(order.clone().count())?;
        order.for_each(|node| nodes.push(node));
        let mut own = memory.zeroed::<usize>(owners.len())?;
        for (row, &NodeId(node)) in nodes.iter().enumerate() {
            own[node as usize] = row;
        }
        let row = |&NodeId(owner): &NodeId| own[owner as usize];
        let mut last = memory.zeroed::<u16>(nodes.len())?;
        for (owner, layers) in owners.iter().zip(node_layers) {
            if let Some(layers) = layers {
                let last = &mut last[row(owner)];
                *last = layers.last.max(*last);
            }
        }
        let mut stored = memory.collect(0..nodes.len() as u32)?;
        // The sort copies up to all of the rows.
        let sorting = memory.reserve(stored.bytes())?;
        stored.sort_by_key(|&row| Reverse(last[row as usize]));
        drop(sorting);
        let mut indices = memory.zeroed(nodes.len())?;
        for (index, &row) in (0..).zip(stored.iter()) {
            indices[row as usize] = index;
        }
        let shape = unique_number();
        let places = owners.iter().zip(node_layers).map(|(owner, &layers)| {
            Some(Place {
                layers: layers?,
                index: indices[row(owner)],
                shape,
            })
        });
        Ok(Self {
            node_map: Arc::clone(node_map),
            places: memory.collect(places)?,
            nodes,
            last,
            stored,
            shape,
        })
    }

    pub fn bytes(&self) -> usize {
        let Self {
            node_map: _,
            places,
            nodes,
            last,
            stored,
            shape: _,
        } = self;
        let lists = places.bytes() + nodes.bytes() + last.bytes() + stored.bytes();
        // The rows are in an `Arc`, so they have an allocation of their own.
        size_of::<Self>() + lists
    }

    /// The cells of a table whose layers need these demands and share no cells.
    pub fn layout(
        &self,
        memory: &MemoryBudget,
        strips: impl ExactSizeIterator<Item = Strip>,
    ) -> Result<Layout, OutOfMemory> {
        let layers = strips.enumerate().map(|(t, strip)| {
            let needs_layer = |&row: &u32| usize::from(self.last[row as usize]) >= t;
            (strip, self.stored.partition_point(needs_layer))
        });
        Layout::new(memory, layers, NonZeroUsize::MIN)
    }

    /// Whether the rows are stored in the order in which they are filled.
    pub fn stored_as_filled(&self) -> bool {
        self.stored.is_sorted()
    }

    pub fn place(&self, NodeId(node): NodeId) -> Option<Place> {
        self.places[node as usize]
    }

    /// The row of a place in the order in which the rows are filled.
    pub fn fill_row(&self, place: Place) -> u32 {
        self.stored[place.index as usize]
    }

    /// The layers of the row that a node reads. The node needs only a part of them if another node
    /// of the row has more budget.
    pub fn row_layers(&self, node: NodeId) -> NodeLayers {
        let place = self.place(node).expect("the scope has the node");
        NodeLayers {
            last: self.last[self.fill_row(place) as usize],
            ..place.layers
        }
    }

    /// `place` for a caller that does not have a `NodeId`.
    pub fn find(&self, node: &N) -> Option<Place> {
        self.place(self.node_map.id(self.node_map.find(node)?))
    }
}
