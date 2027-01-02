//! Everything that grows with a graph comes from its `MemoryBudget`. This makes random tables and
//! compares, at every allocation, what is allocated with what the budget has given out. If a step has
//! allocated more, it prints the lines that hold the memory.
use dp_tables::{
    AtomicFlag, BuildError, Capped, Encoding, FourPoints, Graph, GraphBuilder, MoveStorage,
    Outcomes, Points, Scratch, all, done_if, from_root, memory::MemoryBudget,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    backtrace::Backtrace,
    cell::Cell,
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    sync::{
        Mutex, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

struct Meter;
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// The budget that the allocations are compared with.
static WATCHED: RwLock<Option<Watched>> = RwLock::new(None);
/// The most that was allocated and not counted since the start of the step.
static UNCOUNTED: AtomicUsize = AtomicUsize::new(0);
/// Whether to remember which line made each allocation.
static TRACE: AtomicBool = AtomicBool::new(false);
static SITES: Mutex<Option<Sites>> = Mutex::new(None);
thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

struct Watched {
    memory: MemoryBudget,
    limit: usize,
    /// What was allocated before.
    before: usize,
}

/// The live allocations of a traced case. `worst` has those that were not in a buffer when the most
/// memory was not counted.
#[derive(Default)]
struct Sites {
    live: HashMap<usize, (usize, Backtrace)>,
    step: &'static str,
    uncounted: usize,
    worst: HashMap<String, usize>,
}

/// The lines of this crate that the allocation comes from, the last call first.
fn site(trace: &Backtrace) -> String {
    let trace = trace.to_string();
    let lines = trace
        .lines()
        .filter_map(|line| line.split_once("at ./src/"));
    let lines: Vec<_> = (lines.map(|(_, line)| line.rsplit_once(':').map_or(line, |x| x.0)))
        .take(3)
        .collect();
    lines.join(" < ")
}

/// Run `f` unless this allocation comes from the meter itself.
fn once(f: impl FnOnce()) {
    if !INSIDE.replace(true) {
        f();
        INSIDE.set(false);
    }
}

unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let at = unsafe { System.alloc(layout) };
        once(|| {
            let live = LIVE.fetch_add(layout.size(), SeqCst) + layout.size();
            let watched = WATCHED.read().unwrap();
            let Some(Watched {
                memory,
                limit,
                before,
            }) = &*watched
            else {
                return;
            };
            let counted = limit - memory.left();
            let uncounted = live.saturating_sub(before + counted);
            UNCOUNTED.fetch_max(uncounted, SeqCst);
            if TRACE.load(SeqCst) {
                let mut sites = SITES.lock().unwrap();
                let sites = sites.as_mut().unwrap();
                let trace = Backtrace::force_capture();
                sites.live.insert(at as usize, (layout.size(), trace));
                if uncounted > sites.uncounted + sites.uncounted / 50 {
                    sites.uncounted = uncounted;
                    sites.worst.clear();
                    for (size, trace) in sites.live.values() {
                        let site = site(trace);
                        if !site.starts_with("memory.rs") {
                            *sites.worst.entry(site).or_default() += size;
                        }
                    }
                }
            }
        });
        at
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        once(|| {
            LIVE.fetch_sub(layout.size(), SeqCst);
            if TRACE.load(SeqCst) {
                SITES
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .live
                    .remove(&(at as usize));
            }
        });
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static METER: Meter = Meter;

/// Run one step of a case and add what it did not count to `steps`.
fn step<T>(steps: &mut Vec<(&'static str, usize)>, name: &'static str, f: impl FnOnce() -> T) -> T {
    let traced = SITES
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|sites| sites.step == name);
    TRACE.store(traced, SeqCst);
    UNCOUNTED.store(0, SeqCst);
    let result = f();
    TRACE.store(false, SeqCst);
    steps.push((name, UNCOUNTED.load(SeqCst)));
    result
}

#[derive(Clone, Copy, Debug)]
struct Case {
    seed: u64,
    nodes: u32,
    moves: u32,
    budget: u16,
    demand: u16,
    shared_moves: bool,
    everything: bool,
    amounts: usize,
    scratch: usize,
    merge: bool,
    limit: usize,
    batches: bool,
}

impl Case {
    fn random(seed: u64, size: u32) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        Self {
            seed,
            nodes: rng.random_range(1..=size),
            moves: rng.random_range(1..=12),
            budget: rng.random_range(1..=60),
            demand: rng.random_range(0..=600),
            shared_moves: rng.random(),
            everything: rng.random(),
            amounts: if rng.random() {
                1
            } else {
                rng.random_range(2..=8)
            },
            scratch: 1 << rng.random_range(8..=26),
            merge: rng.random(),
            limit: 1 << rng.random_range(10..=24),
            batches: rng.random(),
        }
    }

    /// The most bytes that a step may leave uncounted.
    fn slack(self) -> usize {
        // Each thread, and the one that waits for them, can have lists with the moves of one node.
        // `earns` needs the most, about 64 bytes for each move.
        let threads = std::thread::available_parallelism().map_or(1, usize::from) + 1;
        // `reserve` has a list with the buffers of the layers, which takes 40 bytes for each layer.
        SLACK + 64 * threads * self.moves as usize + 64 * usize::from(self.budget)
    }

    /// The moves of a node, which are all different. The first one makes every node reachable.
    fn moves(self, node: u32) -> Vec<(u32, Move)> {
        let mut rng = StdRng::seed_from_u64(self.seed << 32 | u64::from(node));
        let mut moves = Vec::with_capacity(self.moves as usize);
        for i in 0..self.moves {
            let to = if i == 0 {
                (node + 1) % self.nodes
            } else {
                rng.random_range(0..self.nodes)
            };
            let edge = Move {
                cost: rng.random_range(1..=9),
                cover: rng.random_range(0..=40),
                gain: rng.random_range(0..100),
            };
            if !moves.contains(&(to, edge)) {
                moves.push((to, edge));
            }
        }
        moves
    }

    fn explore(
        self,
        memory: &MemoryBudget,
        stop: &AtomicFlag,
    ) -> Result<Graph<u32, Move>, BuildError> {
        if self.batches {
            let mut graph = GraphBuilder::new(0, usize::MAX, memory, stop)?;
            while let Some(batch) = graph.next_batch() {
                batch.expand(|node| self.moves(node).into_iter().map(Outcomes::Single))?;
            }
            return Ok(graph.finish()?);
        }
        Graph::explore(0, usize::MAX, memory, stop, |node, out| {
            for (to, edge) in self.moves(node) {
                out.to(to, edge);
            }
        })
    }

    /// Take every step, or stop at the first one that the budget refuses.
    fn steps<C: Encoding>(
        self,
        cells: C,
        score: impl Fn(&Move) -> C::Score + Sync,
        memory: &MemoryBudget,
        steps: &mut Vec<(&'static str, usize)>,
    ) -> Result<(), BuildError> {
        let stop = AtomicFlag::new();
        let mut graph = step(steps, "explore", || self.explore(memory, &stop))?;
        if self.merge {
            graph = step(steps, "merge_equal", || graph.merge_equal())?;
        }
        let recurrence = step(steps, "max_plus", || {
            let domain = if self.everything {
                all(&graph)
            } else {
                from_root(&graph)
            };
            domain.budget(self.budget).demand(self.demand).max_plus(
                |moves, left, missing, value| {
                    moves.best(|a| {
                        let left = left - a.edge.cost;
                        let missing = missing.saturating_sub(a.edge.cover);
                        a.gain * (value(a.to, left, missing) + done_if(missing.is_zero()))
                    })
                },
            )
        })?;
        let recurrence = step(steps, "reach_group and node_order", || {
            recurrence
                .reach_group(|node| node % 7)?
                .node_order(|node| node % 5)
        })?;
        let scratch = Scratch {
            bytes: self.scratch,
            stop: &stop,
        };
        let shape = step(steps, "layout", || recurrence.layout(&scratch))?;
        let storage = if self.shared_moves {
            MoveStorage::SharedShape
        } else {
            MoveStorage::Own
        };
        let mut shape = step(steps, "move_storage", || shape.move_storage(storage))?;
        if self.everything {
            shape = step(steps, "stand_in", || shape.stand_in(|&node| node))?;
        }
        let plan = step(steps, "earns", || shape.earns(cells, &score))?;
        let amounts = NonZeroUsize::new(self.amounts).unwrap();
        let shared = step(steps, "share_budgets", || {
            plan.clone().share_budgets(amounts)
        })?;
        let reserved = step(steps, "reserve", || shared.reserve())?;
        let table = step(steps, "fill", || reserved.fill(&stop))?;
        drop(table);
        let mut table = step(steps, "into_growing", || plan.into_growing())?;
        let mut result = Ok(());
        for budget in [self.budget / 2, self.budget, self.budget / 3, self.budget] {
            step(steps, "shorten_to", || table.shorten_to(budget));
            result = step(steps, "extend_to", || table.extend_to(budget, &stop));
        }
        result
    }

    fn run(self, limit: usize) -> (Vec<(&'static str, usize)>, Result<(), BuildError>) {
        let memory = MemoryBudget::new(limit);
        let mut steps = Vec::with_capacity(32);
        *WATCHED.write().unwrap() = Some(Watched {
            memory: memory.clone(),
            limit,
            before: LIVE.load(SeqCst),
        });
        let result = match self.seed % 3 {
            0 => self.steps(Points, |a| a.gain, &memory, &mut steps),
            1 => self.steps(Capped { cap: 1000 }, |a| a.gain, &memory, &mut steps),
            _ => self.steps(FourPoints, |a| [a.gain; 4], &memory, &mut steps),
        };
        assert!(
            matches!(
                result,
                Ok(()) | Err(BuildError::NoWalk(_) | BuildError::Refused(_))
            ),
            "{result:?}"
        );
        assert_eq!(memory.left(), limit, "everything was freed");
        *WATCHED.write().unwrap() = None;
        (steps, result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Move {
    cost: i32,
    cover: i32,
    gain: i32,
}

/// The parts of each object, and what the threads need.
const SLACK: usize = 32 << 10;

#[test]
fn every_allocation_that_grows_is_counted() {
    // The first case also allocates what the threads keep.
    let _ = Case::random(0, 1000).run(usize::MAX);
    let mut most: BTreeMap<&str, usize> = BTreeMap::new();
    let mut worst: BTreeMap<&str, (usize, Case, usize)> = BTreeMap::new();
    let random = (0..600).map(|seed| Case::random(seed, [10, 100, 1000][seed as usize / 200]));
    // Many moves for each node, and many layers.
    let large = (0..6).map(|seed| Case {
        nodes: 1000,
        moves: if seed < 3 { 500 } else { 12 },
        budget: if seed < 3 { 20 } else { 1000 },
        demand: 200,
        scratch: 1 << 26,
        batches: seed % 2 == 0,
        ..Case::random(seed, 1000)
    });
    let large: Vec<_> = large.collect();
    for case in &large {
        let (steps, result) = case.run(usize::MAX);
        assert_eq!(result, Ok(()), "{case:?} does not take every step");
        let most = steps.iter().map(|&(_, uncounted)| uncounted).max();
        if case.budget == 1000 {
            let (most, slack) = (most.unwrap(), case.slack());
            assert!(
                slack < 4 * most,
                "{slack} bytes hide mistakes, {most} are enough"
            );
        }
    }
    for case in random.chain(large) {
        // The second budget is often too small.
        for limit in [usize::MAX, case.limit] {
            for (name, uncounted) in case.run(limit).0 {
                let most = most.entry(name).or_default();
                *most = uncounted.max(*most);
                let entry = worst.entry(name).or_insert((uncounted, case, limit));
                let over =
                    |uncounted: usize, case: Case| uncounted as isize - case.slack() as isize;
                if over(uncounted, case) > over(entry.0, entry.1) {
                    *entry = (uncounted, case, limit);
                }
            }
        }
    }
    let mut failed = false;
    for (name, (uncounted, case, limit)) in worst {
        println!(
            "{name:26} did not count up to {:8.1} KiB. Closest to its limit: {:8.1} of {:8.1} KiB",
            most[name] as f64 / 1024.,
            uncounted as f64 / 1024.,
            case.slack() as f64 / 1024.
        );
        if uncounted <= case.slack() {
            continue;
        }
        failed = true;
        println!("    {case:?}, limit {limit}");
        *SITES.lock().unwrap() = Some(Sites {
            step: name,
            ..Sites::default()
        });
        let _ = case.run(limit);
        let sites = SITES.lock().unwrap().take();
        let mut sites: Vec<_> = sites.unwrap().worst.into_iter().collect();
        sites.sort_by_key(|&(_, size)| std::cmp::Reverse(size));
        for (site, size) in sites.iter().take(5) {
            println!("    {:8.1} KiB  {site}", *size as f64 / 1024.);
        }
    }
    assert!(
        !failed,
        "a step allocates memory that the budget does not count"
    );
}
