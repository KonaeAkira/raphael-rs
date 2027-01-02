//! A search that plays every walk from its first move to its last one. It uses only the types of the
//! API, and it does not store values of nodes.
use crate::{AtomicFlag, Complete, Cost, Cover, End, Graph, Outcomes, memory::MemoryBudget};
use rand::{Rng, rngs::StdRng};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Edge {
    pub to: usize,
    pub spends: i32,
    pub needs: i32,
    pub covers: i32,
    pub ends: bool,
    pub scores: [i32; 4],
}

impl Edge {
    pub fn cost(&self) -> Cost {
        Cost::new(self.spends).needs(self.needs)
    }

    pub fn cover(&self) -> Cover {
        let end = if self.ends {
            End::Allowed
        } else {
            End::Forbidden
        };
        Cover::new(self.covers, end)
    }

    fn random(rng: &mut StdRng, nodes: usize, spends: i32) -> Self {
        let covers = rng.random_range(0..=3);
        Self {
            to: rng.random_range(0..nodes),
            spends,
            needs: spends.max(0) + rng.random_range(-4..=2).max(0),
            covers,
            ends: rng.random_bool(if covers > 0 { 0.9 } else { 0.2 }),
            scores: std::array::from_fn(|_| rng.random_range(-20..=20)),
        }
    }
}

/// The moves of each node. The root is node 0.
#[derive(Clone, Debug)]
pub struct Problem(pub Vec<Vec<Outcomes<Edge>>>);

/// What a walk did so far.
#[derive(Clone, Copy, Default)]
struct Walk {
    spent: i32,
    covered: i32,
    earned: i32,
    ended: bool,
}

/// The question that a cell answers.
#[derive(Clone, Copy, Debug)]
pub struct Question {
    pub complete: Complete,
    pub budget: i32,
    pub demand: i32,
    /// Which one of `Edge::scores` counts.
    pub score: usize,
}

impl Question {
    fn is_complete(self, walk: Walk) -> bool {
        let is_covered = walk.ended && walk.covered >= self.demand;
        match self.complete {
            Complete::WithLeftovers => is_covered,
            Complete::Exactly => is_covered && walk.spent == self.budget,
            Complete::Whenever => true,
        }
    }
}

impl Problem {
    pub fn random(rng: &mut StdRng, least_cost: i32) -> Self {
        let nodes = rng.random_range(1..=4);
        let moves = (0..nodes).map(|_| {
            let count = rng.random_range(0..=3);
            let mut edge = || {
                let spends = rng.random_range(least_cost..=3);
                Edge::random(rng, nodes, spends)
            };
            let moves = (0..count).map(|_| {
                let first = edge();
                match first.scores[3] % 3 {
                    0 => Outcomes::Worst([first, edge()]),
                    _ => Outcomes::Single(first),
                }
            });
            moves.collect()
        });
        Self(moves.collect())
    }

    /// The same problem with two copies of each node. Each move leads to one of the two copies.
    pub fn with_copies(&self, rng: &mut StdRng) -> Self {
        let count = self.0.len();
        let nodes = self.0.iter().chain(&self.0);
        let moves = nodes.map(|moves| {
            let moves = moves.iter().map(|outcomes| {
                outcomes.map(|edge| Edge {
                    to: edge.to + count * rng.random_range(0..2),
                    ..edge
                })
            });
            moves.collect()
        });
        Self(moves.collect())
    }

    /// The graph of a problem from `with_copies`. The edges do not say to which copy they lead.
    pub fn graph_of_copies(&self) -> Graph<usize, Edge> {
        let mut graph = self.graph();
        let parts = Arc::get_mut(&mut graph.parts);
        for edge in &mut parts.unwrap().edges[..] {
            edge.to %= self.0.len() / 2;
        }
        graph
    }

    pub fn graph(&self) -> Graph<usize, Edge> {
        let graph = Graph::explore(
            0,
            self.0.len(),
            &MemoryBudget::unlimited(),
            &AtomicFlag::new(),
            |node, out| {
                for &outcomes in &self.0[node] {
                    match outcomes {
                        Outcomes::Single(edge) => out.to(edge.to, edge),
                        Outcomes::Worst(pair) => out.worst_of(pair.map(|edge| (edge.to, edge))),
                    }
                }
            },
        );
        graph.expect("the limit is the number of nodes")
    }

