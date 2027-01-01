//! Explores each reduced state once instead of each set of buffs.
use super::{
    Amounts, CP, Craft, DURABILITY, Losses, MOST_LOSSES, ReducedState, Steps, Template, Weights,
    numbers, play, round_up, weigh, weights_at,
};
use crate::{
    tropical::{
        bound_table::{Finished, FrozenBound},
        polyfill,
        state_block::States,
    },
    utils::maximum_muscle_memory_utilization,
};
use dp_tables::{
    AtomicFlag, BuildError, Capped, Estimate, Graph, GraphBuilder, Outcomes, Place, Plan, Position,
    Recurrence, Refusal, Scratch, Table as Filled,
    memory::{Buffer, Counted, CountedMap, MemoryBudget, OutOfMemory},
};
use raphael_sim::{
    Action, ActionImpl, Combo, Effects, GreatStrides, Innovation, MuscleMemory, Settings,
    SimulationState, SpecialQualityState, StellarSteadyHand, Veneration, WasteNot2,
};
use rayon::prelude::*;
use std::num::NonZeroUsize;
use tropical_algebra::number::Number;
use wide::{CmpGt, CmpLt, i32x8};

#[derive(Clone)]
pub struct Setup {
    pub settings: Settings,
    pub actions: Vec<&'static [Action]>,
    pub losses: Losses,
}

/// Which values of a buff are enough if the reduced state leaves it out. See `Explorer::sources`.
enum Enough {
    All,
    Last,
    /// Available and active.
    Perfection,
    /// None, and the most turns.
    MostTurns,
    /// The same, but only if the reduced state leaves out all values.
    MostTurnsIfHidden,
}

/// A table with more nodes is not built.
const NODE_LIMIT: usize = 1 << 20;
/// Indices in `BUFFS`.
const MUSCLE_MEMORY: usize = 5;
const PERFECTION: usize = 6;

struct Buff {
    most: u8,
    with: fn(Effects, u8) -> Effects,
    /// Whether a craft that starts with these buffs can get the value.
    can_be: fn(u8, &Effects) -> bool,
    enough: Enough,
}

/// Every buff except Manipulation, which is part of the durability.
const BUFFS: [Buff; 15] = {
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

/// A step in the units of the reduced state, before rounding.
#[derive(Clone, Copy)]
pub(super) struct Edge {
    pub cost: i32,
    pub cover: i32,
    pub earns: i32,
    pub can_end: bool,
}

/// A Contour action. Cost and minimum CP include the value of durability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PooledEdge {
    pub cost: i32,
    pub progress: i32,
    quality: i32,
    pub can_end: bool,
    pub min_cp: i32,
}

impl Edge {
    fn pool(self, step: i32, live: i32) -> PooledEdge {
        let cost = self.cost.div_euclid(step);
        PooledEdge {
            cost,
            progress: self.cover,
            quality: self.earns,
            can_end: self.can_end,
            min_cp: cost.max(live.div_euclid(step)),
        }
    }
}

impl PooledEdge {
    fn beats(&self, other: &Self) -> bool {
        self.cost <= other.cost
            && self.progress >= other.progress
            && self.quality >= other.quality
            && self.can_end >= other.can_end
    }
}

/// The buffs do not use the bits from this one on.
const LOSS_BITS: u32 = 48;

/// A move with one or two outcomes.
#[derive(Clone, Copy, Debug)]
struct Move {
    /// The nodes that the move leads to. They differ only in the loss.
    key: u64,
    /// These are equal if the move has one outcome.
    edges: [PooledEdge; 2],
}

impl Move {
    fn key(buffs: Effects, [a, b]: [u8; 2]) -> u64 {
        debug_assert!(buffs.into_bits() >> LOSS_BITS == 0);
        buffs.into_bits() | u64::from(a) << LOSS_BITS | u64::from(b) << (LOSS_BITS + 8)
    }

    fn outcomes(self) -> Outcomes<(Template, PooledEdge)> {
        let buffs = Effects::from_bits(self.key & ((1 << LOSS_BITS) - 1));
        let [a, b] = [LOSS_BITS, LOSS_BITS + 8].map(|bits| (self.key >> bits) as u8);
        let to = |loss| Template { buffs, loss };
        if a == b {
            Outcomes::Single((to(a), self.edges[0]))
        } else {
            Outcomes::Worst([(to(a), self.edges[0]), (to(b), self.edges[1])])
        }
    }

    fn beats(&self, other: &Self) -> bool {
        self.key == other.key
            && self.edges[0].beats(&other.edges[0])
            && self.edges[1].beats(&other.edges[1])
    }
}

