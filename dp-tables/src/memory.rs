//! A limit on the memory of a search. The large parts of the search take their memory from it.
use bytemuck::{Zeroable, allocation::try_zeroed_vec};
use rayon::prelude::*;
use std::{
    collections::TryReserveError,
    hash::Hash,
    ops::{Deref, DerefMut, RangeBounds},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
};

mod chunk_list;
mod counted_map;

pub use chunk_list::ChunkList;
pub use counted_map::CountedMap;

/// There is no memory, or the search needs more than its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

impl From<TryReserveError> for OutOfMemory {
    fn from(_: TryReserveError) -> Self {
        Self
    }
}

/// The memory that `items` has allocated for its items, without what the items allocate.
pub(crate) fn vec_bytes<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

/// The memory that is left for a search. All clones share it. What does not fit is refused.
#[derive(Clone, Debug)]
pub struct MemoryBudget(Arc<Limit>);

#[derive(Debug)]
struct Limit {
    left: AtomicUsize,
    /// Whether this limit has refused memory. A refusal of `whole` or of the allocator does not count.
    refused: AtomicBool,
    /// The budget that this one is a part of.
    whole: Option<MemoryBudget>,
}

impl MemoryBudget {
    pub fn new(bytes: usize) -> Self {
        Self::with_whole(bytes, None)
    }

    /// At most `bytes` of this budget, for one kind of work. Both budgets count what it takes.
    #[must_use]
    pub(crate) fn part(&self, bytes: usize) -> Self {
        Self::with_whole(bytes, Some(self.clone()))
    }

    fn with_whole(bytes: usize, whole: Option<Self>) -> Self {
        Self(Arc::new(Limit {
            left: AtomicUsize::new(bytes),
            refused: AtomicBool::new(false),
            whole,
        }))
    }

    /// A budget that refuses nothing. An allocation can still fail.
    pub fn unlimited() -> Self {
        Self::new(usize::MAX)
    }

    pub fn left(&self) -> usize {
        self.0.left.load(Relaxed)
    }

    pub(crate) fn has_refused(&self) -> bool {
        self.0.refused.load(Relaxed)
    }

    fn take(&self, bytes: usize) -> Result<(), OutOfMemory> {
        let Limit {
            left,
            refused,
            whole,
        } = &*self.0;
        left.fetch_update(Relaxed, Relaxed, |left| left.checked_sub(bytes))
            .map_err(|_| {
                refused.store(true, Relaxed);
                OutOfMemory
            })?;
        if let Some(whole) = whole {
            whole.take(bytes).inspect_err(|_| {
                left.fetch_add(bytes, Relaxed);
            })?;
        }
        Ok(())
    }

    fn give_back(&self, bytes: usize) {
        self.0.left.fetch_add(bytes, Relaxed);
        if let Some(whole) = &self.0.whole {
            whole.give_back(bytes);
        }
    }

    /// Call `free` until `bytes` are left. `free` returns an error if it cannot free anything.
    pub fn make_room(
        &self,
        bytes: usize,
        mut free: impl FnMut() -> Result<(), OutOfMemory>,
    ) -> Result<(), OutOfMemory> {
        while self.left() < bytes {
            free()?;
        }
        Ok(())
    }

    /// Count memory that is not in a `Buffer`, until the result is dropped.
    pub fn reserve(&self, bytes: usize) -> Result<Reservation, OutOfMemory> {
        let mut reservation = Reservation::empty(self);
        reservation.try_resize(bytes)?;
        Ok(reservation)
    }

    fn reserve_items<T>(&self, items: usize) -> Result<Reservation, OutOfMemory> {
        self.reserve(items.checked_mul(size_of::<T>()).ok_or(OutOfMemory)?)
    }

    /// An empty buffer for up to `capacity` items.
    pub fn buffer<T: Counted>(&self, capacity: usize) -> Result<Buffer<T>, OutOfMemory> {
        let items = self.list(capacity)?;
        Ok(Buffer { items })
    }

    /// An empty list for up to `capacity` items. Unlike a `Buffer`, its items can own memory that the
    /// budget does not count.
    pub(crate) fn list<T>(&self, capacity: usize) -> Result<Tracked<Vec<T>>, OutOfMemory> {
        let reservation = self.reserve_items::<T>(capacity)?;
        let mut items = Vec::new();
        items.try_reserve_exact(capacity)?;
        Ok(Tracked::new(items, reservation))
    }

    /// An empty map with room for this many keys.
    pub fn map<K: Counted + Eq + Hash, V: Counted>(
        &self,
        capacity: usize,
    ) -> Result<CountedMap<K, V>, OutOfMemory> {
        let mut map = CountedMap::new(self);
        map.try_reserve(capacity)?;
        Ok(map)
    }

    /// A buffer with `len` zeros. The operating system can write them when a thread first uses the
    /// memory.
    pub fn zeroed<T: Counted + Zeroable>(&self, len: usize) -> Result<Buffer<T>, OutOfMemory> {
        let reservation = self.reserve_items::<T>(len)?;
        let items = try_zeroed_vec(len).map_err(|()| OutOfMemory)?;
        let items = Tracked::new(items, reservation);
        Ok(Buffer { items })
    }

