//! Blocking work whose HTTP answer comes from its record.

use std::any::Any;
use std::future::pending;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use nrese_exec::terminal::{Guard, Terminal, terminal};
use nrese_store::mutation::{MutationCommitReport, MutationState, MutationTicket};
use tokio::time::{Instant, sleep_until};

use crate::error::ApiError;

#[derive(Clone)]
enum End<T> {
    Returned(Result<T, ApiError>),
    Cancelled,
    Fallback(Option<MutationState>),
}

// If the queued task never runs, field drop order releases the work, records
// the fallback end, then releases the held value (lifecycle rule 5).
struct Held<T, H, W> {
    work: W,
    guard: Guard<End<T>>,
    value: Option<H>,
    #[cfg(test)]
    pause: Option<tests::PauseAfterEnd>,
}

impl<T, H, W> Held<T, H, W>
where
    W: FnOnce(Option<&mut H>) -> End<T>,
{
    fn finish(self) {
        // On unwind, the bindings drop in reverse order so the guard records the end
        // before releasing the held value.
        let Self {
            mut value,
            guard,
            work,
            #[cfg(test)]
            pause,
        } = self;
        let outcome = work(value.as_mut());
        guard.finish(outcome);
        #[cfg(test)]
        if let Some(pause) = pause {
            pause.wait();
        }
        drop(value);
    }
}

/// A panic's text for one log line: its control characters escaped, 500 characters at most.
fn panic_text(panic: &(dyn Any + Send)) -> String {
    let text = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("a panic without a text");
    text.chars()
        .flat_map(char::escape_debug)
        .take(500)
        .collect()
}

fn spawn<T: Clone + Send + Sync + 'static, H: Send + 'static>(
    repository: String,
    held: Option<H>,
    fallback: impl FnOnce() -> End<T> + Send + 'static,
    work: impl FnOnce(Option<&mut H>) -> End<T> + Send + 'static,
) -> Terminal<End<T>> {
    let (end, guard) = terminal(fallback);
    let held = Held {
        work,
        guard,
        value: held,
        #[cfg(test)]
        pause: tests::PAUSE_AFTER_END.take(),
    };
    drop(tokio::task::spawn_blocking(move || {
        // The unwind has recorded the fallback end, which doesn't tell the panic: the log does.
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| held.finish())) {
            let panic = panic_text(&*panic);
            tracing::error!(%repository, %panic, "a request's work panicked");
        }
    }));
    end
}

pub(super) const UNKNOWN_OUTCOME: &str =
    "whether it was applied is unknown: read the data before sending it again";

/// The one answer to a write whose outcome is unknown, whichever route it came by.
pub(crate) fn unknown() -> ApiError {
    ApiError::internal(UNKNOWN_OUTCOME)
}

pub(super) enum LostCancel<'a> {
    AwaitEnd,
    /// Only M1 transaction cells may use this. ENDED gets 503 after grace because
    /// the worker may still be building the error body. A retry of the same cell
    /// reaches the recorded error.
    #[allow(dead_code)]
    Grace(Duration, &'a str),
}

struct CancelOnDrop<'a>(Option<&'a MutationTicket>);

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.0 {
            ticket.cancel();
        }
    }
}

pub(super) async fn run<H: Send + 'static>(
    repository: &str,
    ticket: MutationTicket,
    timeout: Duration,
    timeout_message: &str,
    after_cancel: LostCancel<'_>,
    held: Option<H>,
    work: impl FnOnce(&MutationTicket, Option<&mut H>) -> Result<MutationCommitReport, ApiError>
    + Send
    + 'static,
) -> Result<MutationCommitReport, ApiError> {
    let deadline = Instant::now() + timeout;
    let fallback = ticket.clone();
    let worker = ticket.clone();
    let named = repository.to_owned();
    let end = spawn(
        repository.to_owned(),
        held,
        move || End::Fallback(Some(fallback.end_pending())),
        move |held| match work(&worker, held) {
            Ok(report) => End::Returned(Ok(report)),
            Err(error) => match worker.end_pending() {
                MutationState::Cancelled => End::Cancelled,
                state @ (MutationState::Entered | MutationState::Published) => {
                    // The answer says only what is known of the write: the log names the cause,
                    // unless the work has logged it with this very answer.
                    if !matches!(&error, ApiError::Internal(told) if told == UNKNOWN_OUTCOME) {
                        tracing::error!(repository = %named, %error, "a write failed inside its commit");
                    }
                    End::Fallback(Some(state))
                }
                _ => End::Returned(Err(error)),
            },
        },
    );
    let mut cancel_on_drop = CancelOnDrop(Some(&ticket));
    let first = end.wait_or(sleep_until(deadline)).await;
    // At the deadline the explicit cancel below asks the worker to stop even if it
    // already claimed an answer. A finished worker needs no stop request.
    cancel_on_drop.0 = None;
    let record = match first {
        Some(record) => Some(record),
        None if ticket.cancel() => Some(End::Cancelled),
        None => match after_cancel {
            LostCancel::AwaitEnd => end.wait_or(pending()).await,
            LostCancel::Grace(duration, message) => {
                match end.wait_or(sleep_until(Instant::now() + duration)).await {
                    Some(record) => Some(record),
                    None => {
                        return ticket.published().ok_or_else(|| ApiError::busy(message));
                    }
                }
            }
        },
    };
    match record {
        Some(End::Returned(result)) => result,
        Some(End::Cancelled | End::Fallback(Some(MutationState::Cancelled))) => {
            Err(ApiError::timeout(timeout_message))
        }
        Some(End::Fallback(Some(MutationState::Pending))) => Err(ApiError::internal(
            "the requested change was not published; send it again",
        )),
        Some(End::Fallback(Some(MutationState::Committing | MutationState::Ended))) => {
            Err(ApiError::internal("the requested change was not published"))
        }
        Some(End::Fallback(Some(MutationState::Published))) => {
            ticket.published().ok_or_else(unknown)
        }
        Some(End::Fallback(Some(MutationState::Entered) | None)) | None => Err(unknown()),
    }
}

/// The load carries no request deadline or publication marks. A lost worker leaves an
/// unknown outcome even if it might have changed the data.
pub(super) async fn untracked<T: Clone + Send + Sync + 'static>(
    repository: &str,
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let end = spawn(
        repository.to_owned(),
        None::<()>,
        || End::Fallback(None),
        |_| End::Returned(work()),
    );
    match end.wait_or(pending()).await {
        Some(End::Returned(result)) => result,
        _ => Err(unknown()),
    }
}

#[cfg(test)]
mod tests;