/// `moves` must be sorted by `Move::key` and then by cost.
fn remove_beaten(moves: &mut Vec<Move>) {
    let mut group = 0;
    let mut kept = 0;
    for i in 0..moves.len() {
        let new = moves[i];
        if moves[group].key != new.key {
            group = kept;
        }
        if moves[group..kept].iter().any(|old| old.beats(&new)) {
            continue;
        }
        // Moves with the same cost come in any order. The new one cannot beat a cheaper one.
        let cheaper =
            moves[group..kept].partition_point(|old| old.edges[0].cost < new.edges[0].cost);
        let mut next = group + cheaper;
        for old in group + cheaper..kept {
            if !new.beats(&moves[old]) {
                moves[next] = moves[old];
                next += 1;
            }
        }
        moves[next] = new;
        kept = next + 1;
    }
    moves.truncate(kept);
}

pub(super) struct Explorer<'g, V> {
    pub(super) setup: &'g Setup,
    reduce: V,
    initial: Effects,
    weights: Weights,
    roomy: Settings,
    /// In the order of `BUFFS`.
    buffs: [BuffUse; BUFFS.len()],
}

/// How the function uses a buff in this craft.
struct BuffUse {
    values: Vec<u8>,
    /// How much more the reduced state of the start has for each value than without the buff.
    credits: Vec<[i32; 3]>,
    /// Whether `sources` can leave out values.
    fewer: bool,
    /// Whether the reduced state already gives at least what one step can gain with the buff. A
    /// craft without it then has steps that are at least as good.
    paid: bool,
    /// What `sources` found in all reduced states so far.
    found: Found,
}

#[derive(Clone, Copy, Default)]
struct Found {
    /// Whether the sources do not have all values of the buff.
    used_fewer: bool,
    /// Whether the function does not treat the buff everywhere as for the start of the craft.
    uneven: bool,
}

fn credit(with: ReducedState, without: ReducedState) -> [i32; 3] {
    let [with, without] = [with, without].map(numbers);
    std::array::from_fn(|k| with[k] - without[k])
}

/// Whether a craft with `credit` more in its reduced state is at least as good as one with `gain` more.
fn gives(credit: [i32; 3], gain: [i32; 3]) -> bool {
    credit[0] >= gain[0] && credit[1] <= gain[1] && credit[2] >= gain[2]
}

/// A set of buffs that stands for others with the same reduced state, see `Explorer::sources`.
#[derive(Clone, Copy)]
pub(super) struct SourceBuffs {
    pub buffs: Effects,
    /// The reduced state of a craft that has only these buffs.
    reduced: ReducedState,
}

/// What `Explorer::sources` found for one reduced state.
struct Sources {
    list: Buffer<SourceBuffs>,
    /// In the order of `BUFFS`.
    found: [Found; BUFFS.len()],
}

/// The sources of all reduced states that an exploration has found.
struct KnownSources {
    of_nodes: CountedMap<Effects, Buffer<SourceBuffs>>,
}

impl KnownSources {
    fn new(memory: &MemoryBudget) -> Self {
        Self {
            of_nodes: CountedMap::new(memory),
        }
    }

    /// The sources of `node`, which `find_sources` must have added.
    fn of(&self, node: Template) -> &[SourceBuffs] {
        let sources = self.of_nodes.get(&node.buffs);
        sources.expect("the sources of every new node are known")
    }
}

/// What `Explorer::find_sources` found out about all sources so far.
enum Prepared {
    Enough,
    /// Some buff now needs all of its values, so the graph so far misses moves.
    NeedsMoreValues,
}

impl<'g, V: Fn(&Craft) -> ReducedState + Sync> Explorer<'g, V> {
    pub(super) fn new(setup: &'g Setup, reduce: V) -> Self {
        let settings = &setup.settings;
        let initial = Effects::initial(settings);
        let mut buffs = BUFFS.each_ref().map(|buff| {
            let reduce = |value| reduce(&Craft::empty((buff.with)(initial, value)));
            let none = reduce(0);
            let uses = !matches!(buff.enough, Enough::All | Enough::MostTurnsIfHidden);
            let most = if uses { buff.most } else { 0 };
            let credits: Vec<_> = (0..=most)
                .map(|value| credit(reduce(value), none))
                .collect();
            // With `backload_progress`, the first progress takes these buffs away. A craft
            // without them then loses less, if the function values them.
            let one = (buff.with)(Effects::new(), 1);
            let is_taken = settings.backload_progress && one.strip_quality_effects() != one;
            let has_value = credits.iter().any(|credit| *credit != [0; 3]);
            let values = (0..=buff.most).filter(|&value| (buff.can_be)(value, &initial));
            BuffUse {
                values: values.collect(),
                credits,
                fewer: !(is_taken && has_value && matches!(buff.enough, Enough::Last)),
                paid: false,
                found: Found::default(),
            }
        });
        let weights = weights_at(&reduce, initial);
        buffs[MUSCLE_MEMORY].paid = {
            let gain = i32::from(maximum_muscle_memory_utilization(settings));
            let gain = weights.progress_left.map(|weight| -weight * gain);
            let credit = buffs[MUSCLE_MEMORY].credits.last();
            credit.is_some_and(|&credit| gives(credit, gain))
        };
        buffs[PERFECTION].paid = {
            let [_, available, active] = buffs[PERFECTION].credits[..] else {
                unreachable!("`BUFFS` has three values for Trained Perfection");
            };
            let gain = weights
                .durability
                .map(|weight| weight * polyfill::PERFECTION_UNITS);
            gives(available, active) && gives(active, gain)
        };
        Self {
            setup,
            initial,
            weights,
            reduce,
            // There is room for every cost. A repair cannot restore more than the real maximum allows,
            // see `polyfill::most_restored_units`.
            roomy: Settings {
                max_cp: CP as u16 + polyfill::TRICKS_OF_THE_TRADE_CP,
                max_durability: (DURABILITY as u16).saturating_add(
                    polyfill::DURABILITY_UNIT * polyfill::most_restored_units(settings),
                ),
                max_progress: u16::MAX,
                ..*settings
            },
            buffs,
        }
    }

