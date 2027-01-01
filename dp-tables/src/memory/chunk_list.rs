use super::{Buffer, Counted, MemoryBudget, OutOfMemory};

/// A list that grows without moving its items. A growing `Vec` holds its old and its new
/// buffer while it copies, and then up to half of the new one is unused.
///
/// Only the last chunk can have room for more items, and no chunk is empty.
pub struct ChunkList<T> {
    chunks: Vec<Buffer<T>>,
    /// The number of items in all chunks but the last.
    before: usize,
    memory: MemoryBudget,
}

impl<T: Counted> ChunkList<T> {
    pub fn new(memory: &MemoryBudget) -> Self {
        Self {
            chunks: Vec::new(),
            before: 0,
            memory: memory.clone(),
        }
    }

    const FIRST_CHUNK: usize = 16;
    const LARGEST_CHUNK: usize = 1 << 15;
    /// The number of chunks before the second one of the largest size.
    const GROWING_CHUNKS: usize = (Self::LARGEST_CHUNK / Self::FIRST_CHUNK).ilog2() as usize + 2;

    /// The index of the first item of a chunk. Each chunk is as large as all chunks before it, up
    /// to `LARGEST_CHUNK`.
    fn start(chunk: usize) -> usize {
        match chunk {
            0 => 0,
            _ if chunk < Self::GROWING_CHUNKS => Self::FIRST_CHUNK << (chunk - 1),
            _ => (chunk + 2 - Self::GROWING_CHUNKS) * Self::LARGEST_CHUNK,
        }
    }

    fn size(chunk: usize) -> usize {
        Self::start(chunk + 1) - Self::start(chunk)
    }

    pub fn capacity(&self) -> usize {
        Self::start(self.chunks.len())
    }

    /// The number of items for which there is memory after `add_chunk`.
    pub fn next_capacity(&self) -> usize {
        Self::start(self.chunks.len() + 1)
    }

