//! A grouped action consumes one to three lines. After we take depth d,
//! these vectors hold exactly the destinations d+1, d+2 and d+3.
use super::{Label, expand::Cut};

pub(super) struct Pending {
    now: Vec<Label>,
    next: Vec<Label>,
    last: Vec<Label>,
}

impl Pending {
    pub fn new() -> Self {
        Self {
            now: Vec::new(),
            next: Vec::new(),
            last: Vec::new(),
        }
    }

    pub fn seed(&mut self, root: Label) {
        self.now.push(root);
    }

    pub fn waiting(&self) -> bool {
        !self.now.is_empty() || !self.next.is_empty() || !self.last.is_empty()
    }

    pub fn count(&self) -> usize {
        self.now.len() + self.next.len() + self.last.len()
    }

    pub fn advance(self) -> (Vec<Label>, Self) {
        (
            self.now,
            Self {
                now: self.next,
                next: self.last,
                last: Vec::new(),
            },
        )
    }

    pub fn queue(&mut self, steps: u8, label: Label) {
        match steps {
            1 => self.now.push(label),
            2 => self.next.push(label),
            _ => self.last.push(label),
        }
    }
}

// A crossing is stored at its absolute depth. A resumed pass moves
// each depth into the active layer before filtering the combined vector.
pub(super) struct LabelsByDepth {
    rows: Vec<Vec<Label>>,
}

impl LabelsByDepth {
    pub fn new() -> Self {
        Self { rows: Vec::new() }
    }

    pub fn pending(&self, lines: u16) -> bool {
        usize::from(lines) < self.rows.len()
    }

    pub fn save(&mut self, lines: u16, label: Label) {
        let depth = usize::from(lines);
        while self.rows.len() <= depth {
            self.rows.push(Vec::new());
        }
        self.rows[depth].push(label);
    }

    pub fn drain(&mut self, lines: u16, layer: &mut Vec<Label>) {
        if self.pending(lines) {
            layer.append(&mut self.rows[usize::from(lines)]);
        }
    }
}

pub(super) fn filter(labels: &mut Vec<Label>, lines: u16, cut: Cut) {
    let mut kept = 0;
    let mut i = 0;
    while i < labels.len() {
        let label = labels[i];
        if cut.eligible(label.upper, lines) {
            labels[kept] = label;
            kept += 1;
        }
        i += 1;
    }
    labels.truncate(kept);
}

#[cfg(test)]
impl LabelsByDepth {
    pub fn has_labels(&self) -> bool {
        self.rows.iter().any(|row| !row.is_empty())
    }
}
