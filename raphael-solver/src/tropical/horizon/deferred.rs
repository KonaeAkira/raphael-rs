use super::{Label, Pending};
use crate::tropical::layer::{Layer, PrunedLayer, QueuedLayer};
use std::collections::{BTreeMap, TryReserveError};

/// The labels of one length that need more slow steps than the search allows so far, by depth.
/// The search raises its limit when no macro is within it, and then expands them, so no label is
/// expanded twice.
#[derive(Default)]
pub(super) struct Deferred {
    layers: BTreeMap<u16, Layer<Label>>,
}

impl Deferred {
    /// Take the next layer of `pending`, and add the labels that were set aside at its depth. Set
    /// aside the labels that need more than `most_slow` slow steps.
    pub fn advance(
        &mut self,
        most_slow: u8,
        pending: &mut Pending<Label>,
    ) -> Result<PrunedLayer<Label>, TryReserveError> {
        let QueuedLayer { depth, mut layer } = pending.advance();
        if let Some(earlier) = self.layers.remove(&depth) {
            layer.append(earlier)?;
        }
        // Prune before the split. A label that is set aside can be dominated by one that is not.
        let mut layer = layer.prune(depth, ())?;
        let later = layer.split_off(|label| label.least_slow > most_slow)?;
        if later.count() > 0 {
            self.layers.insert(depth, later);
        }
        Ok(layer)
    }

    /// The least limit that admits another label, unless every label is slower than `best`. A label
    /// that is as fast as `best` can still lead to more quality.
    pub fn next_limit(&self, best: Option<Label>) -> Option<u8> {
        let labels = self.layers.values().flat_map(Layer::iter);
        let least = labels.map(|label| label.least_slow).min();
        least.filter(|&least| best.is_none_or(|best| least <= best.least_slow))
    }
}

#[cfg(test)]
mod tests;
