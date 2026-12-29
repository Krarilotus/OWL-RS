//! What became of one step that writes: a commit, a load, a rebuild or a change of reading.
//!
//! The engine alone knows, and says it at each point where it is decided. So nobody works it out
//! afterwards from silence or from an error's kind. *Unknown* lasts from just before the step can
//! have an effect until its version is in, or until the engine has proven that nothing of it was
//! kept: a panic, a failed sync or a lost worker leaves it there. On disk the log is poisoned
//! meanwhile. It can also be poisoned by a step that is "not applied", such as one for which no new
//! segment could start.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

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
pub struct OutcomeCell {
    state: AtomicU8,
    /// Written before the state that has one.
    revision: AtomicU64,
}

impl OutcomeCell {
    pub fn read(&self) -> Outcome {
        let state = self.state.load(Ordering::Acquire);
        let revision = self.revision.load(Ordering::Relaxed);
        match state {
            0 => Outcome::NotApplied,
            1 => Outcome::Unchanged { revision },
            2 => Outcome::Installed { revision },
            3 => Outcome::StoredUnserved { revision },
            _ => Outcome::Unknown,
        }
    }

    /// Two stores: no lock, no allocation, no I/O, as the locks of the swap are held.
    fn say(&self, outcome: Outcome) {
        let (state, revision) = match outcome {
            Outcome::NotApplied => (0, 0),
            Outcome::Unchanged { revision } => (1, revision),
            Outcome::Installed { revision } => (2, revision),
            Outcome::StoredUnserved { revision } => (3, revision),
            Outcome::Unknown => (4, 0),
        };
        self.revision.store(revision, Ordering::Relaxed);
        self.state.store(state, Ordering::Release);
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
