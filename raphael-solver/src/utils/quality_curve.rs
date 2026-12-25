use bump_scope::BumpPoolGuard;

use crate::SolverSettings;

/// In thousandths of the base progress. Most action efficiencies are multiples of 30%.
const PROGRESS_UNIT: u32 = 300;

const MAX_UNITS: u32 = 1024;

pub trait CurveValue: Copy + Ord {
    const MIN: Self;
    const MASK_BITS: usize;
    fn saturating_add(self, other: Self) -> Self;
    fn from_mask(mask: u32) -> Self;
    fn to_mask(self) -> u32;
}

#[rustfmt::skip]
impl CurveValue for u16 {
    const MIN: Self = Self::MIN;
    const MASK_BITS: usize = Self::BITS as usize;
    fn saturating_add(self, other: Self) -> Self { self.saturating_add(other) }
    fn from_mask(mask: u32) -> Self { mask as Self }
    fn to_mask(self) -> u32 { self.into() }
}

#[rustfmt::skip]
impl CurveValue for i32 {
    const MIN: Self = Self::MIN;
    const MASK_BITS: usize = Self::BITS as usize;
    fn saturating_add(self, other: Self) -> Self { self.saturating_add(other) }
    fn from_mask(mask: u32) -> Self { mask as Self }
    fn to_mask(self) -> u32 { self as u32 }
}

/// Converts Progress to progress units. Rounding up can only loosen the bounds.
#[derive(Debug, Clone, Copy)]
pub struct ProgressScale {
    /// The amount of Progress that one progress unit stands for, in thousandths of a point.
    unit_size: u32,
    max_units: usize,
}

impl ProgressScale {
    pub fn new(settings: &SolverSettings) -> Self {
        let max_progress = u32::from(settings.max_progress()) * 1000;
        let unit_size = (u32::from(settings.base_progress()) * PROGRESS_UNIT)
            .max(max_progress.div_ceil(MAX_UNITS))
            // Progress is a whole number, so smaller units are pointless.
            .max(1000);
        let max_units = max_progress.div_ceil(unit_size) as usize;
        Self {
            unit_size,
            max_units,
        }
    }

    fn round_up(&self, progress: u16) -> usize {
        let units = (u32::from(progress) * 1000).div_ceil(self.unit_size) as usize;
        units.min(self.max_units)
    }

    /// The missing Progress after `progress` is gained, rounded in the same way as in the curves.
    pub fn missing_after(&self, missing_progress: u16, progress: u16) -> u16 {
        let units = (self.round_up(missing_progress)).saturating_sub(self.round_up(progress));
        (units as u32 * self.unit_size / 1000).min(u16::MAX.into()) as u16
    }

    fn mask_len<T: CurveValue>(&self) -> usize {
        self.max_units / T::MASK_BITS + 1
    }

    fn current_units(&self, missing_progress: u16) -> usize {
        self.max_units - self.round_up(missing_progress)
    }
}

/// The highest Quality that can still be gained, depending on the progress units a state already has.
#[derive(Debug, Clone, Copy)]
pub struct QualityCurve<'a, T> {
    /// A bitmask, followed by the distinct values in ascending order. Each marked bit is the lowest
    /// number of progress units for which the corresponding value can be reached.
    data: &'a [T],
}

impl<'a, T: CurveValue> QualityCurve<'a, T> {
    fn mask_and_values(&self, scale: &ProgressScale) -> (&'a [T], &'a [T]) {
        self.data.split_at(scale.mask_len::<T>())
    }

