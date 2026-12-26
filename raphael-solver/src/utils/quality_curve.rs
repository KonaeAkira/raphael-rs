use bump_scope::BumpPoolGuard;

use crate::SolverSettings;

/// In thousandths of the base progress. Most action efficiencies are multiples of 30%.
const PROGRESS_UNIT: u32 = 300;

const MAX_UNITS: u32 = 1024;

const MASK_BITS: usize = u16::BITS as usize;

/// Converts Progress to progress units. Rounding up can only loosen the bounds.
#[derive(Debug, Clone, Copy)]
pub struct ProgressScale {
    /// In thousandths of a point of Progress.
    unit_size: u32,
    max_units: usize,
    mask_len: usize,
}

impl ProgressScale {
    pub fn new(settings: &SolverSettings) -> Self {
        let max_progress = u32::from(settings.max_progress()) * 1000;
        let unit_size = (u32::from(settings.base_progress()) * PROGRESS_UNIT)
            .max(max_progress.div_ceil(MAX_UNITS))
            .max(1);
        let max_units = max_progress.div_ceil(unit_size) as usize;
        Self {
            unit_size,
            max_units,
            mask_len: max_units / MASK_BITS + 1,
        }
    }

    fn round_up(&self, progress: u16) -> usize {
        let units = (u32::from(progress) * 1000).div_ceil(self.unit_size) as usize;
        units.min(self.max_units)
    }

    fn current_units(&self, missing_progress: u16) -> usize {
        self.max_units - self.round_up(missing_progress)
    }
}

/// The highest Quality that can still be gained, depending on the progress units a state already has.
#[derive(Debug, Clone, Copy)]
pub struct QualityCurve<'a> {
    /// A bitmask, followed by the distinct values in ascending order. Each marked bit is the lowest
    /// number of progress units for which the corresponding value can be reached.
    data: &'a [u16],
}

impl<'a> QualityCurve<'a> {
    fn mask_and_values(&self, scale: &ProgressScale) -> (&'a [u16], &'a [u16]) {
        self.data.split_at(scale.mask_len)
    }

