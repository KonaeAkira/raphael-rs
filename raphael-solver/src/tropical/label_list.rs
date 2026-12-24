/// A list that grows without moving its labels. A growing `Vec` holds its old and its new
/// buffer while it copies, and then up to half of the new one is unused.
pub(super) struct LabelList<L> {
    pub chunks: Vec<Vec<L>>,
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

    pub fn count(&self) -> usize {
        self.chunks.iter().map(Vec::len).sum()
    }

    pub fn push(&mut self, label: L) {
        match self.chunks.last_mut() {
            Some(chunk) if chunk.len() < chunk.capacity() => chunk.push(label),
            _ => {
                let size = self.count().clamp(Self::FIRST_CHUNK, Self::LARGEST_CHUNK);
                let mut chunk = Vec::with_capacity(size);
                chunk.push(label);
                self.chunks.push(chunk);
            }
        }
    }

    pub fn into_vec(mut self) -> Vec<L> {
        if let [labels] = &mut self.chunks[..] {
            return std::mem::take(labels);
        }
        let mut labels = Vec::with_capacity(self.count());
        for chunk in self.chunks {
            labels.extend(chunk);
        }
        labels
    }
}

#[test]
fn a_list_keeps_its_order_and_wastes_little() {
    // The list fills several chunks of the largest size.
    let total = 3 * LabelList::<u32>::LARGEST_CHUNK as u32 + 5;
    let mut list = LabelList::default();
    (0..total).for_each(|label| list.push(label));
    assert_eq!(list.count(), total as usize);
    let sizes = || list.chunks.iter().map(Vec::capacity);
    assert!(sizes().all(|size| size <= LabelList::<u32>::LARGEST_CHUNK));
    assert!(sizes().sum::<usize>() <= 2 * list.count());
    let labels = list.into_vec();
    assert_eq!(labels.capacity(), labels.len());
    assert!(labels.into_iter().eq(0..total));
}
