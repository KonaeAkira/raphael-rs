//! A limit on the memory of a search. The search frees memory to stay within it.
use std::collections::{HashMap, TryReserveError};

/// The tables and labels of a search. Each search decides which part it can do without.
pub trait SearchMemory {
    fn bytes(&self) -> usize;

    /// Free the part that helps the search least. The search then can take longer, and it can find
    /// another result that is equally good. Return `None` if the search needs everything that is
    /// left.
    fn free_least_useful(&mut self) -> Option<()>;
}

/// There is no memory, or the search needs more than its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

impl From<TryReserveError> for OutOfMemory {
    fn from(_: TryReserveError) -> Self {
        Self
    }
}

/// The memory that `items` has allocated for its items, without what the items allocate.
pub fn vec_bytes<T>(items: &Vec<T>) -> usize {
    items.capacity() * size_of::<T>()
}

/// At least the memory that `map` has allocated for its entries, without what the entries allocate.
pub fn map_bytes<K, V, S>(map: &HashMap<K, V, S>) -> usize {
    // The map keeps an eighth of its places free, and has one more byte for each place.
    map.capacity().div_ceil(7) * 8 * (size_of::<(K, V)>() + 1)
}

/// The most memory that a search can use, in bytes.
#[derive(Clone, Copy, Debug)]
pub struct MemoryBudget(pub usize);

impl MemoryBudget {
    /// Free parts of `memory` until it fits in the budget together with `other` bytes.
    pub fn make_room(
        self,
        other: usize,
        memory: &mut impl SearchMemory,
    ) -> Result<(), OutOfMemory> {
        while other.saturating_add(memory.bytes()) > self.0 {
            memory.free_least_useful().ok_or(OutOfMemory)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes of the parts that can be freed, the least useful one first.
    struct Parts(Vec<usize>);

    impl SearchMemory for Parts {
        fn bytes(&self) -> usize {
            self.0.iter().sum()
        }

        fn free_least_useful(&mut self) -> Option<()> {
            (!self.0.is_empty()).then(|| {
                self.0.remove(0);
            })
        }
    }

    #[test]
    fn parts_are_freed_only_until_there_is_room() {
        let budget = MemoryBudget(90);
        for (other, left, result) in [
            (84, &[1, 2, 3][..], Ok(())),
            (85, &[2, 3], Ok(())),
            (86, &[3], Ok(())),
            (90, &[], Ok(())),
            (91, &[], Err(OutOfMemory)),
            (usize::MAX, &[], Err(OutOfMemory)),
        ] {
            let mut parts = Parts(vec![1, 2, 3]);
            assert_eq!(budget.make_room(other, &mut parts), result, "{other}");
            assert_eq!(parts.0, left, "{other}");
        }
    }
}