    pub fn copy_to<'alloc>(&self, allocator: &BumpPoolGuard<'alloc>) -> QualityCurve<'alloc> {
        QualityCurve {
            data: allocator.alloc_slice_copy(self.data).into_ref(),
        }
    }

    /// Returns `None` if the synthesis cannot be finished.
    pub fn get(&self, missing_progress: u16, scale: &ProgressScale) -> Option<u16> {
        let (mask, values) = self.mask_and_values(scale);
        let units = scale.current_units(missing_progress);
        // The last marked bit up to and including `units` belongs to the value.
        let (word, bit) = (units / MASK_BITS, units % MASK_BITS);
        let full_words: u32 = mask[..word].iter().map(|word| word.count_ones()).sum();
        let partial_word = (mask[word] << (MASK_BITS - 1 - bit)).count_ones();
        let index = (full_words + partial_word).checked_sub(1)?;
        Some(values[index as usize])
    }

    pub fn num_values(&self, scale: &ProgressScale) -> usize {
        self.mask_and_values(scale).1.len()
    }

    fn iter(&self, scale: &ProgressScale) -> impl Iterator<Item = (usize, u16)> {
        let (mask, values) = self.mask_and_values(scale);
        // Reading 64 bits at a time is faster than 16 bits.
        let mut blocks = mask.chunks(4).map(|words| {
            (words.iter().rev()).fold(0, |block, word| block << 16 | u64::from(*word))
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

pub struct QualityCurveBuilder {
    scale: ProgressScale,
    buffer: Vec<u16>,
    /// Lowest index of `buffer` that was written to.
    first: usize,
    result: Vec<u16>,
}

impl QualityCurveBuilder {
    pub fn new(scale: &ProgressScale) -> Self {
        let buffer_len = scale.max_units + 1;
        Self {
            scale: *scale,
            buffer: vec![0; buffer_len],
            first: buffer_len,
            result: vec![0; scale.mask_len + buffer_len + 1],
        }
    }

    pub fn clear(&mut self) {
        self.buffer.fill(0);
        self.first = self.buffer.len();
    }

    /// Adds an action that leads to a state with the curve `child`.
    #[inline]
    pub fn push(&mut self, child: QualityCurve, progress: u16, quality: u16) {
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
    pub fn push_final(&mut self, progress: u16, quality: u16) {
        self.add(self.scale.current_units(progress), quality);
    }

    #[inline]
    fn add(&mut self, units: usize, quality: u16) {
        self.buffer[units] = self.buffer[units].max(quality);
        self.first = self.first.min(units);
    }

    pub fn is_maximal(&self, max_quality: u16) -> bool {
        self.first == 0 && self.buffer[0] >= max_quality
    }

    /// Returns `None` if nothing was added.
    pub fn finish(&mut self, max_quality: u16) -> Option<QualityCurve<'_>> {
        let (mask, values) = self.result.split_at_mut(self.scale.mask_len);
        mask.fill(0);
        let mut highest = std::cmp::min(*self.buffer.get(self.first)?, max_quality);
        mask[self.first / MASK_BITS] = 1 << (self.first % MASK_BITS);
        values[0] = highest;
        let mut num_values = 1;
        // Branchless because `is_higher` is hard to predict.
        for units in self.first + 1..self.buffer.len() {
            let value = self.buffer[units].min(max_quality);
            let is_higher = value > highest;
            highest = highest.max(value);
            values[num_values] = value;
            num_values += usize::from(is_higher);
            mask[units / MASK_BITS] |= u16::from(is_higher) << (units % MASK_BITS);
        }
        Some(QualityCurve {
            data: &self.result[..self.scale.mask_len + num_values],
        })
    }
}

#[cfg(test)]
mod tests {
    use bump_scope::BumpPool;
    use rand::Rng;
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
    fn round_up_is_exact() {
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
                .max(1);
            for progress in 0..=u16::MAX {
                let expected = (u64::from(progress.min(max_progress)) * 1000).div_ceil(unit_size);
                assert_eq!(scale.round_up(progress) as u64, expected);
            }
        }
    }

    #[test]
    fn random_curves_match_reference() {
        let allocator = BumpPool::default();
        let allocator = allocator.get();
        let mut rng = rand::rng();
        for _ in 0..3000 {
            let num_units = match rng.random_range(0..10) {
                0 => rng.random_range(900..=1024),
                1..5 => 16 * rng.random_range(1..=9) + rng.random_range(0..=2) - 1,
                _ => rng.random_range(0..=150),
            };
            let settings = solver_settings(3 * num_units, 10);
            let scale = ProgressScale::new(&settings);
            let last = usize::from(num_units);
            assert_eq!(scale.round_up(u16::MAX), last);

            let max_value = *[3, 100, 12000, u16::MAX]
                .get(rng.random_range(0..4))
                .unwrap();
            let mut builder = QualityCurveBuilder::new(&scale);
            let mut curves = Vec::<(QualityCurve, Vec<Option<u16>>)>::new();
            for _ in 0..12 {
                builder.clear();
                // Indexed by missing progress units.
                let mut expected = vec![None; last + 1];
                for _ in 0..rng.random_range(0..10) {
                    let gain = match rng.random_range(0..4) {
                        0 | 1 => 0,
                        2 => rng.random_range(0..=last.min(20)),
                        _ => rng.random_range(0..=last),
                    };
                    // One progress unit is 3 Progress.
                    let progress = 3 * gain as u16;
                    let quality = rng.random_range(0..=max_value);
                    if !curves.is_empty() && rng.random_bool(0.6) {
                        let (curve, child) = &curves[rng.random_range(0..curves.len())];
                        builder.push(*curve, progress, quality);
                        for missing_units in 0..=last {
                            let value = child[missing_units.saturating_sub(gain)];
                            let value = value.map(|value| value.saturating_add(quality));
                            expected[missing_units] = expected[missing_units].max(value);
                        }
                    } else {
                        builder.push_final(progress, quality);
                        for value in &mut expected[..=gain] {
                            *value = (*value).max(Some(quality));
                        }
                    }
                }
                let max_quality = rng.random_range(0..=max_value);
                for value in &mut expected {
                    *value = value.map(|value| value.min(max_quality));
                }
                let Some(curve) = builder.finish(max_quality) else {
                    assert_eq!(expected[0], None);
                    continue;
                };
                for (missing_units, expected) in expected.iter().enumerate() {
                    let missing_progress = 3 * missing_units as u16;
                    assert_eq!(curve.get(missing_progress, &scale), *expected);
                }
                let mut unique = expected.clone();
                unique.dedup();
                assert_eq!(curve.num_values(&scale), unique.iter().flatten().count());
                curves.push((curve.copy_to(&allocator), expected));
            }
        }
    }
}
