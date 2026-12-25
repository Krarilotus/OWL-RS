//! One-shot hooks passed from the preparer's caller to its worker.

use std::cell::RefCell;

pub enum Stage {
    BeforeClaim,
    WaitingForWriter,
    DuringGrounding,
    BeforeInstall,
    /// A preparer's loop has read its head and is about to look it up in the entry.
    BeforeLookup,
    /// A preparer's worker has returned from its loop.
    Returned,
    /// A waiting write was told its build's end and is about to answer; run on its own
    /// thread, not passed to the worker.
    Told,
}

type Hook = Box<dyn FnOnce() + Send>;
type Hooks = [Option<Hook>; 7];

thread_local! {
    static HOOKS: RefCell<Hooks> = const { RefCell::new([None, None, None, None, None, None, None]) };
}

/// This thread's hook for `stage`, kept from the worker its next preparation starts.
pub(super) fn take_own(stage: Stage) -> Option<Hook> {
    HOOKS.with_borrow_mut(|hooks| hooks[stage as usize].take())
}

pub fn set(stage: Stage, hook: impl FnOnce() + Send + 'static) {
    HOOKS.with_borrow_mut(|hooks| hooks[stage as usize] = Some(Box::new(hook)));
}

pub(super) fn take() -> Hooks {
    HOOKS.with_borrow_mut(std::mem::take)
}

pub(super) fn install(hooks: Hooks) {
    HOOKS.replace(hooks);
}

pub(super) fn run(stage: Stage) {
    if let Some(hook) = HOOKS.with_borrow_mut(|hooks| hooks[stage as usize].take()) {
        hook();
    }
}
