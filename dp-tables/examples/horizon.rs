//! Several tables for one number of steps. They have the same moves and other scores. The best walk
//! of one table proposes the prices of the next one.
mod craft;

use craft::{Action, Crafts, Effects, OVERDRAW, SETTINGS};
use dp_tables::memory::MemoryBudget;
use dp_tables::{
    AtomicFlag, BuildError, Graph, Growing, MoveStorage, Place, Points, Position, Refusal, Scratch,
    Shape, Transition, X8, one_if as done_if,
};

const MOST_STEPS: u16 = 60;
const LIMIT: usize = 1 << 30;
const MOST_TABLES: usize = 12;
/// The progress for one unit of demand.
const PROGRESS_STEP: i32 = 108;

fn demand(progress: i32) -> i32 {
    (progress.max(0) + PROGRESS_STEP - 1) / PROGRESS_STEP
}

/// The quality for one CP and for one point of durability.
///
/// The tables of this solver limit only the steps. They do not know how much CP and durability a craft
/// has. An action pays for both with quality instead, and a craft gets the same price for what it has
/// left. A craft that can pay for its actions never loses by this, so every pair of prices gives an
/// upper bound.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Prices {
    cp: i32,
    durability: i32,
}

impl Prices {
    fn score(self, action: &Action) -> i32 {
        action.quality - self.cp * action.cp - self.durability * action.durability
    }

    fn credit(self, cp: i32, durability: i32) -> i32 {
        self.cp * cp + self.durability * (durability + OVERDRAW)
    }
}

/// What a macro earns and costs in total.
#[derive(Clone, Copy, Debug, Default)]
struct Cut {
    quality: i32,
    cp: i32,
    durability: i32,
}

/// The prices of the next table, or `None` if there are no more. The solver finds the prices with the
/// least bound over all cuts with `tropical_algebra::simplex`. This example has a fixed list.
fn better_prices(cuts: &[Cut]) -> Option<Prices> {
    let list = [(5, 0), (10, 10), (5, 30)];
    let &(cp, durability) = list.get(cuts.len() - 1)?;
    Some(Prices { cp, durability })
}

struct PriceTable {
    prices: Prices,
    table: Growing<Effects, Points>,
}

struct Horizon {
    graph: Graph<Effects, Action>,
    exact: Shape<Effects, Action>,
    free_durability: Shape<Effects, Action>,
    tables: Vec<PriceTable>,
}

/// `None` if no macro with this number of steps finishes the craft.
fn build(steps: u16, stop: &AtomicFlag) -> Result<Option<Horizon>, BuildError> {
    let scratch = Scratch {
        bytes: LIMIT / 4,
        stop,
    };
    let graph = craft::graph(&MemoryBudget::new(LIMIT), stop)?;
    let most_demand = demand(SETTINGS.max_progress);
    let start = Position {
        node: Effects::START,
        budget: steps.into(),
        demand: most_demand,
    };
    let exact = dp_tables::all(&graph)
        .budget(MOST_STEPS)
        .demand(most_demand)
        .max_plus(|actions, steps, progress, quality| {
            actions.best(|Transition { to, edge, gain }| {
                let steps = steps - 1;
                let progress = progress.saturating_sub(demand(edge.progress));
                let can_stop = steps.is_zero() & progress.is_zero() & edge.can_end();
                gain * (quality(to, steps, progress) + done_if(can_stop))
            })
        })?
        .layout(&scratch)?
        .move_storage(MoveStorage::SharedShape)?;
    // Waste Not only saves durability. If durability is free, a craft without it is worth as much.
    let free_durability = exact.stand_in(|effects| Effects {
        waste_not: 0,
        ..*effects
    })?;

    let mut tables: Vec<PriceTable> = Vec::new();
    let mut cuts = Vec::new();
    let mut next = Some(Prices::default());
    while let Some(prices) = next
        && tables.len() < MOST_TABLES
    {
        let shape = if prices.durability == 0 {
            &free_durability
        } else {
            &exact
        };
        let mut table = match shape.earns(Points, |action| prices.score(action)) {
            Ok(plan) => plan.into_growing()?,
            // The earlier tables still work.
            Err(BuildError::Refused(Refusal::NoHeadroom)) if !tables.is_empty() => break,
            Err(error) => return Err(error),
        };
        table.extend_to(steps, stop)?;
        let Ok(walk) = table.best_walk(start) else {
            return Ok(None);
        };
        cuts.push(walk.edges(&graph).fold(Cut::default(), |cut, action| Cut {
            quality: cut.quality + action.quality,
            cp: cut.cp + action.cp,
            durability: cut.durability + action.durability,
        }));
        tables.push(PriceTable { prices, table });
        next = better_prices(&cuts);
    }
    Ok(Some(Horizon {
        graph,
        exact,
        free_durability,
        tables,
    }))
}

/// One set of effects in the tables. All tables of a shape have it in the same place.
struct Frozen<'a> {
    tables: &'a [PriceTable],
    exact: Place,
    free_durability: Place,
}

impl Horizon {
    /// The search calls this once for all crafts with the same effects. `None` if the tables say
    /// nothing about them.
    fn freeze(&self, effects: Effects) -> Option<Frozen<'_>> {
        let node = self.graph.find(&effects)?;
        Some(Frozen {
            tables: &self.tables,
            exact: self.exact.place(node)?,
            free_durability: self.free_durability.place(node)?,
        })
    }
}

impl Frozen<'_> {
    /// The most quality that each craft can finish with in this number of steps, or a negative number
    /// if it cannot finish. Stop as soon as every craft is below `needed`.
    fn most_quality(&self, crafts: &Crafts, steps: i32, needed: X8) -> X8 {
        let demands = crafts
            .progress
            .map(|progress| demand(SETTINGS.max_progress - progress));
        let mut least = [i32::MAX; 8];
        for PriceTable { prices, table } in self.tables.iter().rev() {
            let place = if prices.durability == 0 {
                self.free_durability
            } else {
                self.exact
            };
            // Low enough to stay negative with the credit, and far enough from `i32::MIN`.
            let cannot_finish = i32::MIN / 2;
            let scores = table.row(place, steps).upper8(demands, cannot_finish);
            for i in 0..8 {
                let credit = prices.credit(crafts.cp[i], crafts.durability[i]);
                least[i] = least[i].min(crafts.quality[i] + scores[i] + credit);
            }
            if (0..8).all(|i| least[i] < needed[i]) {
                break;
            }
        }
        least
    }
}

fn main() -> Result<(), BuildError> {
    let steps = 24;
    let Some(horizon) = build(steps, &AtomicFlag::new())? else {
        println!("no macro with {steps} steps finishes the craft");
        return Ok(());
    };
    let needed = [i32::from(SETTINGS.max_quality); 8];
    if let Some(frozen) = horizon.freeze(Effects::START) {
        println!(
            "{:?}",
            frozen.most_quality(&Crafts::START, steps.into(), needed)
        );
    }
    Ok(())
}