    pub(super) fn root(&self) -> Template {
        Template {
            buffs: self.constant(self.initial).buffs,
            loss: 0,
        }
    }

    fn constant(&self, buffs: Effects) -> ReducedState {
        (self.reduce)(&Craft::empty(buffs))
    }

    pub(super) fn source(&self, buffs: Effects) -> SourceBuffs {
        let reduced = self.constant(buffs);
        SourceBuffs { buffs, reduced }
    }

    /// The node after a step without an action.
    pub(super) fn wait(&self, node: Template, buffs: Effects) -> Template {
        let after = buffs.tick_down().with_combo(Combo::None);
        let loss = if buffs.adversarial_guard_active() {
            node.loss
        } else {
            0
        };
        let buffs = self.constant(after).buffs;
        Template { buffs, loss }
    }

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
    fn sources(&self, node: Effects, memory: &MemoryBudget) -> Result<Sources, OutOfMemory> {
        // One place where the function is uneven is enough.
        let mut found = self.buffs.each_ref().map(|buff| Found {
            used_fewer: false,
            ..buff.found
        });
        let mut sources = vec![node];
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
            // `each_step` plays fewer steps for the sources after the first one.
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
            let count = sources.len();
            for source in 0..count {
                let source = sources[source];
                sources.extend(values.iter().map(|&value| (buff.with)(source, value)));
            }
            sources.drain(..count);
        }
        // The function can leave out a buff only together with another one.
        let mut list = memory.buffer(sources.len())?;
        list.extend(sources.into_iter().map(|buffs| self.source(buffs)));
        list.retain(|source| source.reduced.buffs == node);
        self.note_uneven(&list, &mut found);
        Ok(Sources { list, found })
    }

    /// Notes the buffs of which `sources` needs all values, because the function does not treat them the
    /// same way for `sources` as for the start of the craft.
    fn note_uneven(&self, sources: &[SourceBuffs], found: &mut [Found; BUFFS.len()]) {
        let mut others = Vec::new();
        let uses = self.buffs.iter().zip(found);
        for (buff, (of_buff, found)) in BUFFS.iter().zip(uses) {
            if found.uneven || matches!(buff.enough, Enough::All) {
                continue;
            }
            let reduce = |buffs, value| self.constant((buff.with)(buffs, value));
            // The value of this buff in a source does not matter.
            others.clear();
            others.extend(sources.iter().map(|source| (buff.with)(source.buffs, 0)));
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

    fn find_sources(
        &mut self,
        nodes: &[Template],
        known: &mut KnownSources,
        memory: &MemoryBudget,
    ) -> Result<Prepared, OutOfMemory> {
        let mut new: Vec<_> = nodes.iter().map(|node| node.buffs).collect();
        new.retain(|buffs| known.of_nodes.get(buffs).is_none());
        new.sort_unstable_by_key(|buffs| buffs.into_bits());
        new.dedup();
        if new.is_empty() {
            return Ok(Prepared::Enough);
        }
        let sources = new.par_iter().map(|&buffs| self.sources(buffs, memory));
        let sources: Vec<_> = sources.collect::<Result<_, _>>()?;
        for (buffs, found) in new.into_iter().zip(sources) {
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

    /// The graph of the nodes that the start of the craft can reach. `expand` returns the moves of a
    /// node.
    pub(super) fn explore<E: Counted + Send, R: IntoIterator<Item = Outcomes<(Template, E)>>>(
        &mut self,
        node_limit: usize,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        expand: impl Fn(&Self, Template, &[SourceBuffs]) -> R + Sync,
    ) -> Result<Graph<Template, E>, BuildError> {
        'again: loop {
            let mut sources = KnownSources::new(memory);
            let mut graph = GraphBuilder::new(self.root(), node_limit, memory, stop)?;
            while let Some(batch) = graph.next_batch() {
                match self.find_sources(batch.nodes(), &mut sources, memory)? {
                    Prepared::Enough => {}
                    Prepared::NeedsMoreValues => continue 'again,
                }
                batch.expand(|node| expand(self, node, sources.of(node)))?;
            }
            // `finish` needs memory to copy the graph.
            drop(sources);
            return Ok(graph.finish()?);
        }
    }

    pub(super) fn edges(&self, step: &MergedStep) -> [Edge; 2] {
        let edge = |change: &_| self.edge(step.from, step.to, change, step.can_end);
        let first = edge(&step.changes[0]);
        if step.is_pair() {
            [first, edge(&step.changes[1])]
        } else {
            [first; 2]
        }
    }

    fn edge(
        &self,
        from: ReducedState,
        to: ReducedState,
        change: &Amounts<i32>,
        can_end: bool,
    ) -> Edge {
        let weighed = weigh(&self.weights, *change);
        let [from, to] = [from, to].map(numbers);
        let [budget, needs, earns] = std::array::from_fn(|k| to[k] - from[k] + weighed[k]);
        Edge {
            cost: -budget,
            cover: -needs,
            earns,
            can_end,
        }
    }

    /// The moves of `node` that no other one beats, with their budgets in steps of `budget_step`.
    fn moves(
        &self,
        node: Template,
        sources: &[SourceBuffs],
        budget_step: i32,
    ) -> impl Iterator<Item = Outcomes<(Template, PooledEdge)>> + use<'g, V> {
        let live = self.least_live(node.buffs, sources);
        let stays = Move::key(node.buffs, [node.loss; 2]);
        let mut moves = Vec::with_capacity(self.setup.actions.len());
        self.each_step(node, sources, |step| {
            let edges = self.edges(step).map(|edge| edge.pool(budget_step, live));
            let key = Move::key(step.to.buffs, step.losses);
            // A repair can cost nothing. If it also changes nothing that the reduced state shows
            // then a walk does not need it.
            let first = edges[0];
            if key != stays || first.cost < 0 || first.progress > 0 || first.quality > 0 {
                moves.push(Move { key, edges });
            }
        });
        moves.sort_unstable_by_key(|m| (m.key, m.edges[0].cost));
        remove_beaten(&mut moves);
        moves.into_iter().map(Move::outcomes)
    }

    /// Calls `add` for the steps of the crafts that `sources` stands for. It leaves out some that
    /// are the same as a step of the first source.
    pub(super) fn each_step(
        &self,
        node: Template,
        sources: &[SourceBuffs],
        mut add: impl FnMut(&MergedStep),
    ) {
        let first = sources[0].buffs;
        // The sources that differ from the first one only in Trained Perfection and Muscle Memory.
        let [perfection, muscle_memory] = [PERFECTION, MUSCLE_MEMORY].map(|i| self.buffs[i].fewer);
        let like_first = |buffs: Effects| {
            let same = buffs.with_muscle_memory(first.muscle_memory());
            let same = same
                .with_trained_perfection_active(first.trained_perfection_active())
                .with_trained_perfection_available(first.trained_perfection_available());
            same == first
                && (perfection || Self::perfection(buffs) == Self::perfection(first))
                && (muscle_memory || buffs.muscle_memory() == first.muscle_memory())
        };
        for combo in &self.setup.actions {
            // Whether the combo reads Trained Perfection and Muscle Memory.
            let mut reads = [true; 2];
            for (i, &SourceBuffs { buffs, reduced }) in sources.iter().enumerate() {
                if i > 0
                    && like_first(buffs)
                    && (!reads[0] || Self::perfection(buffs) == Self::perfection(first))
                    && (!reads[1] || buffs.muscle_memory() == first.muscle_memory())
                {
                    continue;
                }
                let after = self.play(node, buffs, reduced, combo, &mut add);
                if let (0, Some(after)) = (i, after)
                    && sources.len() > 1
                {
                    reads = [
                        combo.contains(&Action::TrainedPerfection)
                            || i32::from(after.durability) < DURABILITY,
                        after.progress > 0 || combo.contains(&Action::MuscleMemory),
                    ];
                }
            }
        }
    }

    fn perfection(buffs: Effects) -> (bool, bool) {
        (
            buffs.trained_perfection_available(),
            buffs.trained_perfection_active(),
        )
    }

    fn play(
        &self,
        node: Template,
        buffs: Effects,
        from: ReducedState,
        combo: &[Action],
        mut add: impl FnMut(&MergedStep),
    ) -> Option<SimulationState> {
        let before = SimulationState {
            cp: CP as u16,
            durability: DURABILITY as u16,
            progress: 0,
            quality: 0,
            unreliable_quality: self.setup.losses.values()[usize::from(node.loss)],
            effects: buffs,
        };
        let after = play(&self.roomy, before, combo)?;
        let after_buffs = after.effects.with_manipulation(0);
        let cases = self.setup.losses.cases(after.unreliable_quality);
        let progress = i32::from(after.progress);
        // `roomy` can have less room than the real craft, because its durability must fit in `u16`.
        let restored = if after.durability == self.roomy.max_durability {
            polyfill::most_restored_units(&self.setup.settings).into()
        } else {
            (i32::from(after.durability) - DURABILITY) / 5
        };
        let units = restored + i32::from(after.effects.manipulation());
        let step = MergedStep {
            before: buffs,
            from,
            to: self.constant(after_buffs),
            after: after_buffs,
            losses: cases.map(|(loss, _)| loss),
            changes: cases.map(|(_, more)| {
                let quality = (i32::from(after.quality) + more).min(u16::MAX.into());
                let cp = i32::from(after.cp) - CP;
                Amounts {
                    cp,
                    durability: units,
                    progress_left: -progress,
                    quality,
                    quality_left: -quality,
                    steps_left: -(combo.len() as i32),
                }
            }),
            can_end: after.progress > 0,
        };
        add(&step);
        // Without enough durability, Groundwork makes half the progress and spends what is left.
        if combo[..] == [Action::Groundwork] && buffs.waste_not() == 0 {
            let mut short = step;
            for change in &mut short.changes {
                change.durability = -2;
                if after.progress != u16::MAX {
                    change.progress_left = -(progress / 2);
                }
            }
            add(&short);
        }
        Some(after)
    }
}

#[derive(Clone, Copy)]
pub(super) struct MergedStep {
    pub(super) before: Effects,
    from: ReducedState,
    pub(super) to: ReducedState,
    pub(super) after: Effects,
    pub(super) losses: [u8; 2],
    pub(super) changes: [Amounts<i32>; 2],
    pub(super) can_end: bool,
}

impl MergedStep {
    fn is_pair(&self) -> bool {
        self.losses[0] != self.losses[1]
    }
}

pub(in crate::tropical) type QualityRule =
    fn(
        &Graph<Template, PooledEdge>,
        u16,
        i32,
    ) -> Result<Recurrence<Template, PooledEdge>, BuildError>;

/// The graph with its budgets. The tables of all progress steps use the same one.
pub struct Merged<'g, V> {
    explorer: Explorer<'g, V>,
    budget_step: i32,
    quality: Recurrence<Template, PooledEdge>,
}

