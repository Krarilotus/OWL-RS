//! Whether a file a load reads is still the one it opened (docs/design/quarantine.md, section 2).

use std::fs::{self, File, Metadata};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::SystemTime;

use nrese_rdf_io::{RdfFormat, RdfSyntaxError};

/// What tells a file from another, and from itself once it is written again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileVersion {
    length: u64,
    written: SystemTime,
    /// Its device and number, and when it last changed, which no program sets.
    #[cfg(unix)]
    node: (u64, u64, i64, i64),
}

impl FileVersion {
    /// Of a plain file; `None` for anything else, and where that can't be told.
    pub(crate) fn of(state: io::Result<Metadata>) -> Option<Self> {
        let state = state.ok().filter(Metadata::is_file)?;
        Some(Self {
            length: state.len(),
            written: state.modified().ok()?,
            #[cfg(unix)]
            node: (state.dev(), state.ino(), state.ctime(), state.ctime_nsec()),
        })
    }

    /// Whether `path` leads to this one.
    pub(super) fn at(self, path: &Path) -> bool {
        Self::of(fs::metadata(path)) == Some(self)
    }

    /// `error` without its line, if that may have been counted in another file than `version`, the
    /// one read: in N-Triples and N-Quads the lines before a part are counted through `path`.
    pub(crate) fn unplaced(
        version: Option<Self>,
        (format, path): (RdfFormat, &Path),
        error: &RdfSyntaxError,
    ) -> Option<RdfSyntaxError> {
        let counted = matches!(format, RdfFormat::NTriples | RdfFormat::NQuads);
        let elsewhere = || !version.is_some_and(|version| version.at(path));
        (counted && error.knows_lines() && elsewhere()).then(|| error.clone().without_lines())
    }

    /// The file at `path`, if it is this one. Asked before it is opened too: a pipe would wait.
    pub(super) fn open(self, path: &Path) -> Option<File> {
        self.at(path).then(|| File::open(path).ok()).flatten()
    }

    /// How many bytes it has from `offset` on.
    pub(super) fn after(self, offset: u64) -> u64 {
        self.length.saturating_sub(offset)
    }

    /// Whether `file` is still this one: asked after a reading, so that a change during it counts.
    pub(super) fn is(self, file: &File) -> bool {
        Self::of(file.metadata()) == Some(self)
    }
}