    /// The best value of a walk from `node`, or `None` if no walk is complete.
    pub fn best(&self, node: usize, question: Question) -> Option<i32> {
        self.play(node, question, Walk::default())
    }

    /// The best value of a complete walk that begins with `walk` and is now in `node`.
    fn play(&self, node: usize, question: Question, walk: Walk) -> Option<i32> {
        let mut best = question.is_complete(walk).then_some(walk.earned);
        for &outcomes in &self.0[node] {
            let outcome = |edge: Edge| {
                let left = question.budget - walk.spent;
                if left < edge.spends || left < edge.needs {
                    return None;
                }
                let walk = Walk {
                    spent: walk.spent + edge.spends,
                    covered: walk.covered + edge.covers,
                    earned: walk.earned + edge.scores[question.score],
                    ended: edge.ends,
                };
                self.play(edge.to, question, walk)
            };
            let total = match outcomes {
                Outcomes::Single(edge) => outcome(edge),
                Outcomes::Worst([a, b]) => match (outcome(a), outcome(b)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    _ => None,
                },
            };
            best = match (best, total) {
                (Some(best), Some(total)) => Some(best.max(total)),
                (best, total) => best.or(total),
            };
        }
        best
    }

    /// The problem as `Graph::may_have_walk` sees it: every outcome is a move of its own, and a walk
    /// can end with every move.
    pub fn simplified(&self) -> Self {
        let moves = self.0.iter().map(|moves| {
            let edges = moves.iter().flat_map(Outcomes::as_slice);
            edges
                .map(|&edge| Outcomes::Single(Edge { ends: true, ..edge }))
                .collect()
        });
        Self(moves.collect())
    }

    /// Whether a walk from `node` can cover `missing`. Moves can cost nothing or give budget back. A
    /// walk that comes to the same place twice can leave out what it did in between, so `path` has the
    /// places so far.
    pub fn can_cover(
        &self,
        node: usize,
        left: i32,
        missing: i32,
        path: &mut Vec<(usize, i32, i32)>,
    ) -> bool {
        let place = (node, left, missing);
        if path.contains(&place) {
            return false;
        }
        path.push(place);
        let mut outcome = |edge: &Edge| {
            let missing = (missing - edge.covers).max(0);
            left >= edge.needs
                && (edge.ends && missing == 0
                    || self.can_cover(edge.to, left - edge.spends, missing, path))
        };
        let found = self.0[node].iter().any(|outcomes| match outcomes {
            Outcomes::Single(edge) => outcome(edge),
            Outcomes::Worst([a, b]) => outcome(a) && outcome(b),
        });
        path.pop();
        found
    }

    /// Every position that a walk from this one reads. A demand below 0 counts as 0.
    pub fn read_positions(
        &self,
        node: usize,
        budget: i32,
        demand: i32,
        read: &mut HashSet<(usize, i32, i32)>,
    ) {
        if !read.insert((node, budget, demand)) {
            return;
        }
        let is_possible = |edge: &&Edge| budget >= edge.needs && budget >= edge.spends;
        for outcomes in &self.0[node] {
            let edges = outcomes.as_slice();
            if edges.iter().all(|edge| is_possible(&edge)) {
                for edge in edges {
                    let missing = (demand - edge.covers).max(0);
                    self.read_positions(edge.to, budget - edge.spends, missing, read);
                }
            }
        }
    }

    /// Whether some cycle of `k` moves that `node` reaches spends less than `k * least`. `path` has the
    /// nodes so far and what was spent before each one, less `least` for each move.
    pub fn has_cheap_cycle(
        &self,
        node: usize,
        least: i32,
        spent: i32,
        path: &mut Vec<(usize, i32)>,
    ) -> bool {
        if let Some(&(_, before)) = path.iter().find(|&&(other, _)| other == node) {
            return spent < before;
        }
        path.push((node, spent));
        let edges = self.0[node].iter().flat_map(|outcomes| match outcomes {
            Outcomes::Single(edge) => vec![edge],
            Outcomes::Worst([a, b]) => vec![a, b],
        });
        let found = edges
            .into_iter()
            .any(|edge| self.has_cheap_cycle(edge.to, least, spent + edge.spends - least, path));
        path.pop();
        found
    }
}
