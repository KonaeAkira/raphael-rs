//! The graph of a table that pools CP and durability.
use super::{
    Craft, ReducedState, Template, Weights,
    explore::{Explorer, NODE_LIMIT, PooledEdge, Setup},
};
use crate::AtomicFlag;
use dp_tables::{BuildError, Graph, memory::MemoryBudget};

/// The graph of `reduce`, with its budgets in steps of `budget_step`, and the weights of `reduce`.
pub fn pooled_graph<V: Fn(&Craft) -> ReducedState + Sync>(
    setup: &Setup,
    reduce: V,
    budget_step: i32,
    memory: &MemoryBudget,
    stop: &AtomicFlag,
) -> Result<(Graph<Template, PooledEdge>, Weights), BuildError> {
    let mut explorer = Explorer::new(setup, reduce);
    let explored = explorer.explore(NODE_LIMIT, memory, stop, |explorer, node, sources| {
        explorer.moves(node, sources, budget_step)
    });
    let mut graph = explored?;
    // Only nodes that differ in their loss are often equal.
    if setup.settings.adversarial {
        graph = graph.merge_equal()?;
    }
    Ok((graph, explorer.weights))
}
