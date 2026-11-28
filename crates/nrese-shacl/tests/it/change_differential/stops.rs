use std::sync::atomic::{AtomicBool, Ordering};

use nrese_sparql::{CancellationToken, Resources};

use super::observe::Observation;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Stop {
    Before,
    After,
    Envelope(usize),
}

impl Stop {
    pub(super) fn resources(self) -> Resources {
        match self {
            Self::Before | Self::After => Resources {
                cancellation: Some(CancellationToken::new()),
                ..Resources::default()
            },
            Self::Envelope(bytes) => Resources {
                memory: nrese_exec::Envelope::new(Some(bytes), None),
                ..Resources::default()
            },
        }
    }
}

#[derive(Debug)]
pub(super) enum Outcome {
    Report(Observation),
    Cancelled { before: bool, after: bool },
    MemoryLimit,
}

pub(super) struct Trip<'v> {
    token: &'v CancellationToken,
    tripped: AtomicBool,
}

impl<'v> Trip<'v> {
    pub(super) fn new(token: &'v CancellationToken) -> Self {
        Self {
            token,
            tripped: AtomicBool::new(false),
        }
    }

    pub(super) fn tripped(&self) -> bool {
        self.tripped.load(Ordering::Relaxed)
    }

    pub(super) fn stop(&self) -> bool {
        self.tripped.store(true, Ordering::Relaxed);
        self.token.cancel();
        true
    }
}
