//! Two questions about one graph. Each node has the exact durability of a craft.
mod craft;

use craft::{Action, Effects, SETTINGS};
use dp_tables::memory::MemoryBudget;
use dp_tables::{
    AtomicFlag, Bound, BuildError, Cost, Cover, FourPoints, Graph, MayHaveWalk, Position, Scratch,
    Table, Transition, one,
};

/// Quality is left out, so Innovation does not matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Node {
    durability: i32,
    effects: Effects,
}

const START: Node = Node {
    durability: SETTINGS.max_durability,
    effects: Effects::START,
};

type Durability = Graph<Node, Action>;

fn explore(stop: &AtomicFlag) -> Result<Durability, BuildError> {
    Graph::explore(
        START,
        24_000,
        &MemoryBudget::unlimited(),
        stop,
        |from, out| {
            // A craft without durability is over.
            if from.durability <= 0 {
                return;
            }
            for (effects, action) in craft::actions(from.effects) {
                let to = Node {
                    durability: (from.durability - action.durability)
                        .clamp(0, SETTINGS.max_durability),
                    effects: Effects {
                        innovation: 0,
                        ..effects
                    },
                };
                out.to(to, action);
            }
        },
    )
}

/// Whether a macro of any length may finish the craft.
fn may_finish(graph: &Durability, stop: &AtomicFlag) -> Result<MayHaveWalk, BuildError> {
    let scratch = Scratch {
        bytes: 1 << 28,
        stop,
    };
    let start = Position {
        node: START,
        budget: SETTINGS.max_cp,
        demand: SETTINGS.max_progress,
    };
    graph.may_have_walk(start, &scratch, |_, action, _| {
        (
            Cost::new(action.cp),
            Cover::new(action.progress, action.end()),
        )
    })
}

/// The progress that a craft can still make in a number of steps. The table does not limit CP. It has
/// four prices for it instead, and each one gives a bound.
struct ProgressInSteps(Table<Node, FourPoints>);

impl ProgressInSteps {
    const CP_PRICES: [i32; 4] = [0, 11, 22, 45];

    fn build(graph: &Durability, most_steps: u16, stop: &AtomicFlag) -> Result<Self, BuildError> {
        let table = dp_tables::all(graph)
            .budget(most_steps)
            .max_plus(|actions, steps, progress| {
                one() + actions.best(|Transition { to, gain, .. }| gain * progress(to, steps - 1))
            })?
            .layout(&Scratch { bytes: 0, stop })?
            .earns(FourPoints, |action| {
                Self::CP_PRICES.map(|price| action.progress - price * action.cp)
            })?
            .reserve()?
            .fill(stop)?;
        Ok(Self(table))
    }

    /// `None` if the table does not have the craft.
    fn most_progress(&self, node: Node, cp: i32, steps: i32) -> Option<i32> {
        let position = Position {
            node,
            budget: steps,
            demand: 0,
        };
        let Bound::AtMost(scores) = self.0.bound(position) else {
            return None;
        };
        let bounds = scores.iter().zip(Self::CP_PRICES);
        bounds.map(|(score, price)| score + price * cp).min()
    }
}

fn main() -> Result<(), BuildError> {
    let stop = AtomicFlag::new();
    let graph = explore(&stop)?;
    println!("{:?}", may_finish(&graph, &stop)?);
    let table = ProgressInSteps::build(&graph, 30, &stop)?;
    println!("{:?}", table.most_progress(START, SETTINGS.max_cp, 30));
    Ok(())
}
