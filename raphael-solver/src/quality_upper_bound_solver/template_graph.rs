use std::collections::{BTreeMap, BinaryHeap};

use rustc_hash::FxHashMap;

use crate::actions::FULL_SEARCH_ACTIONS;

use super::{
    solver::QualityUbSolverContext,
    state::{ReducedState, Template},
};

/// An action that turns one template into another.
#[derive(Debug, Clone, Copy)]
pub struct Edge {
    pub child: usize,
    pub cp_change: i16,
    pub progress: u16,
    pub quality: u16,
}

#[derive(Debug)]
pub struct Node {
    pub template: Template,
    /// The highest CP that a reachable state with this template can have.
    pub max_cp: u16,
    pub edges: Vec<Edge>,
}

/// All reachable templates, connected by actions.
#[derive(Debug, Default)]
pub struct TemplateGraph {
    nodes: Vec<Node>,
    ids: FxHashMap<Template, usize>,
}

impl TemplateGraph {
    pub fn new(initial_state: ReducedState, context: &QualityUbSolverContext) -> Self {
        let mut graph = Self::default();
        let initial_id = graph.get_id_or_insert(initial_state.template);
        let mut queue = BinaryHeap::from([(
            initial_state.template.group_id(),
            initial_state.cp,
            initial_id,
        )]);

        while let Some((_, cp, id)) = queue.pop() {
            if cp <= graph.nodes[id].max_cp {
                continue;
            }
            let template = graph.nodes[id].template;
            let state = ReducedState { cp, template };

            let mut edges = Vec::new();
            let mut children = vec![context.use_virtual_ticker(state)];
            for action in FULL_SEARCH_ACTIONS {
                if let Some((child, progress, quality)) = context.use_action(state, action) {
                    edges.push(Edge {
                        child: graph.get_id_or_insert(child.template),
                        cp_change: child.cp as i16 - cp as i16,
                        progress,
                        quality,
                    });
                    children.push(child);
                }
            }
            graph.nodes[id].max_cp = cp;
            graph.nodes[id].edges = edges;

            for child in children {
                let child_cp = child.cp.next_multiple_of(2);
                for template in child.template.rounding_variants() {
                    let child_id = graph.get_id_or_insert(template);
                    if child_cp > graph.nodes[child_id].max_cp {
                        queue.push((template.group_id(), child_cp, child_id));
                    }
                }
            }
        }
        graph
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn get_id(&self, template: Template) -> Option<usize> {
        self.ids.get(&template).copied()
    }

    fn get_id_or_insert(&mut self, template: Template) -> usize {
        *self.ids.entry(template).or_insert_with(|| {
            self.nodes.push(Node {
                template,
                max_cp: 0,
                edges: Vec::new(),
            });
            self.nodes.len() - 1
        })
    }

    pub fn groups(&self) -> Vec<Vec<usize>> {
        let mut groups = BTreeMap::<u8, Vec<usize>>::new();
        for (id, node) in self.nodes.iter().enumerate() {
            groups.entry(node.template.group_id()).or_default().push(id);
        }
        groups.into_values().collect()
    }
}
