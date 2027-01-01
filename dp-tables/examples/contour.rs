//! One table over all lengths. The solver lists the tables that it would accept, the best one first,
//! and takes the first one that fits.
mod craft;

use craft::{
    Action, CANNOT_FINISH, Crafts, Effects, LEAST_DURABILITY, OVERDRAW, SETTINGS, Settings,
};
use dp_tables::memory::MemoryBudget;
use dp_tables::{
    AtomicFlag, BuildError, Capped, Place, Refusal, Reserved, Scratch, Table, Transition, X8,
    one_if as done_if,
};
use std::num::NonZeroUsize;

const LIMIT: usize = 1 << 30;

/// How this solver describes crafts and actions to its table.
///
/// CP and durability are one budget. The craft can then trade one for the other, which can only make
/// the bound higher. Progress is the demand, and quality is the score.
///
/// The budget and the demand of a craft round in its favour, and so do the cost of an action and the
/// demand that it covers. Every action of a real macro then has a move in the table.
#[derive(Clone, Copy)]
struct Terms {
    /// The progress for one unit of demand.
    progress_step: i32,
}

impl Terms {
    /// The CP for one unit of budget.
    const CP_STEP: i32 = 2;
    /// The CP for one point of durability. The solver leaves actions that restore durability out of its
    /// graph, so there this must not be more than the cheapest of them costs for each point.
    const DURABILITY_IN_CP: i32 = 2;

    fn pooled(cp: i32, durability: i32) -> i32 {
        cp + durability * Self::DURABILITY_IN_CP
    }

    fn budget(cp: i32, durability: i32) -> i32 {
        let pooled = Self::pooled(cp, durability + OVERDRAW);
        (pooled + Self::CP_STEP - 1).div_euclid(Self::CP_STEP)
    }

    fn cost(action: &Action) -> (i32, i32) {
        let spends = Self::pooled(action.cp, action.durability);
        let needs = Self::pooled(action.cp.max(0), LEAST_DURABILITY + OVERDRAW);
        (
            spends.div_euclid(Self::CP_STEP),
            needs.div_euclid(Self::CP_STEP),
        )
    }

    fn demand(self, progress: i32) -> i32 {
        (progress.max(0) + self.progress_step - 1) / self.progress_step
    }
}

struct Contour {
    terms: Terms,
    table: Table<Effects, Capped>,
}

/// A table that has its memory.
struct Fitting {
    terms: Terms,
    reserved: Reserved<Effects, Capped>,
}

/// The graph and the other plans are gone when this returns, so the fill does not compete with them
/// for memory.
fn reserve(settings: &Settings, stop: &AtomicFlag) -> Result<Option<Fitting>, BuildError> {
    let scratch = Scratch { bytes: LIMIT, stop };
    let pooled_cp = Terms::budget(settings.max_cp, settings.max_durability);
    let pooled_cp = u16::try_from(pooled_cp).map_err(|_| Refusal::TooLarge)?;
    let graph = craft::graph(&MemoryBudget::new(LIMIT), stop)?;
    let quality = dp_tables::from_root(&graph)
        .budget(pooled_cp)
        .fill_order(|effects, cp| cp + effects.refund_left())
        .demand(settings.max_progress)
        .max_plus(|actions, cp, progress, quality| {
            actions.best(|Transition { to, edge, gain }| {
                let (cost, min_cp) = Terms::cost(edge);
                let cp = cp.require(min_cp) - cost;
                let progress = progress.saturating_sub(edge.progress);
                let can_stop = progress.is_zero() & edge.can_end();
                gain * (quality(to, cp, progress) + done_if(can_stop))
            })
        })?
        .reach_group(|effects| Effects {
            innovation: 0,
            ..*effects
        })?
        .node_order(|effects| *effects)?;

    let mut refused: Vec<Refusal> = Vec::new();
    for terms in [108, 225, 450].map(|progress_step| Terms { progress_step }) {
        let cells = Capped {
            cap: settings.max_quality,
        };
        let plan = quality
            .layout_at(terms.progress_step, &scratch)
            .and_then(|shape| shape.earns(cells, |action| action.quality));
        let plan = match plan {
            Ok(plan) => plan,
            Err(BuildError::Refused(refusal)) => {
                refused.push(refusal);
                continue;
            }
            Err(error) => return Err(error),
        };
        for amounts in [1, 2, 3].map(|amounts| NonZeroUsize::new(amounts).expect("not 0")) {
            let plan = match plan.clone().share_budgets(amounts) {
                Ok(plan) => plan,
                Err(error) => {
                    refused.push(error.into());
                    continue;
                }
            };
            if plan.estimate().peak_bytes > LIMIT {
                refused.push(Refusal::TooLarge);
                continue;
            }
            match plan.reserve() {
                Ok(reserved) => return Ok(Some(Fitting { terms, reserved })),
                Err(error) => refused.push(error.into()),
            }
        }
    }
    println!("no table fits: {refused:?}");
    Ok(None)
}

impl Contour {
    fn build(settings: &Settings, stop: &AtomicFlag) -> Result<Option<Self>, BuildError> {
        let Some(Fitting { terms, reserved }) = reserve(settings, stop)? else {
            return Ok(None);
        };
        let table = reserved.fill(stop)?;
        Ok(Some(Self { terms, table }))
    }

