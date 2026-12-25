use super::*;
use crate::tropical::horizon::bound::{PriceCut, PriceDomain};
use rand::{Rng, SeedableRng, rngs::StdRng};

#[test]
fn the_level_matches_an_enumeration_of_all_vertices() {
    let mut rng = StdRng::seed_from_u64(0);
    let mut positive = 0;
    for _ in 0..2000 {
        let mut domain = PriceDomain {
            inequalities: (0..4)
                .map(|i| PriceCut::from(Monomial::variable(i).powi(-1)))
                .collect(),
            largest_budget: [0; 2],
        };
        let mut simplex = Simplex::<4>::new();
        let mut cuts = vec![PriceCut::default()];
        for _ in 0..rng.random_range(1..=8) {
            let powers = std::array::from_fn(|_| rng.random_range(-9..=9));
            if rng.random_bool(0.5) {
                // Prices of zero satisfy a constraint without a reward.
                let walk = Monomial::new(0, powers);
                simplex.forbid(walk).unwrap();
                domain.inequalities.push(walk.into());
            } else {
                let cut = Monomial::new(rng.random_range(-20..=50), powers);
                simplex.bound(cut).unwrap();
                cuts.push(cut.into());
            }
            let (level, prices, denominator) = simplex.solution();
            assert!(prices.iter().all(|&price| price >= 0));
            assert!(
                domain
                    .inequalities
                    .iter()
                    .all(|l| l.eval(prices, denominator) <= 0)
            );
            assert!(
                cuts.iter()
                    .all(|cut| cut.eval(prices, denominator) <= level)
            );
            let (expected, scale, _) = domain.lower(&cuts);
            assert_eq!(level * scale, expected * denominator);
            positive += usize::from(level > 0);
        }
    }
    assert!(positive > 1000, "{positive}");
}

#[test]
fn a_loop_that_gains_for_nothing_has_no_prices() {
    let mut simplex = Simplex::<2>::new();
    assert_eq!(simplex.forbid(Monomial::new(1, [0, 1])), Err(Unsolved));
}
