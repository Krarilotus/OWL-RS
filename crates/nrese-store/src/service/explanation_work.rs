use std::sync::atomic::{AtomicUsize, Ordering};

/// Read and proof stages observed in fault-point builds, shared by a store's clones.
#[derive(Default)]
pub(super) struct ExplanationWork([AtomicUsize; 6]);

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Snapshot,
    Envelope,
    ViewAdmission,
    Program,
    Proof,
    OntologyLookup,
}

impl ExplanationWork {
    pub(super) fn record(&self, stage: Stage) {
        self.0[stage as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn counts(&self) -> [usize; 6] {
        self.0.each_ref().map(|count| count.load(Ordering::Relaxed))
    }
}
