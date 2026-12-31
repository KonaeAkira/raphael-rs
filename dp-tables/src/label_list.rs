use std::collections::TryReserveError;

/// A list that grows without moving its labels. A growing `Vec` holds its old and its new
/// buffer while it copies, and then up to half of the new one is unused.
pub struct LabelList<L> {
    chunks: Vec<Vec<L>>,
}

impl<L> Default for LabelList<L> {
    fn default() -> Self {
        Self { chunks: Vec::new() }
    }
}

impl<L> From<Vec<L>> for LabelList<L> {
    fn from(labels: Vec<L>) -> Self {
        Self {
            chunks: vec![labels],
        }
    }
}

impl<L> LabelList<L> {
    const FIRST_CHUNK: usize = 16;
    const LARGEST_CHUNK: usize = 1 << 15;

    // The closure makes formal verification easier than a method path does.
    #[expect(clippy::redundant_closure_for_method_calls)]
    pub fn count(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.len()).sum()
    }

    pub fn bytes(&self) -> usize {
        let capacity = self.chunks.iter().map(Vec::capacity).sum::<usize>();
        capacity * size_of::<L>()
    }

    pub fn push(&mut self, label: L) -> Result<(), TryReserveError> {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < chunk.capacity() => chunk.push(label),
            _ => {
                let size = self.count().clamp(Self::FIRST_CHUNK, Self::LARGEST_CHUNK);
                let mut chunk = Vec::new();
                chunk.try_reserve_exact(size)?;
                chunk.push(label);
                self.chunks.try_reserve(1)?;
                self.chunks.push(chunk);
            }
        }
        Ok(())
    }

    pub fn retain(&mut self, keep: impl Fn(&L) -> bool) {
        for chunk in &mut self.chunks {
            chunk.retain(&keep);
        }
    }

    pub fn into_vec(mut self) -> Result<Vec<L>, TryReserveError> {
        // The index makes formal verification easier than a slice pattern does.
        if self.chunks.len() == 1 {
            return Ok(std::mem::take(&mut self.chunks[0]));
        }
        let mut labels = Vec::new();
        labels.try_reserve_exact(self.count())?;
        for chunk in self.chunks {
            labels.extend(chunk);
        }
        Ok(labels)
    }
}

/// Append `labels` to `list`. Unlike `Vec::extend`, this returns an error if there is no memory.
pub fn append<L: Copy>(list: &mut Vec<L>, labels: &[L]) -> Result<(), TryReserveError> {
    list.try_reserve_exact(labels.len())?;
    list.extend_from_slice(labels);
    Ok(())
}

#[test]
fn a_list_keeps_its_order_and_wastes_little() {
    // The list fills several chunks of the largest size.
    let total = 3 * LabelList::<u32>::LARGEST_CHUNK as u32 + 5;
    let mut list = LabelList::default();
    (0..total).for_each(|label| list.push(label).unwrap());
    assert_eq!(list.count(), total as usize);
    let sizes = || list.chunks.iter().map(Vec::capacity);
    assert!(sizes().all(|size| size <= LabelList::<u32>::LARGEST_CHUNK));
    assert!(sizes().sum::<usize>() <= 2 * list.count());
    let labels = list.into_vec().unwrap();
    assert_eq!(labels.capacity(), labels.len());
    assert!(labels.into_iter().eq(0..total));
}
