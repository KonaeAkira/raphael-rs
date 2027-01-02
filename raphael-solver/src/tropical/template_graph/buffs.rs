//! Which buffs stand for others that have the same reduced state.
use super::{Craft, ReducedState, Template, explore::Explorer, numbers};
use crate::tropical::polyfill;
use dp_tables::memory::{Buffer, CountedMap, MemoryBudget, OutOfMemory};
use raphael_sim::{
    ActionImpl, Combo, Effects, GreatStrides, Innovation, MuscleMemory, SpecialQualityState,
    StellarSteadyHand, Veneration, WasteNot2,
};
use rayon::prelude::*;

/// Which values of a buff are enough if the reduced state leaves it out. See
/// `Explorer::representatives`.
pub(super) enum Enough {
    All,
    Last,
    /// Available and active.
    Perfection,
    /// None, and the most turns.
    MostTurns,
    /// The same, but only if the reduced state leaves out all values.
    MostTurnsIfHidden,
}

/// Indices in `BUFFS`.
pub(super) const MUSCLE_MEMORY: usize = 5;
pub(super) const PERFECTION: usize = 6;

pub(super) struct Buff {
    pub(super) most: u8,
    pub(super) with: fn(Effects, u8) -> Effects,
    /// Whether a craft that starts with these buffs can get the value.
    pub(super) can_be: fn(u8, &Effects) -> bool,
    pub(super) enough: Enough,
}

/// Every buff except Manipulation, which is part of the durability.
pub(super) const BUFFS: [Buff; 15] = {
    const fn turns(most: u8, with: fn(Effects, u8) -> Effects) -> Buff {
        Buff {
            most,
            with,
            can_be: |_, _| true,
            enough: Enough::All,
        }
    }
    [
        turns(polyfill::MOST_INNER_QUIET, Effects::with_inner_quiet),
        Buff {
            enough: Enough::MostTurnsIfHidden,
            ..turns(
                WasteNot2::EFFECT_SET_MASK.waste_not(),
                Effects::with_waste_not,
            )
        },
        Buff {
            enough: Enough::MostTurnsIfHidden,
            ..turns(
                Innovation::EFFECT_SET_MASK.innovation(),
                Effects::with_innovation,
            )
        },
        Buff {
            enough: Enough::MostTurnsIfHidden,
            ..turns(
                Veneration::EFFECT_SET_MASK.veneration(),
                Effects::with_veneration,
            )
        },
        Buff {
            enough: Enough::MostTurns,
            ..turns(
                GreatStrides::EFFECT_SET_MASK.great_strides(),
                Effects::with_great_strides,
            )
        },
        Buff {
            enough: Enough::MostTurns,
            ..turns(
                MuscleMemory::EFFECT_SET_MASK.muscle_memory(),
                Effects::with_muscle_memory,
            )
        },
        Buff {
            most: 2,
            with: |b, n| {
                b.with_trained_perfection_available(n == 1)
                    .with_trained_perfection_active(n == 2)
            },
            can_be: |n, initial| n == 0 || initial.trained_perfection_available(),
            enough: Enough::Perfection,
        },
        Buff {
            most: 1,
            with: |b, n| b.with_heart_and_soul_available(n == 1),
            can_be: |n, initial| n == 0 || initial.heart_and_soul_available(),
            enough: Enough::Last,
        },
        Buff {
            most: 1,
            with: |b, n| b.with_quick_innovation_available(n == 1),
            can_be: |n, initial| n == 0 || initial.quick_innovation_available(),
            enough: Enough::Last,
        },
        Buff {
            can_be: |n, initial| n == 0 || initial.heart_and_soul_available(),
            ..turns(1, |b, n| b.with_heart_and_soul_active(n == 1))
        },
        Buff {
            enough: Enough::Last,
            can_be: |n, initial| n <= initial.stellar_steady_hand_charges(),
            ..turns(u8::MAX, Effects::with_stellar_steady_hand_charges)
        },
        turns(
            StellarSteadyHand::EFFECT_SET_MASK.stellar_steady_hand(),
            Effects::with_stellar_steady_hand,
        ),
        turns(1, |b, n| b.with_expedience(n == 1)),
        turns(3, |b, n| {
            b.with_special_quality_state(SpecialQualityState::from_bits(n))
        }),
        Buff {
            // `play` ends every other combo.
            can_be: |n, _| n == Combo::None.into_bits() || n == Combo::SynthesisBegin.into_bits(),
            ..turns(3, |b, n| b.with_combo(Combo::from_bits(n)))
        },
    ]
};

