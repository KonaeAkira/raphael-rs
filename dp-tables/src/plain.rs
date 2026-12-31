//! The fill in its simplest form: every node and every demand with every budget, one thread and no
//! buffers. Tests compare `Reserved::fill` with it.
use crate::{Bound, Encoding, Node, Plan, Position, stages::Move};

/// The rows of a layer, each with its columns.
type Layer<V> = Vec<Vec<V>>;

impl<N: Node, C: Encoding> Plan<N, C> {
    /// The layer after `earlier`.
    fn next_layer(&self, earlier: &[Layer<C::Cell>]) -> Layer<C::Cell> {
        let read = |layer: usize, row: usize, column: usize| earlier[layer][row][column];
        let cell = |moves: &[Move<C::Weight>], demand| {
            let values = (moves.iter()).map(|m| self.value(read, m, earlier.len(), demand));
            values.fold(self.nothing(), |best, value| self.cells.better(best, value))
        };
        let row = |row| {
            let moves: Vec<_> = self.moves.with_edges(row).collect();
            (0..=self.most_demand)
                .map(|demand| cell(&moves, demand))
                .collect()
        };
        (0..self.rows.nodes.len()).map(row).collect()
    }

    /// A table with every bound of the plan.
    pub(crate) fn fill_plain(&self) -> PlainTable<'_, N, C> {
        self.fill_with(|_, _| None)
    }

    /// `fill_plain`, but the demands that the plan leaves out have the value that the engine reads for
    /// them.
    pub(crate) fn fill_clipped(&self) -> PlainTable<'_, N, C> {
        self.fill_with(|layer, demand| {
            let strip = self.layout.layers[layer].needed;
            if demand < strip.lo() {
                Some(self.cells.most())
            } else {
                (demand >= strip.lo() + strip.width()).then(|| self.cells.no_walk())
            }
        })
    }

    /// `replaced` gets a layer and a demand, and can return another value for all of their cells.
    fn fill_with(
        &self,
        replaced: impl Fn(usize, usize) -> Option<C::Cell>,
    ) -> PlainTable<'_, N, C> {
        let mut layers = Vec::new();
        for t in 0..self.layers.count {
            let mut layer = self.next_layer(&layers);
            for (demand, cell) in layer.iter_mut().flat_map(|row| row.iter_mut().enumerate()) {
                *cell = replaced(t, demand).unwrap_or(*cell);
            }
            layers.push(layer);
        }
        PlainTable { plan: self, layers }
    }
}

pub(crate) struct PlainTable<'a, N, C: Encoding> {
    plan: &'a Plan<N, C>,
    layers: Vec<Layer<C::Cell>>,
}

impl<N: Node, C: Encoding> PlainTable<'_, N, C> {
    /// The rules are those of `Table`, but no demand is left out.
    pub(crate) fn bound(&self, position: Position<N>) -> Bound<C::Score> {
        let Position {
            node,
            budget,
            demand,
        } = position;
        if budget < 0 {
            return Bound::NoWalk;
        }
        let Some(place) = self.plan.rows.find(&node) else {
            return Bound::Unknown;
        };
        let Some(layer) = place.layers.layer(budget as usize) else {
            return Bound::Unknown;
        };
        let demand = demand.clamp(0, self.plan.most_demand as i32) as usize;
        let score = self
            .plan
            .cells
            .score(self.layers[layer][self.plan.rows.fill_row(place) as usize][demand]);
        score.map_or(Bound::NoWalk, Bound::AtMost)
    }
}