const NOTHING: SimulationState = SimulationState {
    cp: 0,
    durability: 0,
    progress: 0,
    quality: 0,
    unreliable_quality: 0,
    effects: Effects::new(),
};

/// More steps than any craft takes, for a table that does not count them.
const UNCOUNTED: i32 = 1000;

/// `steps_left` counts only for a table that counts steps.
fn craft(settings: &Settings, state: &SimulationState, steps_left: i32) -> Craft {
    // Manipulation cannot restore durability on the last step.
    let turns = i32::from(state.effects.manipulation()).min((steps_left - 1).max(0));
    Craft {
        buffs: state.effects.with_manipulation(0),
        cp: state.cp.into(),
        durability: i32::from(state.durability.div_ceil(5)) + 1 + turns,
        progress_left: i32::from(settings.max_progress) - i32::from(state.progress),
        quality: state.quality.into(),
        quality_left: i32::from(settings.max_quality) - i32::from(state.quality),
        steps_left,
    }
}

impl<'g, V: Fn(&Craft) -> ReducedState + Copy + Sync> Merged<'g, V> {
    pub fn new(
        setup: &'g Setup,
        reduce: V,
        budget_step: i32,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
        quality_with_cp_and_durability: QualityRule,
    ) -> Result<Self, BuildError> {
        let mut explorer = Explorer::new(setup, reduce);
        let settings = &setup.settings;
        let explored = explorer.explore(NODE_LIMIT, memory, stop, |explorer, node, sources| {
            explorer.moves(node, sources, budget_step)
        });
        let mut graph = explored?;
        // Only nodes that differ in their loss are often equal.
        if settings.adversarial {
            graph = graph.merge_equal()?;
        }
        let start = craft(settings, &SimulationState::new(settings), UNCOUNTED);
        let [pooled_cp, progress, _] = numbers(reduce(&start));
        let pooled_cp =
            u16::try_from(pooled_cp.div_euclid(budget_step)).map_err(|_| Refusal::TooLarge)?;
        let quality = quality_with_cp_and_durability(&graph, pooled_cp, progress)?
            .reach_group(|state| state.buffs.strip_quality_effects())?
            .node_order(|state| (state.loss, state.buffs.into_bits()))?;
        Ok(Self {
            explorer,
            budget_step,
            quality,
        })
    }

