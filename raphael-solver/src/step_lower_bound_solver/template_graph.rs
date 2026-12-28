use std::num::NonZeroU8;

use rustc_hash::FxHashMap;

use crate::SolverSettings;

use super::state::{ResourceUsage, Template};

#[derive(Debug, Clone, Copy)]
pub struct Edge {
    pub child: Option<usize>,
    pub steps: u8,
    pub progress: u16,
    pub usage: ResourceUsage,
}

#[derive(Debug)]
pub struct Node {
    pub template: Template,
    pub edges: Vec<Edge>,
    /// No effect lasts longer than 8 steps.
    limited_ids: [usize; 7],
}

#[derive(Debug, Default, Clone)]
pub struct NodeSet {
    ids: Vec<usize>,
    contains: Vec<bool>,
}

impl NodeSet {
    pub fn insert(&mut self, id: usize) {
        if self.contains.len() <= id {
            self.contains.resize(id + 1, false);
        }
        if !self.contains[id] {
            self.contains[id] = true;
            self.ids.push(id);
        }
    }

    pub fn into_ids(self) -> Vec<usize> {
        self.ids
    }
}

#[derive(Debug, Default)]
pub struct TemplateGraph {
    nodes: Vec<Node>,
    ids: FxHashMap<Template, usize>,
}

impl TemplateGraph {
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn get_id(&self, template: Template) -> Option<usize> {
        self.ids.get(&template).copied()
    }

    pub fn get_id_or_insert(&mut self, template: Template) -> usize {
        if let Some(id) = self.get_id(template) {
            return id;
        }
        let id = self.nodes.len();
        self.ids.insert(template, id);
        self.nodes.push(Node {
            template,
            edges: Vec::new(),
            limited_ids: [id; 7],
        });
        self.nodes[id].limited_ids = std::array::from_fn(|index| {
            let step_budget = NonZeroU8::MIN.saturating_add(index as u8);
            self.get_id_or_insert(template.limit_effects(step_budget))
        });
        id
    }

    pub fn limited_id(&self, id: usize, step_budget: NonZeroU8) -> usize {
        let index = usize::from(step_budget.get()) - 1;
        (self.nodes[id].limited_ids.get(index).copied()).unwrap_or(id)
    }

    pub fn add_edges(&mut self, id: usize, settings: &SolverSettings) {
        if !self.nodes[id].edges.is_empty() {
            return;
        }
        self.nodes[id].edges = (self.nodes[id].template.transitions(settings))
            .map(|(steps, child, usage)| Edge {
                child: (!child.is_final(&settings.simulator_settings)).then(|| {
                    let template = Template::from_state(child, NonZeroU8::MAX, settings);
                    self.get_id_or_insert(template)
                }),
                steps,
                progress: child.progress,
                usage,
            })
            .collect();
    }
}