    pub fn copy_to<'alloc>(&self, allocator: &BumpPoolGuard<'alloc>) -> QualityCurve<'alloc, T> {
        QualityCurve {
            data: allocator.alloc_slice_copy(self.data).into_ref(),
        }
    }

    /// Returns `None` if the synthesis cannot be finished.
    pub fn get(&self, missing_progress: u16, scale: &ProgressScale) -> Option<T> {
        let (mask, values) = self.mask_and_values(scale);
        let units = scale.current_units(missing_progress);
        // The last marked bit up to and including `units` belongs to the value.
        let (word, bit) = (units / T::MASK_BITS, units % T::MASK_BITS);
        let full_words: u32 = (mask[..word].iter())
            .map(|word| word.to_mask().count_ones())
            .sum();
        let partial_word = (mask[word].to_mask() << (31 - bit)).count_ones();
        let index = (full_words + partial_word).checked_sub(1)?;
        Some(values[index as usize])
    }

    pub fn num_values(&self, scale: &ProgressScale) -> usize {
        self.mask_and_values(scale).1.len()
    }

    fn iter(&self, scale: &ProgressScale) -> impl Iterator<Item = (usize, T)> {
        let (mask, values) = self.mask_and_values(scale);
        // Reading 64 bits at a time is faster than one word.
        let mut blocks = mask.chunks(64 / T::MASK_BITS).map(|words| {
            (words.iter().rev()).fold(0, |block, word| {
                block << T::MASK_BITS | u64::from(word.to_mask())
            })
        });
        let mut block = blocks.next().unwrap_or(0);
        let mut block_start = 0;
        values.iter().map(move |value| {
            while block == 0 {
                block = blocks.next().expect("each value has a bit");
                block_start += 64;
            }
            let units = block_start + block.trailing_zeros() as usize;
            block &= block - 1;
            (units, *value)
        })
    }
}

pub struct QualityCurveBuilder<T> {
    scale: ProgressScale,
    buffer: Vec<T>,
    /// Lowest index of `buffer` that was written to.
    first: usize,
    result: Vec<T>,
}

impl<T: CurveValue> QualityCurveBuilder<T> {
    pub fn new(scale: &ProgressScale) -> Self {
        let buffer_len = scale.max_units + 1;
        Self {
            scale: *scale,
            buffer: vec![T::MIN; buffer_len],
            first: buffer_len,
            result: vec![T::MIN; scale.mask_len::<T>() + buffer_len + 1],
        }
    }

    pub fn clear(&mut self) {
        self.buffer.fill(T::MIN);
        self.first = self.buffer.len();
    }

    /// Adds an action that leads to a state with the curve `child`.
    #[inline]
    pub fn push(&mut self, child: QualityCurve<T>, progress: u16, quality: T) {
        let gain = self.scale.round_up(progress);
        let scale = self.scale;
        for (child_units, value) in child.iter(&scale) {
            self.add(
                child_units.saturating_sub(gain),
                value.saturating_add(quality),
            );
        }
    }

    /// Adds an action after which no more actions can be used.
    #[inline]
    pub fn push_final(&mut self, progress: u16, quality: T) {
        self.add(self.scale.current_units(progress), quality);
    }

    #[inline]
    fn add(&mut self, units: usize, quality: T) {
        self.buffer[units] = self.buffer[units].max(quality);
        self.first = self.first.min(units);
    }

    pub fn is_maximal(&self, max_quality: T) -> bool {
        self.first == 0 && self.buffer[0] >= max_quality
    }