    /// Offer `accept` each whole table that fits in `bytes`, until it takes one. At most `most_shared`
    /// amounts of budget share their cells, and the first table shares none. `refusals` gets the
    /// reason for each table that is refused.
    pub fn whole_table<T>(
        &self,
        needs_step: i32,
        most_shared: NonZeroUsize,
        bytes: usize,
        stop: &AtomicFlag,
        refusals: &mut Vec<Refusal>,
        mut accept: impl FnMut(Planned<V>) -> Result<T, BuildError>,
    ) -> Result<Option<T>, BuildError> {
        let Explorer {
            setup,
            reduce,
            weights,
            ..
        } = self.explorer;
        let size = Steps {
            budget: self.budget_step,
            needs: needs_step,
        };
        let scratch = Scratch { bytes, stop };
        let cells = self.quality.layout_at(needs_step, &scratch)?;
        if cells.cell_bytes::<Capped>(most_shared)? > bytes {
            return Err(Refusal::TooLarge.into());
        }
        let cap = setup.settings.max_quality;
        let plan = cells.earns(Capped { cap }, |edge| edge.quality)?;
        for shared in (1..=most_shared.get()).filter_map(NonZeroUsize::new) {
            let cells = plan.clone().share_budgets(shared)?;
            let estimate = cells.estimate();
            if estimate.peak_bytes > bytes {
                refusals.push(Refusal::TooLarge);
                continue;
            }
            let planned = Planned {
                setup: setup.clone(),
                reduce,
                weights,
                size,
                cells,
                estimate,
            };
            if let Some(accepted) = accepted(accept(planned), refusals)? {
                return Ok(Some(accepted));
            }
        }
        Ok(None)
    }
}

