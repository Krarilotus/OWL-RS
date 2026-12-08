use std::cell::Cell;

use nrese_exec::memory::MemoryWatch;

use crate::{StoreError, StoreResult};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopped {
    Caller,
    Memory,
}

pub(crate) struct AssessmentMemory;

/// The independent reasons an asserted-view assessment can stop, and the process watch its
/// reader admits an allocation of a grain or more by (none: no process watch).
#[derive(Clone, Copy)]
pub(crate) struct AssessmentStop<'a> {
    caller: &'a dyn Fn() -> bool,
    memory: &'a dyn Fn() -> bool,
    room: Option<&'a MemoryWatch>,
}

impl<'a> AssessmentStop<'a> {
    pub(crate) fn new(
        caller: &'a dyn Fn() -> bool,
        memory: &'a dyn Fn() -> bool,
        room: Option<&'a MemoryWatch>,
    ) -> Self {
        Self {
            caller,
            memory,
            room,
        }
    }

    pub(crate) fn room(self) -> Option<&'a MemoryWatch> {
        self.room
    }

    pub(crate) fn check_caller(self) -> StoreResult<()> {
        if (self.caller)() {
            Err(StoreError::MaterialisationCancelled)
        } else {
            Ok(())
        }
    }

    /// Mapper and index scans take a Boolean stop. Retain the reason at the
    /// poll that stopped them, so a later sample cannot change the answer.
    pub(crate) fn run<T>(
        self,
        assess: impl FnOnce(&dyn Fn() -> bool) -> StoreResult<T>,
    ) -> StoreResult<Result<T, AssessmentMemory>> {
        let stopped = Cell::new(None);
        let stop = || {
            if (self.caller)() {
                stopped.set(Some(Stopped::Caller));
            } else if stopped.get().is_none() && (self.memory)() {
                stopped.set(Some(Stopped::Memory));
            }
            stopped.get().is_some()
        };
        let result = if stop() {
            Err(StoreError::MaterialisationCancelled)
        } else {
            assess(&stop)
        };
        self.check_caller()?;
        match stopped.get() {
            Some(Stopped::Caller) => Err(StoreError::MaterialisationCancelled),
            Some(Stopped::Memory) => Ok(Err(AssessmentMemory)),
            None => match result {
                Err(error) if error.memory_refusal().is_some() => Ok(Err(AssessmentMemory)),
                result => result.map(Ok),
            },
        }
    }
}
