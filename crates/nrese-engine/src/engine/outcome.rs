//! What became of one step that writes: a commit, a load, a rebuild or a change of reading.
//!
//! The engine alone knows, and says it at each point where it is decided. So nobody works it out
//! afterwards from silence or from an error's kind. *Unknown* covers what the log calls poisoned:
//! from just before the step can have an effect until its version is in, or until the engine has
//! proven that nothing of it was kept. A panic, a failed sync or a lost worker leaves it there.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing of the step is in the store, nor will be after a restart.
    NotApplied,
    /// Only opening the store again tells.
    Unknown,
    /// The step changed nothing, and no version was put in: the latest is of `revision`.
    Unchanged { revision: u64 },
    /// A version was put in, at a revision it may share with the one before (a change of reading).
    Installed { revision: u64 },
    /// It is on disk and isn't served: the next open serves it.
    StoredUnserved { revision: u64 },
}

impl Outcome {
    /// The revision that serves what the step asked for, where one is known to.
    pub fn served(self) -> Option<u64> {
        match self {
            Self::Unchanged { revision } | Self::Installed { revision } => Some(revision),
            Self::NotApplied | Self::Unknown | Self::StoredUnserved { .. } => None,
        }
    }
}

/// Where the engine says one step's [`Outcome`], and its caller reads it at any time, whether or
/// not the step returned. Not to be given to a second step.
#[derive(Debug, Default)]
pub struct OutcomeCell(AtomicU64);

impl OutcomeCell {
    pub fn read(&self) -> Outcome {
        let word = self.0.load(Ordering::Acquire);
        let revision = word >> 3;
        match word & 7 {
            0 => Outcome::NotApplied,
            1 => Outcome::Unchanged { revision },
            2 => Outcome::Installed { revision },
            3 => Outcome::StoredUnserved { revision },
            _ => Outcome::Unknown,
        }
    }

    /// One store: no lock, no allocation, no I/O, as the locks of the swap are held.
    fn say(&self, outcome: Outcome) {
        let word = match outcome {
            Outcome::NotApplied => 0,
            Outcome::Unchanged { revision } => revision << 3 | 1,
            Outcome::Installed { revision } => revision << 3 | 2,
            Outcome::StoredUnserved { revision } => revision << 3 | 3,
            Outcome::Unknown => 7,
        };
        self.0.store(word, Ordering::Release);
        #[cfg(test)]
        if let Outcome::Installed { revision } = outcome {
            crate::durability::fault::after_outcome(revision);
        }
    }
}

/// A step's cell, if its caller asked for one.
pub(crate) type Told = Option<std::sync::Arc<OutcomeCell>>;

pub(crate) fn say(told: &Told, outcome: Outcome) {
    if let Some(cell) = told {
        cell.say(outcome);
    }
}