impl<V: Fn(&Craft) -> ReducedState + Sync> Explorer<'_, V> {
    /// The least budget of a craft that can go on: 5 durability, and 5 that the last action overdraws.
    fn least_live(&self, node: Effects, sources: &[SourceBuffs]) -> i32 {
        let budgets = sources.iter().map(|source| source.reduced.budget);
        let least = budgets.fold(self.constant(node).budget, i32::min);
        least + 2 * self.weights.durability[0]
    }
}

/// `None` if the table is refused. Another one may still work, so `refusals` gets the reason.
pub fn accepted<T>(
    result: Result<T, BuildError>,
    refusals: &mut Vec<Refusal>,
) -> Result<Option<T>, BuildError> {
    match result {
        Ok(accepted) => Ok(Some(accepted)),
        Err(BuildError::Refused(refusal)) => {
            refusals.push(refusal);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub type BoxedView = Box<dyn Fn(&Craft) -> ReducedState + Send + Sync>;

/// `Table` before it is filled.
pub struct Planned<V> {
    setup: Setup,
    reduce: V,
    weights: Weights,
    size: Steps,
    cells: Plan<Template, Capped>,
    estimate: Estimate,
}

impl<V: Fn(&Craft) -> ReducedState> Planned<V> {
    /// The same plan with a type that has a name.
    pub fn boxed(self) -> Planned<BoxedView>
    where
        V: Send + Sync + 'static,
    {
        Planned {
            setup: self.setup,
            reduce: Box::new(self.reduce),
            weights: self.weights,
            size: self.size,
            cells: self.cells,
            estimate: self.estimate,
        }
    }

    pub fn estimate(&self) -> Estimate {
        self.estimate
    }

    pub fn fill(self, stop: &AtomicFlag) -> Result<Table<V>, BuildError> {
        Ok(Table {
            setup: self.setup,
            reduce: self.reduce,
            weights: self.weights,
            size: self.size,
            cells: self.cells.reserve()?.fill(stop)?,
        })
    }
}

pub struct Table<V> {
    setup: Setup,
    reduce: V,
    weights: Weights,
    size: Steps,
    cells: Filled<Template, Capped>,
}

/// A table with everything that is the same for all crafts with some buffs.
pub struct Frozen<'t, V> {
    table: &'t Table<V>,
    /// The reduced state of a craft that has only the buffs.
    constants: [i32; 3],
    /// The place of each of `Setup::losses`, or `None` if the table does not have it.
    places: [Option<Place>; MOST_LOSSES],
    losses: Losses,
}

/// Less than every bound.
pub const NO_WALK: i32 = -1;

impl<V: Fn(&Craft) -> ReducedState> Table<V> {
    /// Return `None` if the table has no crafts with these buffs.
    pub fn freeze(&self, effects: Effects) -> Option<Frozen<'_, V>> {
        let settings = &self.setup.settings;
        // `craft` adds the turns of Manipulation to the durability.
        let craft = craft(settings, &SimulationState { effects, ..NOTHING }, UNCOUNTED);
        let reduced = (self.reduce)(&craft);
        let buffs = reduced.buffs;
        let node_map = self.cells.node_map();
        let losses = self.setup.losses;
        let mut places = [None; MOST_LOSSES];
        for (loss, place) in (0..losses.count as u8).zip(&mut places) {
            *place =
                (node_map.find(&Template { buffs, loss })).and_then(|node| self.cells.place(node));
        }
        places.iter().any(Option::is_some).then(|| Frozen {
            table: self,
            constants: numbers(reduced),
            places,
            losses,
        })
    }

    /// The most quality that the craft can finish with, at most the maximum, or `NO_WALK`.
    pub fn upper(&self, state: SimulationState) -> i32 {
        let Setup {
            settings, losses, ..
        } = &self.setup;
        let ReducedState {
            buffs,
            budget,
            needs,
            value,
        } = (self.reduce)(&craft(settings, &state, UNCOUNTED));
        let budget = budget.div_euclid(self.size.budget);
        let demand = round_up(needs, self.size.needs);
        let [a, b] = losses.cases(state.unreliable_quality);
        let read = |(loss, more): (u8, i32)| {
            let most = i32::from(settings.max_quality);
            let node = self.cells.find(&Template { buffs, loss });
            let Some(place) = node.and_then(|node| self.cells.place(node)) else {
                return most;
            };
            let position = Position {
                node: place,
                budget,
                demand,
            };
            match self.cells.bound_at(position, NO_WALK) {
                NO_WALK => NO_WALK,
                earns => most.min(value + more + earns),
            }
        };
        if a == b {
            read(a)
        } else {
            read(a).min(read(b))
        }
    }
}

impl<V: Fn(&Craft) -> ReducedState> FrozenBound for Frozen<'_, V> {
    const FINISHED: Finished = Finished::Keep;

    /// `Table::upper` for crafts with the buffs.
    #[inline]
    fn upper(&self, states: States) -> i32x8 {
        let Table {
            setup,
            weights,
            size,
            cells,
            ..
        } = self.table;
        let most = i32::from(setup.settings.max_quality);
        // The reduced state is linear in these amounts, and `constants` has the rest.
        let amounts = Amounts {
            cp: states.cp,
            // This is negative for a craft that cannot pay, and its bound is not used.
            durability: (states.durability.at_least(0) + 4).quotient(5),
            progress_left: -states.progress,
            quality: states.quality,
            quality_left: -states.quality,
            steps_left: i32x8::ZERO,
        };
        let weighed = weigh(weights, amounts);
        let [budget, needs, value] = std::array::from_fn(|k| weighed[k] + self.constants[k]);
        let is_dead = budget.simd_lt(i32x8::ZERO);
        let budget = budget.at_least(0).quotient(size.budget);
        let budget = is_dead.blend(i32x8::splat(-1), budget).to_array();
        let demand = (needs.at_least(0) + (size.needs - 1))
            .quotient(size.needs)
            .to_array();
        if !states.unreliable_quality.simd_gt(i32x8::ZERO).any() {
            let Some(place) = self.places[0] else {
                return i32x8::splat(most);
            };
            let earns = i32x8::new(cells.upper8([place; 8], budget, demand, NO_WALK));
            let upper = (value + earns).min(i32x8::splat(most));
            return earns.simd_lt(i32x8::ZERO).blend(earns, upper);
        }
        let value = value.to_array();
        let read = |i: usize, place: Option<Place>, more: i32| {
            let Some(place) = place else {
                return most;
            };
            let position = Position {
                node: place,
                budget: budget[i],
                demand: demand[i],
            };
            match cells.bound_at(position, NO_WALK) {
                NO_WALK => NO_WALK,
                earns => most.min(value[i] + more + earns),
            }
        };
        let losses = states.unreliable_quality.to_array();
        i32x8::new(std::array::from_fn(|i| {
            let level = self.losses.level(losses[i]);
            let upper = read(i, self.places[level], 0);
            if i32::from(self.losses.values[level]) == losses[i] {
                return upper;
            }
            let more = losses[i] - i32::from(self.losses.values[level - 1]);
            upper.min(read(i, self.places[level - 1], more))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_restores_as_many_units_as_the_simulator() {
        use Action::*;
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        settings.allowed_actions = raphael_sim::ActionMask::all();
        settings.max_cp = 1000;
        for max_durability in (1..=80).chain([65_435, 65_440, 65_441, u16::MAX]) {
            settings.max_durability = max_durability;
            let setup = Setup {
                settings,
                actions: Vec::new(),
                losses: Losses::NONE_AND_ANY,
            };
            let reduce = |craft: &Craft| ReducedState {
                buffs: craft.buffs,
                budget: craft.durability,
                needs: 0,
                value: 0,
            };
            let explorer = Explorer::new(&setup, reduce);
            let units =
                |state: &SimulationState| reduce(&craft(&settings, state, UNCOUNTED)).budget;
            for durability in (1..=max_durability).take(40) {
                let mut state = SimulationState::new(&settings);
                state.durability = durability;
                for action in [MasterMend, ImmaculateMend, Manipulation, Observe] {
                    let after = play(&settings, state, &[action]).unwrap();
                    let mut found = None;
                    let node = explorer.root();
                    let from = explorer.constant(state.effects);
                    explorer.play(node, state.effects, from, &[action], |step| {
                        found = Some(step.changes[0].durability);
                    });
                    let restored = units(&after) - units(&state);
                    assert!(found.unwrap() >= restored, "{action:?} {state:?}");
                }
            }
        }
    }

    #[test]
    fn the_source_of_horizon_is_the_only_one() {
        use crate::{
            actions::{ActionCombo, FULL_SEARCH_ACTIONS},
            tropical::template_graph::horizon::{Axis, Terms},
        };
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        let all = raphael_sim::ActionMask::all().remove(Action::TrainedPerfection);
        let mut views = 0;
        for i in 0..64 {
            let has = |bit| i >> bit & 1 == 1;
            settings.allowed_actions = all;
            if has(0) {
                settings.allowed_actions = all
                    .remove(Action::HeartAndSoul)
                    .remove(Action::QuickInnovation);
            }
            settings.adversarial = has(1);
            settings.backload_progress = has(2);
            settings.stellar_steady_hand_charges = if has(3) { 3 } else { 0 };
            let axis = if has(4) {
                Axis::Progress
            } else {
                Axis::Quality
            };
            (settings.base_progress, settings.base_quality) =
                if has(5) { (100, 300) } else { (300, 100) };
            let setup = Setup {
                settings,
                actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
                losses: Losses::NONE_AND_ANY,
            };
            let terms = Terms::new(&settings, axis);
            let mut explorer = Explorer::new(&setup, |craft| terms.reduce(craft));
            let memory = MemoryBudget::unlimited();
            let explored = explorer
                .explore(
                    NODE_LIMIT,
                    &memory,
                    &AtomicFlag::new(),
                    |explorer, node, sources| {
                        let buffs: Vec<_> = sources.iter().map(|source| source.buffs).collect();
                        assert_eq!(buffs, [Terms::source(node.buffs, explorer.initial)]);
                        explorer.moves(node, sources, 1)
                    },
                )
                .unwrap();
            views += explored.node_count();
        }
        assert!(views > 10_000, "{views}");
    }

    /// The reduced state hides Great Strides. The number of its turns matters only with 10 Inner
    /// Quiet, which the first batches do not have, so the exploration starts again. The graph must
    /// be the same as if it had all sources from the start.
    #[test]
    fn exploring_starts_again_if_the_sources_are_not_enough() {
        use crate::{
            actions::{ActionCombo, FULL_SEARCH_ACTIONS},
            tropical::template_graph::horizon::{Axis, Terms},
        };
        const GREAT_STRIDES: usize = 4;
        let mut settings = crate::tropical::tests::settings(&[]).simulator_settings;
        settings.allowed_actions = raphael_sim::ActionMask::all();
        let setup = Setup {
            settings,
            actions: FULL_SEARCH_ACTIONS.map(ActionCombo::actions).to_vec(),
            losses: Losses::NONE_AND_ANY,
        };
        let terms = Terms::new(&settings, Axis::Quality);
        let reduce = |craft: &Craft| {
            let turns = craft.buffs.great_strides();
            let reduced = terms.reduce(craft);
            let credit = if craft.buffs.inner_quiet() < 10 {
                turns.min(1)
            } else {
                turns
            };
            ReducedState {
                buffs: reduced.buffs.with_great_strides(0),
                value: reduced.value + i32::from(credit),
                ..reduced
            }
        };
        let memory = MemoryBudget::new(1 << 30);
        let graph = |fewer| {
            let mut explorer = Explorer::new(&setup, reduce);
            assert!(explorer.buffs[GREAT_STRIDES].fewer);
            explorer.buffs[GREAT_STRIDES].fewer = fewer;
            let stop = AtomicFlag::new();
            let explored =
                explorer.explore(NODE_LIMIT, &memory, &stop, |explorer, node, sources| {
                    explorer.moves(node, sources, 1)
                });
            assert!(!explorer.buffs[GREAT_STRIDES].fewer);
            explored.unwrap()
        };
        let rows = |graph: &Graph<Template, PooledEdge>| -> Vec<_> {
            let rows = graph.nodes().map(|(&node, moves)| {
                let moves = moves.map(|both| both.map(|(&to, &edge)| (to, edge)));
                (node, moves.collect::<Vec<_>>())
            });
            rows.collect()
        };
        let [again, at_once] = [true, false].map(graph);
        assert!(again.node_count() > 100);
        assert_eq!(rows(&again), rows(&at_once));
        drop((again, at_once));
        assert_eq!(memory.left(), 1 << 30);
    }
}
