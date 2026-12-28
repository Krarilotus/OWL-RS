use thiserror::Error;

pub type EngineResult<T> = Result<T, EngineError>;

#[derive(Debug, Error)]
pub enum EngineError {
    /// Work refused by its memory budget before it allocated: nothing was changed.
    #[error("not enough memory: {0}")]
    MemoryLimit(#[from] nrese_exec::BudgetExceeded),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage corruption: {0}")]
    Corruption(String),
    #[error("invalid engine configuration: {0}")]
    Configuration(String),
    #[error("term {0:#x} is not known to the dictionary")]
    UnknownTerm(u64),
    #[error("the write-ahead log failed earlier; reopen the engine to recover")]
    WalPoisoned,
    #[error("maintenance ended: {0}")]
    MaintenanceEnded(&'static str),
    /// Its caller doesn't open what was recovered in this directory ([`crate::Judge`]): nothing
    /// was written there.
    #[error("{0} was not opened: its caller refused what it holds")]
    Refused(std::path::PathBuf),
    /// A commit's note ([`crate::Transaction::note_commit`]) refused it: nothing of the commit
    /// was written, and the log takes the next one.
    #[error("the commit's note refused it: {0}")]
    CommitNoteRefused(std::io::Error),
    /// A write that may be on disk without its revision being served: a commit whose record or
    /// journal was cut off, a bulk load or rematerialisation whose checkpoint's placement is
    /// unknown or couldn't be mapped. The engine takes no more writes, and reopening it
    /// recovers whatever is on disk.
    #[error(
        "revision {revision} may be committed but isn't served; the engine takes no more writes: reopen it to recover what is on disk"
    )]
    CommitUnsettled { revision: u64 },
    #[error("transaction too large for one WAL record ({bytes} bytes); use the bulk loader")]
    TransactionTooLarge { bytes: u64 },
    #[error("data directory {0} is locked by another process")]
    Locked(std::path::PathBuf),
    #[error(
        "an unfinished restore: a restore of the image alone finishes when the same is run again. To restore another image there, delete restore.pending, checkpoint-*.nck, checkpoint-*.nck.placing and wal/ in this directory, and nothing else; a point-in-time restore also needs wal-cut/ deleted and then an empty directory, which a server's own directory is not"
    )]
    UnfinishedRestore,
    #[error("{0} uses an unsupported storage format; reload the data into a new directory")]
    UnsupportedFormat(std::path::PathBuf),
    /// A speculative transaction ([`crate::Engine::speculative`]) was asked to commit.
    #[error("a speculative transaction can't commit")]
    Speculative,
    /// The engine's writer or checkpoint slot (named) is held, and the caller is a Rayon pool
    /// thread, which never waits for it: the holder's parallel work may need that thread.
    /// Retry later, or ask from a thread of no pool.
    #[error("the engine's {0} slot is busy, and a Rayon pool thread doesn't wait for it")]
    SlotBusy(&'static str),
    /// The write-ahead log no longer holds the records a replica asked for
    /// ([`crate::Engine::log_since`]): it starts again from an image of revision `oldest`
    /// or later.
    #[error(
        "the log holds no records after revision {oldest} that were asked for; start from an image"
    )]
    LogTruncated { oldest: u64 },
    /// A triple term nested deeper than the engine's limit
    /// ([`crate::EngineConfig::max_triple_term_depth`]): refused before anything of it was
    /// interned or written.
    #[error(transparent)]
    TermTooDeep(#[from] nrese_rdf::TermTooDeep),
    /// A new statement's object that is or holds a literal of `rdf:langString` or
    /// `rdf:dirLangString` without a language tag, which RDF doesn't have: refused before
    /// anything of it was interned.
    #[error("a literal of rdf:langString or rdf:dirLangString needs a language tag: {0}")]
    UntaggedLanguageString(String),
    /// A local change of a read replica's content ([`crate::EngineConfig::replica`]),
    /// refused: a writer, a commit, a bulk load, a rematerialisation or new system vocabulary.
    #[error("a read replica takes no local write: its content comes only from its primary's log")]
    ReplicaWrite,
    /// A replicated batch, well formed and what its answer says, whose dictionary entries
    /// don't continue this engine's ([`crate::Engine::apply_log`]): refused with the engine as
    /// it was. Applying it again can't succeed; the replica starts again from an image.
    #[error("a replicated batch doesn't continue this engine's dictionary: {0}")]
    LogMismatch(String),
}

/// Refuses a new statement's `object` that is or holds an untagged language string
/// ([`EngineError::UntaggedLanguageString`]).
#[inline]
pub(crate) fn check_tagged(object: nrese_rdf::TermRef<'_>) -> EngineResult<()> {
    match object.holds_untagged() {
        false => Ok(()),
        true => Err(untagged(object)),
    }
}

/// [`check_tagged`] for the infallible inserts, whose callers hand in none: a panic.
#[inline]
pub(crate) fn assert_tagged(object: nrese_rdf::TermRef<'_>) {
    if object.holds_untagged() {
        panic!("{}", untagged(object));
    }
}

#[cold]
fn untagged(object: nrese_rdf::TermRef<'_>) -> EngineError {
    EngineError::UntaggedLanguageString(object.to_string().chars().take(300).collect())
}
