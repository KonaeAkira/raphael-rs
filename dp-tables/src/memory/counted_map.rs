use super::{Counted, MemoryBudget, OutOfMemory, Reservation, Tracked};
use rustc_hash::FxHashMap;
use std::{hash::Hash, mem};

/// A hash map whose memory a budget counts. It grows if it has no room for a new key.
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

    pub(crate) fn count(&self) -> usize {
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

    /// Make room for `more` new keys.
    #[cold]
    pub(super) fn grow(&mut self, more: usize) -> Result<(), OutOfMemory> {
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
    #[inline]
    pub fn insert(&mut self, key: K, value: V) -> Result<Option<V>, OutOfMemory> {
        if self.is_full() {
            // `HashMap::insert` makes a full map larger, even if it has the key.
            if let Some(old) = self.entries.get_mut(&key) {
                return Ok(Some(mem::replace(old, value)));
            }
            self.grow(1)?;
        }
        Ok(self.entries.insert(key, value))
    }

    /// The value of `key`, which is `value` if the map did not have the key.
    #[inline]
    pub(crate) fn get_or_insert(&mut self, key: K, value: V) -> Result<V, OutOfMemory>
    where
        V: Copy,
    {
        if self.is_full() && self.get(&key).is_none() {
            self.grow(1)?;
        }
        Ok(*self.entries.entry(key).or_insert(value))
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
            let inserted = map.insert(key, key);
            assert!(matches!(inserted, Ok(None) | Err(OutOfMemory)));
            assert!(map.bytes() >= map.entries.capacity() * size_of::<(u64, u64)>());
            assert_eq!(memory.left(), 5_000 - map.bytes());
            inserted.is_err()
        });
        // The next size needs 256 places of 17 bytes while the map still has 128.
        assert_eq!((refused, map.count()), (Some(112), 112));
        assert_eq!((map.get(&111), map.get(&112)), (Some(&111), None));
        assert_eq!(map.get_or_insert(112, 0), Err(OutOfMemory));
        drop(map);
        assert_eq!(memory.left(), 5_000);
    }

    #[test]
    fn a_full_map_grows_only_for_a_new_key() {
        let mut map = MemoryBudget::unlimited().map(20).unwrap();
        let most = map.entries.capacity();
        (0..most).for_each(|key| assert_eq!(map.get_or_insert(key, 1), Ok(1)));
        for key in 0..most {
            assert_eq!(map.get_or_insert(key, 2), Ok(1));
            assert_eq!(map.insert(key, 3), Ok(Some(1)));
        }
        assert_eq!((map.count(), map.entries.capacity()), (most, most));
        assert_eq!(map.get_or_insert(most, 4), Ok(4));
        assert_eq!(map.insert(most + 1, 5), Ok(None));
        assert!(map.entries.capacity() > most);
        assert!(map.bytes() >= map.entries.capacity() * size_of::<(usize, i32)>());
    }
}