    /// A buffer with exactly these items.
    pub fn collect<T: Counted>(
        &self,
        items: impl ExactSizeIterator<Item = T>,
    ) -> Result<Buffer<T>, OutOfMemory> {
        let mut buffer = self.buffer(items.len())?;
        buffer.extend(items);
        Ok(buffer)
    }
}

/// A type whose values own no memory, or only memory that a `MemoryBudget` counts. The containers of
/// this module only take such items, so a `Buffer<Vec<u8>>` does not compile:
///
/// ```compile_fail,E0277
/// # use dp_tables::memory::{Buffer, MemoryBudget};
/// let lists: Buffer<Vec<u8>> = MemoryBudget::unlimited().buffer(1).unwrap();
/// ```
pub trait Counted {}
impl<T: Copy> Counted for T {}
impl<T: Counted> Counted for Buffer<T> {}

/// Bytes that were taken from a `MemoryBudget`. Dropping this gives them back. The default one has no
/// budget, so it cannot grow.
#[derive(Debug, Default)]
#[must_use]
pub struct Reservation {
    memory: Option<MemoryBudget>,
    bytes: usize,
}

impl Reservation {
    /// A reservation of 0 bytes, which `try_resize` can grow.
    pub fn empty(memory: &MemoryBudget) -> Self {
        Self {
            memory: Some(memory.clone()),
            bytes: 0,
        }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// If there is not enough memory, the reservation keeps its old size.
    pub fn try_resize(&mut self, bytes: usize) -> Result<(), OutOfMemory> {
        if bytes > self.bytes {
            self.memory()?.take(bytes - self.bytes)?;
        } else if let Some(memory) = &self.memory {
            memory.give_back(self.bytes - bytes);
        }
        self.bytes = bytes;
        Ok(())
    }

    fn memory(&self) -> Result<&MemoryBudget, OutOfMemory> {
        self.memory.as_ref().ok_or(OutOfMemory)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(memory) = &self.memory {
            memory.give_back(self.bytes);
        }
    }
}

/// A value and the reservation of its memory.
#[derive(Debug, Default)]
pub(crate) struct Tracked<T> {
    // Fields are dropped in this order, so the value is freed before the budget gets its bytes back.
    value: T,
    pub reservation: Reservation,
}

impl<T> Tracked<T> {
    pub fn new(value: T, reservation: Reservation) -> Self {
        Self { value, reservation }
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

/// Items in memory from a `MemoryBudget`. Only `push_or_grow` and `shrink_to_fit` change its capacity.
/// The other methods that add items panic if there is no room.
#[derive(Debug)]
pub struct Buffer<T> {
    items: Tracked<Vec<T>>,
}

impl<T> Default for Buffer<T> {
    fn default() -> Self {
        Self {
            items: Tracked::default(),
        }
    }
}

impl<T> Buffer<T> {
    pub fn bytes(&self) -> usize {
        self.items.reservation.bytes
    }

    #[inline]
    pub fn is_full(&self) -> bool {
        self.items.len() == self.items.capacity()
    }

    /// The number of items that the buffer can still take.
    fn room(&self) -> usize {
        self.items.capacity() - self.items.len()
    }

    fn assert_room(&self, more: usize) {
        let room = self.room();
        assert!(more <= room, "the buffer has room for {room} more items");
    }

    #[inline]
    pub fn push(&mut self, item: T) {
        // `Vec::push` has the same condition, so the compiler removes one of them.
        assert!(!self.is_full(), "the buffer has no room for another item");
        self.items.push(item);
    }

    #[inline]
    pub fn extend(&mut self, items: impl ExactSizeIterator<Item = T>) {
        let more = items.len();
        self.assert_room(more);
        // An iterator can have more items than it says.
        self.items.extend(items.take(more));
    }

    /// Add an item. If there is no room, first move the items to a buffer that is twice as large.
    #[inline]
    pub fn push_or_grow(&mut self, item: T) -> Result<(), OutOfMemory> {
        if self.is_full() {
            self.change_capacity((2 * self.items.len()).max(4))?;
        }
        self.items.push(item);
        Ok(())
    }

    /// Return the memory after the last item, if there is enough memory to move the items.
    pub fn shrink_to_fit(&mut self) {
        if self.items.len() < self.items.capacity() {
            // The buffer still has all of its items if it cannot shrink.
            let _ = self.change_capacity(self.items.len());
        }
    }

    #[cold]
    fn change_capacity(&mut self, capacity: usize) -> Result<(), OutOfMemory> {
        let mut items = self.items.reservation.memory()?.list(capacity)?;
        items.append(&mut self.items);
        self.items = items;
        Ok(())
    }

    pub fn par_extend(&mut self, items: impl IndexedParallelIterator<Item = T>)
    where
        T: Send,
    {
        self.assert_room(items.len());
        self.items.par_extend(items);
    }

    /// Drop the items after the first `len`, or add copies of `item` until there are `len`.
    pub fn resize(&mut self, len: usize, item: T)
    where
        T: Clone,
    {
        self.assert_room(len.saturating_sub(self.len()));
        self.items.resize(len, item);
    }

    pub fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.items.retain(keep);
    }

    pub fn drain(&mut self, range: impl RangeBounds<usize>) -> std::vec::Drain<'_, T> {
        self.items.drain(range)
    }
}

impl<'a, T> IntoIterator for &'a Buffer<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<T> Deref for Buffer<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T> DerefMut for Buffer<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::SeqCst;