    /// Whether `push` needs another chunk.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.chunks.last().is_none_or(Buffer::is_full)
    }

    pub fn memory(&self) -> &MemoryBudget {
        &self.memory
    }

    /// A list with one chunk of any size, which must not be empty. Only `count` and the methods that
    /// add an item can be used.
    #[cfg(test)]
    pub(crate) fn with_chunk(memory: &MemoryBudget, chunk: Buffer<T>) -> Self {
        Self {
            chunks: vec![chunk],
            ..Self::new(memory)
        }
    }

    /// Return the items and leave an empty list.
    #[must_use]
    pub fn take(&mut self) -> Self {
        let empty = Self::new(&self.memory);
        std::mem::replace(self, empty)
    }

    pub fn count(&self) -> usize {
        self.before + self.chunks.last().map_or(0, |last| last.len())
    }

    pub fn chunks(&self) -> impl Iterator<Item = &[T]> {
        self.chunks.iter().map(|chunk| &**chunk)
    }

    #[inline]
    pub fn get(&self, index: usize) -> &T {
        // A chunk of items without a size never gets full, so the items have other positions.
        const { assert!(size_of::<T>() > 0) };
        if index < Self::LARGEST_CHUNK {
            let chunk = (index / Self::FIRST_CHUNK).checked_ilog2();
            let chunk = chunk.map_or(0, |log| log as usize + 1);
            &self.chunks[chunk][index - Self::start(chunk)]
        } else {
            let chunk = index / Self::LARGEST_CHUNK + Self::GROWING_CHUNKS - 2;
            &self.chunks[chunk][index % Self::LARGEST_CHUNK]
        }
    }

    /// Panics if the list is full.
    #[inline]
    pub fn push(&mut self, item: T) {
        let last = self.chunks.last_mut();
        (last.expect("a list that is not full has a chunk")).push(item);
    }

    /// Get memory for more items. Panics if the list is not full.
    #[cold]
    pub fn add_chunk(&mut self) -> Result<(), OutOfMemory> {
        assert!(self.is_full(), "the last chunk has room");
        self.chunks.try_reserve(1)?;
        let chunk = self.memory.buffer(Self::size(self.chunks.len()))?;
        self.before = self.count();
        self.chunks.push(chunk);
        Ok(())
    }

    #[inline]
    pub fn push_or_grow(&mut self, item: T) -> Result<(), OutOfMemory> {
        if self.is_full() {
            self.add_chunk()?;
        }
        self.push(item);
        Ok(())
    }

    /// If there is not enough memory, the list keeps the items before the first one without room.
    pub fn extend(
        &mut self,
        mut items: impl ExactSizeIterator<Item = T>,
    ) -> Result<(), OutOfMemory> {
        while items.len() > 0 {
            if self.is_full() {
                self.add_chunk()?;
            }
            let last = (self.chunks.last_mut()).expect("a list that is not full has a chunk");
            last.extend(items.by_ref().take(last.room()));
        }
        Ok(())
    }

    /// Copy the items to one buffer. This frees each chunk after its items are copied.
    pub fn join(self) -> Result<Buffer<T>, OutOfMemory> {
        let mut all = self.memory.buffer(self.count())?;
        for mut chunk in self.chunks {
            all.extend(chunk.drain(..));
        }
        Ok(all)
    }

    /// Remove items without allocating memory. The others keep their order and move to the first
    /// chunks, and the empty chunks are freed.
    pub fn retain(&mut self, mut keep: impl FnMut(&T) -> bool) {
        let mut to = 0;
        for from in 0..self.chunks.len() {
            self.chunks[from].retain(&mut keep);
            while to < from {
                let (before, after) = self.chunks.split_at_mut(from);
                let (target, source) = (&mut before[to], &mut after[0]);
                let room = Self::size(to) - target.len();
                let moved = room.min(source.len());
                target.extend(source.drain(..moved));
                if target.len() < Self::size(to) {
                    break;
                }
                to += 1;
            }
        }
        self.chunks.truncate(to + 1);
        self.chunks.pop_if(|chunk| chunk.is_empty());
        self.before = Self::start(self.chunks.len().saturating_sub(1));
    }
}

#[test]
fn a_list_keeps_its_order_and_wastes_little() {
    // The list fills several chunks of the largest size.
    let total = 3 * ChunkList::<u32>::LARGEST_CHUNK as u32 + 5;
    const MOST: usize = 1 << 20;
    let filled = || {
        let memory = MemoryBudget::new(MOST);
        let mut list = ChunkList::new(&memory);
        for label in 0..total {
            list.push_or_grow(label).unwrap();
        }
        (list, memory)
    };
    let check = |list: &ChunkList<u32>, memory: &MemoryBudget, expected: &[u32]| {
        assert_eq!(list.count(), expected.len());
        assert!(list.chunks().flatten().eq(expected));
        assert!((0..expected.len()).all(|i| list.get(i) == &expected[i]));
        let bytes = MOST - memory.left();
        assert!(bytes <= size_of::<u32>() * (2 * expected.len()).max(16));
    };
    let (full, memory) = filled();
    check(&full, &memory, &(0..total).collect::<Vec<_>>());
    let keep: [fn(u32) -> bool; 6] = [
        |_| true,
        |_| false,
        |i| i % 3 == 0,
        |i| i < 40,
        |i| i > 90_000,
        |i| i.wrapping_mul(2_654_435_761) >> 31 == 0,
    ];
    for keep in keep {
        let (mut list, memory) = filled();
        list.retain(|&label| keep(label));
        let mut expected: Vec<u32> = (0..total).filter(|&label| keep(label)).collect();
        check(&list, &memory, &expected);
        for label in 0..100 {
            list.push_or_grow(label).unwrap();
            expected.push(label);
        }
        check(&list, &memory, &expected);
        list.extend(0..total).unwrap();
        expected.extend(0..total);
        check(&list, &memory, &expected);
    }
}