/// How the function uses a buff in this craft.
pub(super) struct BuffUse {
    pub(super) values: Vec<u8>,
    /// How much more the reduced state of the start has for each value than without the buff.
    pub(super) credits: Vec<[i32; 3]>,
    /// Whether `representatives` can leave out values.
    pub(super) fewer: bool,
    /// Whether the reduced state already gives at least what one step can gain with the buff. A
    /// craft without it then has steps that are at least as good.
    pub(super) paid: bool,
    /// What `representatives` found in all reduced states so far.
    pub(super) found: Found,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Found {
    /// Whether the representatives do not have all values of the buff.
    pub(super) used_fewer: bool,
    /// Whether the function does not treat the buff everywhere as for the start of the craft.
    pub(super) uneven: bool,
}

pub(super) fn credit(with: ReducedState, without: ReducedState) -> [i32; 3] {
    let [with, without] = [with, without].map(numbers);
    std::array::from_fn(|k| with[k] - without[k])
}

/// Whether a craft with `credit` more in its reduced state is at least as good as one with `gain` more.
pub(super) fn gives(credit: [i32; 3], gain: [i32; 3]) -> bool {
    credit[0] >= gain[0] && credit[1] <= gain[1] && credit[2] >= gain[2]
}

/// A set of buffs that stands for others with the same reduced state, see `Explorer::representatives`.
#[derive(Clone, Copy)]
pub struct Representative {
    pub buffs: Effects,
    /// The reduced state of a craft that has only these buffs.
    pub(super) reduced: ReducedState,
}

/// What `Explorer::representatives` found for one reduced state.
struct Representatives {
    list: Buffer<Representative>,
    /// In the order of `BUFFS`.
    found: [Found; BUFFS.len()],
}

/// The representatives of all reduced states that an exploration has found.
pub(super) struct KnownRepresentatives {
    of_nodes: CountedMap<Effects, Buffer<Representative>>,
}

impl KnownRepresentatives {
    pub(super) fn new(memory: &MemoryBudget) -> Self {
        Self {
            of_nodes: CountedMap::new(memory),
        }
    }

    /// The representatives of `node`, which `find_representatives` must have added.
    pub(super) fn of(&self, node: Template) -> &[Representative] {
        let representatives = self.of_nodes.get(&node.buffs);
        representatives.expect("the representatives of every new node are known")
    }
}

/// What `Explorer::find_representatives` found out about all representatives so far.
pub(super) enum Prepared {
    Enough,
    /// Some buff now needs all of its values, so the graph so far misses moves.
    NeedsMoreValues,
}

impl<V: Fn(&Craft) -> ReducedState + Sync> Explorer<'_, V> {
    /// The sets of buffs that stand for all sets with the reduced state `node`. These are all
    /// values of the buffs that the reduced state leaves out, but for some buffs fewer are enough:
    /// - A craft that can still use Heart and Soul, Quick Innovation, Trained Perfection or more
    ///   charges has every move of one that cannot. This does not hold for Quick Innovation with
    ///   `backload_progress`, see `BuffUse::fewer`.
    /// - More turns of Muscle Memory or Great Strides are never worse.
    /// - The last turn of Waste Not, Innovation or Veneration is the same as any other one if the
    ///   reduced state never has them.
    ///
    /// `explore` starts again if the function does not treat a buff the same everywhere.
    fn representatives(
        &self,
        node: Effects,
        memory: &MemoryBudget,
    ) -> Result<Representatives, OutOfMemory> {
        // One place where the function is uneven is enough.
        let mut found = self.buffs.each_ref().map(|buff| Found {
            used_fewer: false,
            ..buff.found
        });
        let mut representatives = vec![node];
        let mut values = Vec::new();
        let uses = self.buffs.iter().zip(&mut found);
        for (buff, (of_buff, found)) in BUFFS.iter().zip(uses) {
            values.clear();
            values.extend(of_buff.values.iter().copied().filter(|&value| {
                let buffs = (buff.with)(node, value);
                buffs == node || self.constant(buffs).buffs == node
            }));
            if let [value] = values[..]
                && (buff.with)(node, value) == node
            {
                continue;
            }
            // `each_step` plays fewer steps for the representatives after the first one.
            found.used_fewer = values.len() > 1 && !matches!(buff.enough, Enough::All);
            if of_buff.fewer && of_buff.paid && values.contains(&0) {
                values.retain(|&value| value == 0);
            } else if of_buff.fewer {
                match buff.enough {
                    Enough::All => {}
                    Enough::Last => {
                        values.drain(..values.len().saturating_sub(1));
                    }
                    Enough::Perfection => {
                        if values.len() == 3 {
                            values.remove(0);
                        }
                    }
                    Enough::MostTurnsIfHidden if values.len() <= usize::from(buff.most) => {}
                    Enough::MostTurns | Enough::MostTurnsIfHidden => {
                        let most = values.last().copied();
                        values.retain(|&n| n == 0 || Some(n) == most);
                    }
                }
            }
            let count = representatives.len();
            for i in 0..count {
                let representative = representatives[i];
                representatives.extend(
                    values
                        .iter()
                        .map(|&value| (buff.with)(representative, value)),
                );
            }
            representatives.drain(..count);
        }
        // The function can leave out a buff only together with another one.
        let mut list = memory.buffer(representatives.len())?;
        list.extend(
            representatives
                .into_iter()
                .map(|buffs| self.representative(buffs)),
        );
        list.retain(|representative| representative.reduced.buffs == node);
        self.note_uneven(&list, &mut found);
        Ok(Representatives { list, found })
    }

