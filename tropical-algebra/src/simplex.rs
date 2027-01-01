//! Exact prices for a growing set of cuts, by the dual simplex method.
use super::{MaxPlus, Monomial};
use std::num::TryFromIntError;

/// The least `level` such that some nonnegative prices satisfy all constraints added so far.
///
/// The variables are `level`, the prices and the slack of each constraint. All are nonnegative.
/// The free variables are zero at the current solution, and the others are affine functions of
/// them. All numbers are integers over one common denominator.
#[derive(Clone, Debug)]
pub struct Simplex<const N: usize> {
    denominator: i64,
    free: Vec<usize>,
    /// For each variable, the coefficients of the free variables and then the constant.
    rows: Vec<Vec<i64>>,
}

/// The least level and the prices that attain it. All are over `denominator`, which is positive.
#[derive(Clone, Copy, Debug)]
pub struct Solution<const N: usize> {
    pub level: i64,
    pub prices: [i64; N],
    pub denominator: i64,
}

impl<const N: usize> Solution<N> {
    /// The value of `term` at these prices.
    fn value(&self, term: Monomial<N>) -> i128 {
        let prices = self.prices.map(i128::from);
        term.widen::<i128>().eval(prices, self.denominator.into()).0
    }

    /// Whether the value of `term` is below the level at these prices.
    pub fn is_slack(&self, term: Monomial<N>) -> bool {
        self.value(term) < self.level.into()
    }

    /// Whether `Simplex::forbid` would change these prices, because the value of `term` is positive.
    pub fn is_positive(&self, term: Monomial<N>) -> bool {
        self.value(term) > 0
    }
}

/// The variable `level`. The prices follow it.
const LEVEL: usize = 0;

/// No prices satisfy the constraints, or the numbers became too large.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsolved;

impl From<TryFromIntError> for Unsolved {
    fn from(_: TryFromIntError) -> Self {
        Self
    }
}

impl<const N: usize> Default for Simplex<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Simplex<N> {
    /// The column of the constants. The columns before it are in the order of `free`.
    const CONSTANT: usize = N + 1;

    pub fn new() -> Self {
        let unit = |i| (0..N + 2).map(|j| i64::from(j == i)).collect();
        Self {
            denominator: 1,
            free: (0..=N).collect(),
            rows: (0..=N).map(unit).collect(),
        }
    }

    pub fn solution(&self) -> Solution<N> {
        Solution {
            level: self.rows[LEVEL][Self::CONSTANT],
            prices: std::array::from_fn(|i| self.rows[LEVEL + 1 + i][Self::CONSTANT]),
            denominator: self.denominator,
        }
    }

    /// Require that the value of `term` is at most the level. After an error, the simplex must not
    /// be used again.
    pub fn bound(&mut self, term: Monomial<N>) -> Result<(), Unsolved> {
        self.require(1, term)
    }

    /// Require that the value of `term` is not positive. After an error, the simplex must not be
    /// used again.
    pub fn forbid(&mut self, term: Monomial<N>) -> Result<(), Unsolved> {
        self.require(0, term)
    }

    /// Require that the value of `term` is at most `coefficient` times the level.
    fn require(&mut self, coefficient: i128, term: Monomial<N>) -> Result<(), Unsolved> {
        let slack = |j| {
            let constant = if j == Self::CONSTANT {
                self.denominator
            } else {
                0
            };
            let prices = std::array::from_fn(|i| i128::from(self.rows[LEVEL + 1 + i][j]));
            let MaxPlus(value) = term.widen::<i128>().eval(prices, constant.into());
            i64::try_from(coefficient * i128::from(self.rows[LEVEL][j]) - value)
        };
        let slack = (0..N + 2).map(slack).collect::<Result<_, _>>()?;
        self.rows.push(slack);
        // Bland's rule prevents cycles: always take the first candidate.
        while let Some(leaving) = self.rows.iter().position(|row| row[Self::CONSTANT] < 0) {
            let (row, level) = (&self.rows[leaving], &self.rows[LEVEL]);
            // Choose the free variable that raises the level least.
            let product = |a: i64, b: i64| i128::from(a) * i128::from(b);
            let entering = (0..Self::CONSTANT)
                .filter(|&j| row[j] > 0)
                .min_by(|&a, &b| {
                    product(level[a], row[b])
                        .cmp(&product(level[b], row[a]))
                        .then(self.free[a].cmp(&self.free[b]))
                })
                .ok_or(Unsolved)?;
            self.pivot(leaving, entering)?;
        }
        Ok(())
    }

    /// Make the variable `leaving` free in place of the one in `column`.
    fn pivot(&mut self, leaving: usize, column: usize) -> Result<(), Unsolved> {
        let source = self.rows[leaving].clone();
        let pivot = source[column];
        for row in &mut self.rows {
            let factor = row[column];
            for (j, (x, &y)) in row.iter_mut().zip(&source).enumerate() {
                if j != column {
                    let next =
                        i128::from(*x) * i128::from(pivot) - i128::from(factor) * i128::from(y);
                    // The remainder is always zero.
                    *x = i64::try_from(next / i128::from(self.denominator))?;
                }
            }
        }
        self.denominator = pivot;
        self.free[column] = leaving;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
