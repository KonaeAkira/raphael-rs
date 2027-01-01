//! The numbers of bytes are what the allocator counts. It counts each thread separately, because the
//! test harness and rayon can allocate at any time in other threads.
use dp_tables::{
    AtomicFlag, Graph, MoveStorage, Points, Scratch, all, memory::MemoryBudget, one_if,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Count;
thread_local! {
    static LIVE: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.set(LIVE.get().wrapping_add(layout.size()));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.set(LIVE.get().wrapping_sub(layout.size()));
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNT: Count = Count;

fn live() -> usize {
    LIVE.get()
}

/// The bytes that `f` allocates and does not free.
fn allocated<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = live();
    let result = f();
    (result, live() - before)
}

/// The bytes that the allocator counts in addition to the numbers, for a graph with this many nodes:
/// for two shapes, for two tables of each and for the graph.
fn uncounted(nodes: u32, storage: MoveStorage) -> [usize; 5] {
    let stop = AtomicFlag::new();
    let (graph, with_map) = allocated(|| {
        let graph = Graph::explore(
            0,
            1 << 20,
            &MemoryBudget::unlimited(),
            &stop,
            |node: u32, out| {
                for step in 1..=node % 5 + 1 {
                    out.to((node + step) % nodes, step);
                }
                out.worst_of([((node * 7 + 3) % nodes, 1), (0, 2)]);
            },
        );
        graph.unwrap()
    });
    assert_eq!(graph.node_count(), nodes as usize);
    let map = graph.node_map().bytes();
    let (exact, exact_bytes) = allocated(|| {
        let scratch = Scratch {
            bytes: 1 << 20,
            stop: &stop,
        };
        let recurrence =
            all(&graph)
                .budget(20)
                .demand(30)
                .max_plus(|moves, left, missing, value| {
                    moves.best(|a| {
                        let left = left - 1;
                        let missing = missing.saturating_sub(*a.edge as i32);
                        let done = left.is_zero() & missing.is_zero();
                        a.gain * (value(a.to, left, missing) + one_if(done))
                    })
                });
        let shape = recurrence.unwrap().layout(&scratch);
        shape.unwrap().move_storage(storage).unwrap()
    });
    let (free, free_bytes) = allocated(|| exact.stand_in(|&node| node).unwrap());
    let table = |shape: &dp_tables::Shape<u32, u32>| {
        let (table, bytes) = allocated(|| {
            let plan = shape.earns(Points, |&step| step as i32).unwrap();
            let mut table = plan.into_growing().unwrap();
            table.extend_to(20, &stop).unwrap();
            table.shorten_to(15);
            table
        });
        let uncounted = bytes - table.own_bytes();
        (table, uncounted)
    };
    let (first, first_table) = table(&exact);
    let (_second, second_table) = table(&free);
    assert!(first.table().shared_bytes() <= exact.bytes());
    let shapes = [
        exact_bytes - exact.bytes() - exact.cost_and_cover_bytes(),
        free_bytes - free.bytes(),
    ];
    drop((exact, free));
    // The tables keep the map.
    let before = live();
    let graph_bytes = graph.bytes();
    drop(graph);
    let freed = before - live();
    let map_bytes = with_map - freed;
    // The node map has one allocation of a constant size besides its places.
    assert!(map_bytes <= map + 100, "{map_bytes} {map}");
    [
        shapes[0],
        shapes[1],
        first_table,
        second_table,
        freed - graph_bytes,
    ]
}

/// What no number counts is the fixed part of each object, which does not depend on the graph.
#[test]
fn numbers_match_the_allocator() {
    // `install` runs everything in the only thread of the pool.
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build();
    pool.unwrap().install(|| {
        for storage in [MoveStorage::Own, MoveStorage::SharedShape] {
            // The first call also allocates what the threads keep.
            uncounted(100, storage);
            let small = uncounted(100, storage);
            let large = uncounted(20_000, storage);
            println!("{storage:?}: {small:?}");
            assert_eq!(small, large);
            assert!(small.iter().all(|&bytes| bytes < 400), "{small:?}");
        }
    });
}
