//! What reading a request's text is charged to: the request's memory budget, which its
//! holder keeps (the store, over `nrese-exec`'s envelopes). A reader takes what it copies out
//! of the text or its declarations before it holds it; the holder releases the charge with
//! what the reading made.

use std::fmt;
use std::sync::Arc;

/// The memory budget a reading is charged to.
pub trait Charge: fmt::Debug + Send + Sync {
    /// Takes `bytes` more, or [`Refused`] when the budget has no room for them.
    fn take(&self, bytes: usize) -> Result<(), Refused>;

    /// Gives back `bytes` it took, for what the reading made and dropped.
    fn release(&self, bytes: usize);
}

/// The budget had no room: the reading stops, and is never read as a syntax error. It
/// carries the budget's own refusal, for the budget's holder to read back.
#[derive(Clone, Debug)]
pub struct Refused(pub Arc<dyn std::error::Error + Send + Sync>);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// The same refusal: one budget's answer, however many errors carry it.
impl PartialEq for Refused {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Refused {}

impl std::error::Error for Refused {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}