    /// The search calls this once for all crafts with the same effects.
    fn freeze(&self, effects: Effects) -> Frozen<'_> {
        Frozen {
            contour: self,
            place: (self.table.find(&effects)).and_then(|node| self.table.place(node)),
        }
    }
}

struct Frozen<'a> {
    contour: &'a Contour,
    place: Option<Place>,
}

impl Frozen<'_> {
    /// The most quality that each craft can finish with, or `CANNOT_FINISH`.
    fn most_quality(&self, crafts: &Crafts) -> X8 {
        let Contour { terms, table } = self.contour;
        let most = i32::from(SETTINGS.max_quality);
        let Some(place) = self.place else {
            return [most; 8];
        };
        let budgets = std::array::from_fn(|i| Terms::budget(crafts.cp[i], crafts.durability[i]));
        let demands = crafts
            .progress
            .map(|p| terms.demand(SETTINGS.max_progress - p));
        let earns = table.upper8([place; 8], budgets, demands, CANNOT_FINISH);
        std::array::from_fn(|i| match earns[i] {
            CANNOT_FINISH => CANNOT_FINISH,
            more => most.min(crafts.quality[i] + more),
        })
    }
}

fn main() -> Result<(), BuildError> {
    let contour = Contour::build(&SETTINGS, &AtomicFlag::new())?;
    if let Some(contour) = contour {
        println!(
            "{:?}",
            contour.freeze(Effects::START).most_quality(&Crafts::START)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft::{LEAST_DURABILITY as LEAST, actions};
    use rand::{Rng, SeedableRng, rngs::StdRng};

    #[derive(Clone, Copy, Debug)]
    struct Craft {
        effects: Effects,
        cp: i32,
        durability: i32,
        progress: i32,
        quality: i32,
    }

    impl Craft {
        const START: Self = Self {
            effects: Effects::START,
            cp: SETTINGS.max_cp,
            durability: SETTINGS.max_durability,
            progress: 0,
            quality: 0,
        };

        fn is_finished(&self) -> bool {
            self.progress >= SETTINGS.max_progress
        }

        /// The craft after an action, or `None` if the action is not possible or breaks the craft.
        fn play(&self, effects: Effects, action: Action) -> Option<Self> {
            let after = Self {
                effects,
                cp: (self.cp - action.cp).min(SETTINGS.max_cp),
                durability: self.durability - action.durability,
                progress: self.progress + action.progress,
                quality: self.quality + action.quality,
            };
            // The last action can cost more durability than is left.
            (after.cp >= 0 && (after.durability >= LEAST || after.is_finished())).then_some(after)
        }

        fn upper(&self, contour: &Contour) -> i32 {
            let crafts = Crafts {
                cp: [self.cp; 8],
                durability: [self.durability; 8],
                progress: [self.progress; 8],
                quality: [self.quality; 8],
            };
            contour.freeze(self.effects).most_quality(&crafts)[0]
        }
    }

    /// The crafts of a random legal macro, or `None` if it does not finish.
    fn random_macro(rng: &mut StdRng) -> Option<Vec<Craft>> {
        let mut crafts = vec![Craft::START];
        // Without this weight, almost no macro has enough progress.
        let weight = rng.random_range(1..=20);
        loop {
            let craft = crafts.last().expect("a macro has a first craft");
            if craft.is_finished() {
                return Some(crafts);
            }
            let effects = craft.effects;
            let useful = |next: &Effects, action: &Action| {
                if effects.waste_not == 0 {
                    next.waste_not == 4
                } else if effects.veneration == 0 {
                    next.veneration == 4
                } else {
                    action.progress > 0
                }
            };
            let next = (actions(effects).into_iter()).filter_map(|(next, action)| {
                let weight = if useful(&next, &action) { weight } else { 1 };
                Some((craft.play(next, action)?, weight))
            });
            let next: Vec<_> = next.collect();
            let sum: u32 = next.iter().map(|&(_, weight)| weight).sum();
            if sum == 0 {
                return None;
            }
            let mut at = rng.random_range(0..sum);
            let (craft, _) = next.into_iter().find(|&(_, weight)| {
                let is_here = at < weight;
                at = at.saturating_sub(weight);
                is_here
            })?;
            crafts.push(craft);
        }
    }

    /// At every step of a legal macro, the bound must be at least the quality that the macro ends with.
    #[test]
    fn legal_macros_fit() {
        let contour = Contour::build(&SETTINGS, &AtomicFlag::new()).unwrap();
        let contour = contour.expect("a table fits");
        let mut rng = StdRng::seed_from_u64(1);
        // The macros whose last action costs more durability than is left.
        let mut overdrawn = 0;
        for _ in 0..10_000 {
            let crafts = std::iter::repeat_with(|| random_macro(&mut rng));
            let crafts = crafts.flatten().next().expect("some macro finishes");
            let (last, unfinished) = crafts.split_last().expect("a macro has a first craft");
            let quality = last.quality.min(SETTINGS.max_quality.into());
            for craft in unfinished {
                assert!(contour.freeze(craft.effects).place.is_some());
                let upper = craft.upper(&contour);
                assert!(upper >= quality, "{upper} < {quality} {craft:?} {last:?}");
            }
            overdrawn += usize::from(last.durability < 0);
        }
        println!("{overdrawn} macros cost more durability than is left");
        assert!(overdrawn > 100);
    }
}
