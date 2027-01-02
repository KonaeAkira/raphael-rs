//! One `i32` or eight, so that a formula is written once for both.
use std::ops::{Add, Mul, Shr};
use wide::{CmpGt, CmpLt, f32x8, i32x8};

pub trait Number:
    Copy
    + Add<Output = Self>
    + Add<i32, Output = Self>
    + Mul<i32, Output = Self>
    + Shr<i32, Output = Self>
{
    fn splat(value: i32) -> Self;

    #[must_use]
    fn at_least(self, bound: i32) -> Self;

    #[must_use]
    fn at_most(self, bound: i32) -> Self;

    /// `self / divisor`, rounded down. `self` is not negative, `divisor` is positive, and the
    /// result is below 2^22.
    #[must_use]
    fn quotient(self, divisor: i32) -> Self;
}

impl Number for i32 {
    #[inline]
    fn splat(value: i32) -> Self {
        value
    }

    #[inline]
    fn at_least(self, bound: i32) -> Self {
        self.max(bound)
    }

    #[inline]
    fn at_most(self, bound: i32) -> Self {
        self.min(bound)
    }

    #[inline]
    fn quotient(self, divisor: i32) -> Self {
        self / divisor
    }
}

impl Number for i32x8 {
    #[inline]
    fn splat(value: i32) -> Self {
        Self::splat(value)
    }

    #[inline]
    fn at_least(self, bound: i32) -> Self {
        self.max(Self::splat(bound))
    }

    #[inline]
    fn at_most(self, bound: i32) -> Self {
        self.min(Self::splat(bound))
    }

    // There is no vector division of integers. The two conversions and the division each have a
    // relative error of at most 2^-24, so the estimate is off by at most 1.
    #[inline]
    fn quotient(self, divisor: i32) -> Self {
        let estimate = (f32x8::from_i32x8(self) / f32x8::splat(divisor as f32)).fast_trunc_int();
        let rest = self - estimate * divisor;
        // A true comparison is -1.
        estimate - rest.simd_gt(Self::splat(divisor - 1)) + rest.simd_lt(Self::splat(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    #[test]
    fn eight_quotients_equal_integer_division() {
        let mut rng = StdRng::seed_from_u64(0);
        for _ in 0..200_000 {
            let shift = rng.random_range(0..31);
            let divisor = rng.random_range(1..=i32::MAX >> shift);
            let largest = (i64::from(divisor) << 22).min(i32::MAX.into()) as i32;
            // Values next to a multiple of the divisor are the ones an estimate gets wrong.
            let values = [(); 8].map(|()| {
                let multiple = rng.random_range(0..largest) / divisor * divisor;
                multiple
                    .saturating_add(rng.random_range(-1..=1))
                    .clamp(0, largest - 1)
            });
            let expected = values.map(|value| value / divisor);
            let quotients = i32x8::new(values).quotient(divisor).to_array();
            assert_eq!(quotients, expected, "{values:?} / {divisor}");
        }
    }
}
