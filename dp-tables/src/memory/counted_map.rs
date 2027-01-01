use super::{Counted, MemoryBudget, OutOfMemory, Reservation, Tracked};
use rustc_hash::FxHashMap;
use std::{hash::Hash, mem};

/// A hash map whose memory a budget counts. Like a `Buffer`, it grows only if the caller asks for that.
#[derive(Debug)]
pub struct CountedMap<K, V> {
    entries: Tracked<FxHashMap<K, V>>,
}

impl<K, V> CountedMap<K, V> {
    pub fn new(memory: &MemoryBudget) -> Self {
        Self {
            entries: Tracked::new(FxHashMap::default(), Reservation::empty(memory)),
        }
    }

    /// The number of entries.
    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// At least the memory of the map, without what the keys and values allocate.
    pub fn bytes(&self) -> usize {
        self.entries.reservation.bytes()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &V)> + Clone {
        self.entries.iter()
    }

    #[inline]
    fn is_full(&self) -> bool {
        self.entries.len() == self.entries.capacity()
    }
}

impl<K: Counted + Eq + Hash, V: Counted> CountedMap<K, V> {
    #[inline]
    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    /// Make room for `more` keys.
    #[inline]
    pub fn try_reserve(&mut self, more: usize) -> Result<(), OutOfMemory> {
        if self.entries.capacity() - self.entries.len() < more {
            self.grow(more)?;
        }
        Ok(())
    }

    #[cold]
    fn grow(&mut self, more: usize) -> Result<(), OutOfMemory> {
        let Tracked {
            value: entries,
            reservation,
        } = &mut self.entries;
        let needed = entries.len().checked_add(more).ok_or(OutOfMemory)?;
        // The map moves its entries to a new allocation and then frees the old one.
        let larger = (reservation.memory()?).reserve(map_bytes::<K, V>(needed))?;
        entries.try_reserve(more)?;
        *reservation = larger;
        Ok(())
    }

    /// Set the value of `key`, and return the old one.
    ///
    /// # Panics
    ///
    /// Panics if the map has no room for a new key.
    #[inline]
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        // `HashMap::insert` makes a full map larger, even if it has the key.
        if self.is_full() {
            let old = self.entries.get_mut(&key);
            let old = old.expect("the map has no room for another key");
            return Some(mem::replace(old, value));
        }
        self.entries.insert(key, value)
    }

    /// The value of `key`, which is `value` if the map did not have the key.
    ///
    /// # Panics
    ///
    /// Panics if the map has no room for a new key.
    #[inline]
    pub fn get_or_insert(&mut self, key: K, value: V) -> V
    where
        V: Copy,
    {
        // `HashMap::entry` makes a full map larger, even if it has the key.
        if self.is_full() {
            let old = self.entries.get(&key);
            return *old.expect("the map has no room for another key");
        }
        *self.entries.entry(key).or_insert(value)
    }
}

/// At least the memory of a hash map that has room for `entries`, without what the entries allocate.
fn map_bytes<K, V>(entries: usize) -> usize {
    // The number of places is a power of two, and an eighth of them stays free. The map has one more
    // byte for each place, and 16 after the last one.
    let places = entries.div_ceil(7).saturating_mul(8);
    (places.checked_next_power_of_two().unwrap_or(usize::MAX))
        .saturating_mul(size_of::<(K, V)>() + 1)
        .saturating_add(32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_map_that_is_too_large_is_refused() {
        let memory = MemoryBudget::new(usize::MAX - 1);
        for entries in [usize::MAX / 2, usize::MAX] {
            assert!(memory.map::<u64, u32>(entries).is_err());
        }
    }

    #[test]
    fn a_map_grows_until_the_budget_refuses() {
        let memory = MemoryBudget::new(5_000);
        let mut map = CountedMap::new(&memory);
        let refused = (0_u64..).find(|&key| {
            let refused = map.try_reserve(1).is_err();
            if !refused {
                assert_eq!(map.insert(key, key), None);
            }
            assert!(map.bytes() >= map.entries.capacity() * size_of::<(u64, u64)>());
            assert_eq!(memory.left(), 5_000 - map.bytes());
            refused
        });
        // The next size needs 256 places of 17 bytes while the map still has 128.
        assert_eq!((refused, map.count()), (Some(112), 112));
        assert_eq!((map.get(&111), map.get(&112)), (Some(&111), None));
        drop(map);
        assert_eq!(memory.left(), 5_000);
    }

    #[test]
    fn a_full_map_keeps_its_size() {
        let mut map = MemoryBudget::unlimited().map(20).unwrap();
        let most = map.entries.capacity();
        (0..most).for_each(|key| assert_eq!(map.get_or_insert(key, 1), 1));
        for key in 0..most {
            assert_eq!(map.get_or_insert(key, 2), 1);
            assert_eq!(map.insert(key, 3), Some(1));
        }
        assert_eq!((map.count(), map.entries.capacity()), (most, most));
    }

    #[test]
    #[should_panic = "no room for another key"]
    fn a_map_does_not_grow_on_its_own() {
        let mut map = MemoryBudget::unlimited().map(3).unwrap();
        (0..100).for_each(|key| _ = map.insert(key, ()));
    }
}