    #[test]
    fn parts_are_freed_only_until_there_is_room() {
        for (bytes, left, result) in [
            (84, 3, Ok(())),
            (85, 2, Ok(())),
            (86, 1, Ok(())),
            (87, 1, Ok(())),
            (90, 0, Ok(())),
            (91, 0, Err(OutOfMemory)),
            (usize::MAX, 0, Err(OutOfMemory)),
        ] {
            let memory = MemoryBudget::new(90);
            // The least useful part is the last one.
            let mut parts: Vec<_> = [3, 2, 1].map(|bytes| memory.reserve(bytes)).into();
            let free = || parts.pop().map(drop).ok_or(OutOfMemory);
            assert_eq!(memory.make_room(bytes, free), result, "{bytes}");
            assert_eq!(parts.len(), left, "{bytes}");
        }
    }

    #[test]
    fn a_buffer_is_refused_until_another_one_is_dropped() {
        let memory = MemoryBudget::new(80);
        let first = memory.buffer::<u64>(7).unwrap();
        assert_eq!(memory.left(), 24);
        assert_eq!(memory.buffer::<u64>(4).unwrap_err(), OutOfMemory);
        assert_eq!(memory.buffer::<u64>(usize::MAX).unwrap_err(), OutOfMemory);
        assert_eq!(memory.zeroed::<u64>(3).unwrap()[..], [0; 3]);
        drop(first);
        assert_eq!(memory.left(), 80);
        memory.buffer::<u64>(10).unwrap();
    }

    #[test]
    fn a_growing_buffer_pays_for_the_old_and_the_new_items() {
        let memory = MemoryBudget::new(12 * 8);
        let mut buffer = memory.buffer::<u64>(0).unwrap();
        (0..8).for_each(|n| buffer.push_or_grow(n).unwrap());
        assert_eq!(memory.left(), 4 * 8);
        // This needs 16 more places while the 8 old ones are still there.
        assert_eq!(buffer.push_or_grow(8), Err(OutOfMemory));
        buffer.truncate(3);
        buffer.shrink_to_fit();
        assert_eq!(memory.left(), 9 * 8);
        assert_eq!(buffer[..], [0, 1, 2]);
    }

    #[test]
    fn both_budgets_count_what_a_part_takes() {
        let whole = MemoryBudget::new(10);
        let part = whole.part(6);
        assert_eq!(part.reserve(7).unwrap_err(), OutOfMemory);
        let first = part.reserve(4).unwrap();
        assert_eq!((part.left(), whole.left()), (2, 6));
        let other = whole.reserve(5).unwrap();
        assert_eq!(part.reserve(2).unwrap_err(), OutOfMemory);
        assert_eq!((part.left(), whole.left()), (2, 1));
        drop((first, other));
        assert_eq!((part.left(), whole.left()), (6, 10));
    }

    #[test]
    fn threads_never_have_more_than_the_budget() {
        let whole = MemoryBudget::new(100);
        let part = whole.part(60);
        let _other = whole.reserve(70).unwrap();
        let taken = AtomicUsize::new(0);
        let take = |i: usize| {
            let memory = if i.is_multiple_of(2) { &whole } else { &part };
            let bytes = i % 41;
            let Ok(_reservation) = memory.reserve(bytes) else {
                return 0;
            };
            // The bytes are subtracted here before they are given back, so `taken` is never too high.
            assert!(taken.fetch_add(bytes, SeqCst) + bytes <= 30);
            taken.fetch_sub(bytes, SeqCst);
            1
        };
        let granted: usize = (0..100_000).into_par_iter().map(take).sum();
        assert!(granted > 0 && granted < 100_000);
        assert_eq!((whole.left(), part.left()), (30, 60));
    }

    #[test]
    fn a_reservation_keeps_its_size_if_it_cannot_grow() {
        let memory = MemoryBudget::new(10);
        let mut reservation = memory.reserve(4).unwrap();
        reservation.try_resize(10).unwrap();
        assert_eq!(reservation.try_resize(11), Err(OutOfMemory));
        assert_eq!((reservation.bytes(), memory.left()), (10, 0));
        reservation.try_resize(3).unwrap();
        assert_eq!(memory.left(), 7);
        drop(reservation);
        assert_eq!(memory.left(), 10);
    }

    #[test]
    #[should_panic = "no room for another"]
    fn a_buffer_does_not_grow() {
        let mut buffer = MemoryBudget::new(8).buffer::<u64>(1).unwrap();
        buffer.push(1);
        buffer.push(2);
    }
}
