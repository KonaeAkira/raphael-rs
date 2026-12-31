//! Max-plus weights. A product concatenates walks, adding their rewards and
//! signed balances. A sum takes the better reward.
//! The graph fixes transition order. Only the weights commute.
//!
//! At prices `[x, y, ..] / m`, `q C^c D^d ..` has integer numerator
//! `m*q + c*x + d*y + ..`. Evaluating before the recurrence keeps one score
//! per cell. Reconstruct a maximizing term only when a price cut needs it.
pub mod number;
pub mod simplex;
pub mod skyline;

use bytemuck::Zeroable;
use std::ops::{Add, AddAssign, Div, Mul, MulAssign};

/// Finite scores at one fixed price. The caller owns the unreachable-value
/// encoding and checks the range before using the packed operations.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Zeroable)]
pub struct MaxPlus<T>(pub T);

impl<T: Add<Output = T>> Mul for MaxPlus<T> {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self {
        Self(self.0.add(rhs.0))
    }
}

// Each SIMD lane holds an independent score. The coordinate-wise maximum
// of (1, 4) and (3, 2) is (3, 4). Ord::max would pick one whole vector.
// Generate Add for each type to avoid defining a trait just for max.
macro_rules! max_impl {
    ($ty:ty) => {
        impl Add for MaxPlus<$ty> {
            type Output = Self;

            #[inline]
            fn add(self, rhs: Self) -> Self {
                Self(self.0.max(rhs.0))
            }
        }
    };
}

max_impl!(i32);
max_impl!(wide::i32x4);

impl<T> AddAssign for MaxPlus<T>
where
    Self: Copy + Add<Output = Self>,
{
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

/// An affine expression evaluated at fixed prices. The powers record signed
/// resource balances.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Monomial<const N: usize, T = i32> {
    pub coefficient: T,
    pub powers: [T; N],
}

impl<const N: usize, T> Monomial<N, T> {
    /// Return the numerator at a common positive price denominator.
    #[inline]
    pub fn eval<P>(self, prices: [P; N], denominator: P) -> MaxPlus<T>
    where
        T: Mul<P, Output = T> + Add<Output = T>,
    {
        let terms = self.powers.into_iter().zip(prices);
        MaxPlus(
            terms.fold(self.coefficient * denominator, |value, (power, price)| {
                value + power * price
            }),
        )
    }
}

impl<const N: usize> Monomial<N> {
    /// The same monomial with numbers of a larger type, so that `eval` does not overflow.
    pub fn widen<T: From<i32>>(self) -> Monomial<N, T> {
        Monomial {
            coefficient: self.coefficient.into(),
            powers: self.powers.map(T::from),
        }
    }

    /// Multiplicative identity. Every price vector evaluates it to zero.
    pub const ONE: Self = Self::new(0, [0; N]);

    pub const fn new(coefficient: i32, powers: [i32; N]) -> Self {
        Self {
            coefficient,
            powers,
        }
    }

    pub const fn variable(index: usize) -> Self {
        let mut term = Self::ONE;
        term.powers[index] = 1;
        term
    }

    /// Whether this is worth at least as much as `other` at all nonnegative prices.
    pub fn covers(self, other: Self) -> bool {
        let powers = self.powers.iter().zip(&other.powers);
        // Compare all powers without an early exit, which lets the compiler vectorize this.
        (self.coefficient >= other.coefficient) & powers.fold(true, |all, (a, b)| all & (a >= b))
    }

    #[must_use]
    pub fn powi(self, exponent: i32) -> Self {
        Self::new(
            self.coefficient * exponent,
            self.powers.map(|p| p * exponent),
        )
    }

    /// `self * rhs`, or `None` if a number does not fit.
    pub fn checked_mul(self, rhs: Self) -> Option<Self> {
        let mut product = self;
        product.coefficient = self.coefficient.checked_add(rhs.coefficient)?;
        for (power, other) in product.powers.iter_mut().zip(rhs.powers) {
            *power = power.checked_add(other)?;
        }
        Some(product)
    }
}

impl<const N: usize> Mul for Monomial<N> {
    type Output = Self;

    #[expect(
        clippy::suspicious_arithmetic_impl,
        reason = "max-plus multiplication adds exponents and coefficients"
    )]
    fn mul(self, rhs: Self) -> Self {
        Self::new(
            self.coefficient + rhs.coefficient,
            std::array::from_fn(|i| self.powers[i] + rhs.powers[i]),
        )
    }
}

impl<const N: usize> MulAssign for Monomial<N> {
    fn mul_assign(&mut self, rhs: Self) {
        *self = *self * rhs;
    }
}

impl<const N: usize> Div for Monomial<N> {
    type Output = Self;

    fn div(self, rhs: Self) -> Self {
        self.mul(rhs.powi(-1))
    }
}

/// Preserve both alternatives in witness order, even when their values tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binomial<const N: usize>([Monomial<N>; 2]);

impl<const N: usize> IntoIterator for Binomial<N> {
    type Item = Monomial<N>;
    type IntoIter = std::array::IntoIter<Self::Item, 2>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<const N: usize> Add for Monomial<N> {
    type Output = Binomial<N>;

    fn add(self, rhs: Self) -> Self::Output {
        Binomial([self, rhs])
    }
}

impl<const N: usize> Mul<Binomial<N>> for Monomial<N> {
    type Output = Binomial<N>;

    fn mul(self, rhs: Binomial<N>) -> Self::Output {
        Binomial(rhs.0.map(|m| self * m))
    }
}

impl<const N: usize> Binomial<N> {
    pub fn eval(self, prices: [i32; N], denominator: i32) -> MaxPlus<i32> {
        let [a, b] = self.0.map(|m| m.eval(prices, denominator));
        a + b
    }
}

#[test]
fn evaluating_a_choice_commutes_with_relaxation() {
    type Term = Monomial<3>;
    let path = Term::new(2388, [63, -1, 0]);
    let trade = Term::variable(1).powi(4) / Term::variable(2);
    let polynomial = path + path * trade;
    assert_eq!(polynomial, path * (Term::ONE + trade));

    for (prices, expected) in [
        ([6, 42, 60], 2832),
        ([6, 42, 168], 2724),
        ([6, 42, 180], 2724),
    ] {
        let best = path.eval(prices, 1);
        let value = best + best * trade.eval(prices, 1);
        assert_eq!(value, polynomial.eval(prices, 1));
        assert_eq!(value, MaxPlus(expected));
    }
}