    /// Returns `None` if nothing was added.
    pub fn finish(&mut self, max_quality: T) -> Option<QualityCurve<'_, T>> {
        let mask_len = self.scale.mask_len::<T>();
        let (mask, values) = self.result.split_at_mut(mask_len);
        mask.fill(T::from_mask(0));
        let mut highest = std::cmp::min(*self.buffer.get(self.first)?, max_quality);
        mask[self.first / T::MASK_BITS] = T::from_mask(1 << (self.first % T::MASK_BITS));
        values[0] = highest;
        let mut num_values = 1;
        // Branchless because `is_higher` is hard to predict.
        for units in self.first + 1..self.buffer.len() {
            let value = self.buffer[units].min(max_quality);
            let is_higher = value > highest;
            highest = highest.max(value);
            values[num_values] = value;
            num_values += usize::from(is_higher);
            let word = &mut mask[units / T::MASK_BITS];
            *word = T::from_mask(word.to_mask() | u32::from(is_higher) << (units % T::MASK_BITS));
        }
        Some(QualityCurve {
            data: &self.result[..mask_len + num_values],
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt::Debug, ops::RangeInclusive};

    use bump_scope::BumpPool;
    use rand::{Rng, distr::uniform::SampleUniform};
    use raphael_sim::{ActionMask, Settings};

    use super::*;

    fn solver_settings(max_progress: u16, base_progress: u16) -> SolverSettings {
        SolverSettings {
            simulator_settings: Settings {
                max_cp: 0,
                max_durability: 0,
                max_progress,
                max_quality: 0,
                base_progress,
                base_quality: 0,
                job_level: 100,
                allowed_actions: ActionMask::all(),
                adversarial: false,
                backload_progress: false,
                stellar_steady_hand_charges: 0,
            },
            allow_non_max_quality_solutions: true,
        }
    }

    #[test]
    fn rounding_is_exact() {
        for (max_progress, base_progress) in [
            (0, 100),
            (1, 1),
            (21, 9),
            (1000, 0),
            (6600, 261),
            (19800, 286),
            (65535, 0),
            (65535, 1),
            (65535, 213),
            (65535, 214),
            (65535, 65535),
        ] {
            let scale = ProgressScale::new(&solver_settings(max_progress, base_progress));
            let unit_size = (u64::from(base_progress) * 300)
                .max((u64::from(max_progress) * 1000).div_ceil(1024))
                .max(1000);
            for progress in 0..=u16::MAX {
                let expected = (u64::from(progress.min(max_progress)) * 1000).div_ceil(unit_size);
                assert_eq!(scale.round_up(progress) as u64, expected);
                let units = scale.round_up(progress);
                for gain in [0, 1, base_progress, max_progress / 2, max_progress] {
                    let missing = scale.missing_after(progress, gain);
                    let expected = units.saturating_sub(scale.round_up(gain));
                    assert_eq!(scale.round_up(missing), expected);
                }
            }
        }
    }

    #[test]
    fn random_curves_match_reference() {
        check_random_curves::<u16>(&[0..=3, 0..=12000, 0..=u16::MAX]);
        check_random_curves::<i32>(&[-1..=1, -20000..=20000]);
    }

    fn check_random_curves<T: CurveValue + SampleUniform + Debug>(ranges: &[RangeInclusive<T>]) {
        let allocator = BumpPool::default();
        let allocator = allocator.get();
        let mut rng = rand::rng();
        for _ in 0..3000 {
            let last = rng.random_range(0..=150);
            // One progress unit is 3 Progress.
            let scale = ProgressScale::new(&solver_settings(3 * last as u16, 10));
            let range = &ranges[rng.random_range(0..ranges.len())];
            let mut builder = QualityCurveBuilder::new(&scale);
            let mut curves = Vec::<(QualityCurve<T>, Vec<Option<T>>)>::new();
            for _ in 0..12 {
                builder.clear();
                // Indexed by missing progress units.
                let mut expected = vec![None; last + 1];
                for _ in 0..rng.random_range(0..10) {
                    let gain = rng.random_range(0..=last);
                    let progress = 3 * gain as u16;
                    let quality = rng.random_range(range.clone());
                    if curves.is_empty() || rng.random_bool(0.4) {
                        builder.push_final(progress, quality);
                        for value in &mut expected[..=gain] {
                            *value = (*value).max(Some(quality));
                        }
                        continue;
                    }
                    let (curve, child) = &curves[rng.random_range(0..curves.len())];
                    builder.push(*curve, progress, quality);
                    for (missing_units, expected) in expected.iter_mut().enumerate() {
                        let value = child[missing_units.saturating_sub(gain)]
                            .map(|value| value.saturating_add(quality));
                        *expected = (*expected).max(value);
                    }
                }
                let max_quality = rng.random_range(range.clone());
                for value in expected.iter_mut().flatten() {
                    *value = (*value).min(max_quality);
                }
                let Some(curve) = builder.finish(max_quality) else {
                    assert_eq!(expected[0], None);
                    continue;
                };
                for (missing_units, expected) in expected.iter().enumerate() {
                    assert_eq!(curve.get(3 * missing_units as u16, &scale), *expected);
                }
                let mut unique = expected.clone();
                unique.dedup();
                assert_eq!(curve.num_values(&scale), unique.iter().flatten().count());
                curves.push((curve.copy_to(&allocator), expected));
            }
        }
    }
}
