//! Tables from separate costs and covers, so that a test can give the planner random ones without a
//! rule.
use crate::{
    BuildError, Complete, Cost, Cover, End, Graph, Node, Scope, Scratch, Shape, Time,
    graph::{EdgeId, read_edges},
    memory::Buffer,
    schedule::Schedule,
};
use std::{hash::Hash, sync::Arc};

pub struct Costed<N, E> {
    graph: Graph<N, E>,
    schedule: Schedule<N, E>,
    costs: Buffer<Cost>,
}

impl<N: Node, E: Send + Sync> Graph<N, E> {
    pub fn costs(
        &self,
        scope: Scope,
        complete: Complete,
        time: Time<impl Fn(&N) -> u16>,
        cost: impl Fn(&N, &E, &N) -> Cost,
    ) -> Result<Costed<N, E>, BuildError> {
        let costs = read_edges(self, cost)?;
        let schedule = self.schedule(scope, complete, time, |EdgeId(i)| costs[i as usize])?;
        Ok(Costed {
            graph: self.clone(),
            schedule,
            costs,
        })
    }
}

impl<N: Node, E: Send + Sync> Costed<N, E> {
    pub fn node_order<K: Ord + Send>(self, key: impl Fn(&N) -> K + Sync) -> Self {
        Self {
            schedule: self.schedule.node_order(key).unwrap(),
            ..self
        }
    }

    pub fn reach_group<G: Copy + Eq + Hash>(self, group: impl Fn(&N) -> G) -> Self {
        Self {
            schedule: self.schedule.reach_group(group).unwrap(),
            ..self
        }
    }

    pub fn covers(
        &self,
        demand: u16,
        scratch: &Scratch<'_>,
        cover: impl Fn(&E) -> Cover,
    ) -> Result<Shape<N, E>, BuildError> {
        let covers = self.graph.parts.edges.iter().map(cover);
        let limits = self.costs.iter().copied().zip(covers);
        let limits = self.schedule.memory().collect(limits)?;
        self.schedule.layout(demand, scratch, Arc::new(limits))
    }

    /// A walk can end with every move.
    pub fn without_demand(&self, scratch: &Scratch<'_>) -> Result<Shape<N, E>, BuildError> {
        self.covers(0, scratch, |_| Cover::new(0, End::Allowed))
    }
}
