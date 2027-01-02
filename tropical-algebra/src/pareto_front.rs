//! Remove the items that another item of the same run dominates.
use super::Monomial;
use wide::{CmpGt, i32x8};

const LANES: usize = 8;

/// An item that `remove_dominated` can compare. `same_run` must be an equivalence relation.
pub trait Dominance<const N: usize>: Copy {
    /// What `term` needs besides the item.
    type Context: Copy;

    fn same_run(self, other: Self) -> bool;

    /// An item is not needed if the term of another item of its run dominates its term.
    /// `Monomial::dominates` is a product order, so formal verification needs only one proof that
    /// it is transitive.
    fn term(self, context: Self::Context) -> Monomial<N>;
}

type Terms<const N: usize> = Monomial<N, i32x8>;

impl<const N: usize> Terms<N> {
    fn splat(term: Monomial<N>) -> Self {
        Self {
            coefficient: i32x8::splat(term.coefficient),
            powers: term.powers.map(i32x8::splat),
        }
    }

    fn set(&mut self, lane: usize, term: Monomial<N>) {
        self.coefficient.as_mut_array()[lane] = term.coefficient;
        for (power, value) in self.powers.iter_mut().zip(term.powers) {
            power.as_mut_array()[lane] = value;
        }
    }

    fn get(&self, lane: usize) -> Monomial<N> {
        let powers = self.powers.map(|power| power.as_array()[lane]);
        Monomial::new(self.coefficient.as_array()[lane], powers)
    }

    /// `Monomial::dominates` in each lane, as one bit for each.
    #[inline]
    fn dominates(&self, other: &Self) -> u32 {
        let powers = self.powers.iter().zip(&other.powers);
        let fails = powers.fold(
            other.coefficient.simd_gt(self.coefficient),
            |fails, (a, b)| fails | b.simd_gt(*a),
        );
        !fails.to_bitmask() & ((1 << LANES) - 1)
    }
}

/// The terms that new ones are compared with. `push` does not remove the terms that the new one
/// dominates.
pub struct ParetoFront<const N: usize> {
    /// The lanes after the last term hold terms that were kept earlier. Each of them is still kept
    /// or is dominated by a kept term, so comparing with them does not change the result.
    blocks: Vec<Terms<N>>,
    len: usize,
}

impl<const N: usize> Default for ParetoFront<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> ParetoFront<N> {
    pub fn new() -> Self {
        Self {
            blocks: Vec::new(),
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.len = 0;
    }

    pub fn push(&mut self, term: Monomial<N>) {
        match self.blocks.get_mut(self.len / LANES) {
            Some(block) => block.set(self.len % LANES, term),
            None => self.blocks.push(Terms::splat(term)),
        }
        self.len += 1;
    }

    pub fn dominates(&self, term: Monomial<N>) -> bool {
        let term = Terms::splat(term);
        self.blocks.iter().any(|kept| kept.dominates(&term) != 0)
    }

    /// The index of the first term, starting at block `from_block`, that `term` dominates.
    fn first_dominated_by(&self, term: Monomial<N>, from_block: usize) -> Option<usize> {
        let term = Terms::splat(term);
        let mut blocks = self.blocks.iter().enumerate().skip(from_block);
        let (i, lanes) = blocks.find_map(|(i, kept)| {
            let lanes = term.dominates(kept);
            (lanes != 0).then_some((i, lanes))
        })?;
        let index = i * LANES + lanes.trailing_zeros() as usize;
        (index < self.len).then_some(index)
    }

    fn swap_remove(&mut self, index: usize) {
        self.len -= 1;
        let last = self.blocks[self.len / LANES].get(self.len % LANES);
        self.blocks[index / LANES].set(index % LANES, last);
        self.blocks.truncate(self.len.div_ceil(LANES));
    }
}

/// Move the items to keep to the front, and return their number. Each removed item is dominated by a
/// kept item of its run. If two items dominate each other, only one is kept. The items of each run
/// must be next to each other.
#[must_use = "the items after the kept ones must be removed"]
pub fn remove_dominated<T: Dominance<N>, const N: usize>(
    v: &mut [T],
    context: T::Context,
) -> usize {
    let mut kept = ParetoFront::new();
    let mut start = 0;
    for i in 0..v.len() {
        let item = v[i];
        if kept.len > 0 && !v[start].same_run(item) {
            start += kept.len;
            kept.clear();
        }
        let term = item.term(context);
        if kept.dominates(term) {
            continue;
        }
        let mut block = 0;
        while let Some(index) = kept.first_dominated_by(term, block) {
            v[start + index] = v[start + kept.len - 1];
            kept.swap_remove(index);
            block = index / LANES;
        }
        v[start + kept.len] = item;
        kept.push(term);
    }
    start + kept.len
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Dominance<1> for (u8, i32, i32) {
        type Context = ();

        fn same_run(self, other: Self) -> bool {
            self.0 == other.0
        }

        fn term(self, (): ()) -> Monomial<1> {
            Monomial::new(self.1, [self.2])
        }
    }

    fn kept(mut v: Vec<(u8, i32, i32)>) -> Vec<(u8, i32, i32)> {
        let kept = remove_dominated(&mut v, ());
        v.truncate(kept);
        v.sort_unstable();
        v
    }

    #[test]
    fn only_items_that_no_other_dominates_are_kept() {
        for len in 0..40 {
            let stairs: Vec<_> = (0..len).map(|i| (0, i, len - i)).collect();
            assert_eq!(kept(stairs.clone()), stairs);
            for i in 0..len {
                let better = (0, i, len - i + 1);
                let mut expected = stairs.clone();
                expected[i as usize] = better;
                assert_eq!(kept([&stairs[..], &[better]].concat()), {
                    expected.retain(|&x| x == better || x.1 > better.1 || x.2 > better.2);
                    expected
                });
                let worse = (0, i, len - i - 1);
                assert_eq!(kept([&stairs[..], &[worse]].concat()), stairs);
                assert_eq!(kept([&[worse], &stairs[..]].concat()), stairs);
            }
            let best = (0, len, len + 1);
            let next = (1, 0, 0);
            assert_eq!(kept([&stairs[..], &[best, next]].concat()), [best, next]);
        }
        assert_eq!(kept(vec![(0, 1, 1); 20]), [(0, 1, 1)]);
    }
}
