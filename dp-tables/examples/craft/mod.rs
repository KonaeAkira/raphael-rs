//! A small version of the game for the examples. The numbers only look like the real ones. It has no
//! action that restores durability.
#![allow(dead_code)]
use dp_tables::{AtomicFlag, BuildError, End, Graph, X8, memory::MemoryBudget};

/// What a macro has to reach, and what the crafter starts with.
pub struct Settings {
    pub max_progress: i32,
    pub max_quality: u16,
    pub max_cp: i32,
    pub max_durability: i32,
}

pub const SETTINGS: Settings = Settings {
    max_progress: 6_600,
    max_quality: 12_000,
    max_cp: 600,
    max_durability: 70,
};

/// Eight unfinished crafts with the same effects.
#[derive(Clone, Copy)]
pub struct Crafts {
    pub cp: X8,
    pub durability: X8,
    pub progress: X8,
    pub quality: X8,
}

impl Crafts {
    pub const START: Self = Self {
        cp: [SETTINGS.max_cp; 8],
        durability: [SETTINGS.max_durability; 8],
        progress: [0; 8],
        quality: [0; 8],
    };
}

/// The quality of a craft that cannot finish.
pub const CANNOT_FINISH: i32 = -1;

/// An action can cost this much more durability than is left, if it finishes the craft.
pub const OVERDRAW: i32 = 5;
/// An unfinished craft has at least this much.
pub const LEAST_DURABILITY: i32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Effects {
    pub veneration: u8,
    pub innovation: u8,
    pub waste_not: u8,
    /// Whether the single use of Tricks of the Trade is left.
    pub tricks: bool,
}

impl Effects {
    pub const START: Self = Self {
        veneration: 0,
        innovation: 0,
        waste_not: 0,
        tricks: true,
    };

    /// Tricks of the Trade gives back 10 units of 2 CP, so the fill offset must fall by at least 11.
    pub fn refund_left(&self) -> u16 {
        if self.tricks { 11 } else { 0 }
    }

    fn tick(self) -> Self {
        Self {
            veneration: self.veneration.saturating_sub(1),
            innovation: self.innovation.saturating_sub(1),
            waste_not: self.waste_not.saturating_sub(1),
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Action {
    pub cp: i32,
    pub durability: i32,
    pub progress: i32,
    pub quality: i32,
}

fn action(cp: i32, durability: i32, progress: i32, quality: i32) -> Action {
    Action {
        cp,
        durability,
        progress,
        quality,
    }
}

impl Action {
    /// Only an action that adds progress can finish a craft.
    pub fn can_end(&self) -> bool {
        self.progress > 0
    }

    pub fn end(&self) -> End {
        if self.can_end() {
            End::Allowed
        } else {
            End::Forbidden
        }
    }
}

/// In the solver, `raphael-sim` does this.
pub fn actions(from: Effects) -> Vec<(Effects, Action)> {
    let next = from.tick();
    let durability = if from.waste_not > 0 { 5 } else { 10 };
    let progress = if from.veneration > 0 { 540 } else { 360 };
    let quality = if from.innovation > 0 { 450 } else { 300 };
    let veneration = Effects {
        veneration: 4,
        ..next
    };
    let innovation = Effects {
        innovation: 4,
        ..next
    };
    let waste_not = Effects {
        waste_not: 4,
        ..next
    };
    let mut actions = vec![
        // Careful Synthesis, Basic Touch
        (next, action(7, durability, progress, 0)),
        (next, action(18, durability, 0, quality)),
        (veneration, action(18, 0, 0, 0)),
        (innovation, action(18, 0, 0, 0)),
        (waste_not, action(56, 0, 0, 0)),
    ];
    if from.tricks {
        // This gives CP back.
        let used = Effects {
            tricks: false,
            ..next
        };
        actions.push((used, action(-20, 0, 0, 0)));
    }
    actions
}

pub fn graph(
    memory: &MemoryBudget,
    stop: &AtomicFlag,
) -> Result<Graph<Effects, Action>, BuildError> {
    Graph::explore(Effects::START, 10_000, memory, stop, |effects, out| {
        for (next, action) in actions(effects) {
            out.to(next, action);
        }
    })
}
