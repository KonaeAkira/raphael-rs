//! Max-plus weights for the two relaxed bounds. A product concatenates walks,
//! adding their rewards and signed balances. A sum takes the better reward.
//! The graph fixes transition order. Only the weights commute.
//!
//! At prices `[x, y, z] / m`, Horizon's `q C^c D^d T^t` has integer numerator
//! `m*q + c*x + d*y + t*z`. Evaluating before the recurrence keeps one score
//! per cell. Reconstruct a maximizing term only when a price cut needs it.
use std::ops::{Add, AddAssign, Div, Mul, MulAssign};

/// Finite scores at one fixed price. The caller owns the unreachable-value
/// encoding and checks the range before using the packed operations.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MaxPlus<T>(pub T);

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

            fn add(self, rhs: Self) -> Self {
                Self(self.0.max(rhs.0))
            }
        }
    };
}

max_impl!(i32);
max_impl!(i64);
max_impl!(wide::i32x4);

impl MaxPlus<i32> {
    pub fn splat(self) -> MaxPlus<wide::i32x4> {
        MaxPlus(wide::i32x4::splat(self.0))
    }
}

impl MaxPlus<wide::i32x4> {
    pub fn pack(scores: [MaxPlus<i32>; 4]) -> Self {
        Self(wide::i32x4::new(scores.map(|v| v.0)))
    }

    pub fn unpack(self) -> [MaxPlus<i32>; 4] {
        self.0.to_array().map(MaxPlus)
    }
}

impl<T> AddAssign for MaxPlus<T>
where
    Self: Copy + Add<Output = Self>,
{
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

/// An affine expression evaluated at fixed prices. The powers record signed
/// resource balances in Horizon and elapsed ticks in Contour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Monomial<const N: usize> {
    pub coefficient: i32,
    pub powers: [i32; N],
}

impl<const N: usize> Monomial<N> {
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

    /// Return the numerator at a common positive price denominator. The
    /// price type selects the accumulator width before any multiplication.
    pub fn eval<T>(self, prices: [T; N], denominator: T) -> MaxPlus<T>
    where
        T: From<i32> + Mul<Output = T> + AddAssign,
    {
        let mut value = T::from(self.coefficient) * denominator;
        for (power, price) in self.powers.into_iter().zip(prices) {
            value += T::from(power) * price;
        }
        MaxPlus(value)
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
pub(super) struct Binomial<const N: usize>([Monomial<N>; 2]);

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

/// Compare the best known suffix with one more edge followed by a child.
/// For evaluated scores this is max(best, child + edge). For monomials
/// the result holds both alternatives, with the incumbent first.
#[inline]
pub(super) fn relax<W>(best: W, child: W, edge: W) -> <W as Add>::Output
where
    W: Add + Mul<Output = W>,
{
    best + child * edge
}

#[test]
fn evaluating_a_choice_commutes_with_relaxation() {
    type Term = Monomial<3>;
    let path = Term::new(2388, [63, -1, 0]);
    let trade = Term::variable(1).powi(4) / Term::variable(2);
    let polynomial = relax(path, path, trade);
    assert_eq!(polynomial, path * (Term::ONE + trade));

    for (prices, expected) in [
        ([6, 42, 60], 2832),
        ([6, 42, 168], 2724),
        ([6, 42, 180], 2724),
    ] {
        let best = path.eval(prices, 1);
        let value = relax(best, best, trade.eval(prices, 1));
        assert_eq!(value, polynomial.eval(prices, 1));
        assert_eq!(value, MaxPlus(expected));
    }
}
