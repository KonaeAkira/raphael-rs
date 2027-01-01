//! Explores each reduced state once instead of each set of buffs.
use super::{
    Amounts, CP, Craft, DURABILITY, Losses, ReducedState, Template, Weights, numbers, play, weigh,
    weights_at,
};
use crate::{tropical::polyfill, utils::maximum_muscle_memory_utilization};
use dp_tables::{
    AtomicFlag, BuildError, Graph, GraphBuilder, Outcomes,
    memory::{Buffer, Counted, CountedMap, MemoryBudget, OutOfMemory},
};
use raphael_sim::{
    Action, ActionImpl, Combo, Effects, GreatStrides, Innovation, MuscleMemory, Settings,
    SimulationState, SpecialQualityState, StellarSteadyHand, Veneration, WasteNot2,
};
use rayon::prelude::*;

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
pub(super) const NODE_LIMIT: usize = 1 << 20;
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
    pub(super) quality: i32,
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
    pub(super) reduce: V,
    initial: Effects,
    pub(super) weights: Weights,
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
    pub(super) fn moves(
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

impl<V: Fn(&Craft) -> ReducedState + Sync> Explorer<'_, V> {
    /// The least budget of a craft that can go on: 5 durability, and 5 that the last action overdraws.
    fn least_live(&self, node: Effects, sources: &[SourceBuffs]) -> i32 {
        let budgets = sources.iter().map(|source| source.reduced.budget);
        let least = budgets.fold(self.constant(node).budget, i32::min);
        least + 2 * self.weights.durability[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tropical::template_graph::table::{UNCOUNTED, craft};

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