    /// Notes the buffs of which `representatives` needs all values, because the function does not
    /// treat them the same way for `representatives` as for the start of the craft.
    fn note_uneven(&self, representatives: &[Representative], found: &mut [Found; BUFFS.len()]) {
        let mut others = Vec::new();
        let uses = self.buffs.iter().zip(found);
        for (buff, (of_buff, found)) in BUFFS.iter().zip(uses) {
            if found.uneven || matches!(buff.enough, Enough::All) {
                continue;
            }
            let reduce = |buffs, value| self.constant((buff.with)(buffs, value));
            // The value of this buff in a representative does not matter.
            others.clear();
            others.extend(
                representatives
                    .iter()
                    .map(|representative| (buff.with)(representative.buffs, 0)),
            );
            others.sort_unstable_by_key(|buffs| buffs.into_bits());
            others.dedup();
            let same = others.iter().all(|&buffs| {
                let none = reduce(buffs, 0);
                match buff.enough {
                    Enough::All => true,
                    Enough::Last | Enough::Perfection => of_buff
                        .values
                        .iter()
                        .filter(|&&value| value > 0)
                        .all(|&value| {
                            let here = reduce(buffs, value);
                            here.buffs == none.buffs
                                && credit(here, none) == of_buff.credits[usize::from(value)]
                        }),
                    Enough::MostTurns | Enough::MostTurnsIfHidden => {
                        let most = reduce(buffs, buff.most);
                        (1..buff.most).all(|value| reduce(buffs, value) == most)
                            && (!of_buff.paid
                                || credit(most, none) == of_buff.credits[usize::from(buff.most)])
                            && if most.buffs == none.buffs {
                                most.budget >= none.budget
                                    && most.needs <= none.needs
                                    && most.value >= none.value
                            } else {
                                matches!(buff.enough, Enough::MostTurns)
                                    && numbers(most) == numbers(none)
                            }
                    }
                }
            });
            if !same {
                found.uneven = true;
            }
        }
    }

    pub(super) fn find_representatives(
        &mut self,
        nodes: &[Template],
        known: &mut KnownRepresentatives,
        memory: &MemoryBudget,
    ) -> Result<Prepared, OutOfMemory> {
        let mut new: Vec<_> = nodes.iter().map(|node| node.buffs).collect();
        new.retain(|buffs| known.of_nodes.get(buffs).is_none());
        new.sort_unstable_by_key(|buffs| buffs.into_bits());
        new.dedup();
        if new.is_empty() {
            return Ok(Prepared::Enough);
        }
        let representatives = new
            .par_iter()
            .map(|&buffs| self.representatives(buffs, memory));
        let representatives: Vec<_> = representatives.collect::<Result<_, _>>()?;
        for (buffs, found) in new.into_iter().zip(representatives) {
            known.of_nodes.insert(buffs, found.list)?;
            for (buff, found) in self.buffs.iter_mut().zip(found.found) {
                buff.found.uneven |= found.uneven;
                buff.found.used_fewer |= found.used_fewer;
            }
        }
        let mut prepared = Prepared::Enough;
        for buff in &mut self.buffs {
            if buff.fewer && buff.found.used_fewer && buff.found.uneven {
                buff.fewer = false;
                prepared = Prepared::NeedsMoreValues;
            }
        }
        Ok(prepared)
    }
}
