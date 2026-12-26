//! The upgrade of a store (`docs/ops/server-setup.md`, upgrading), stopped at each change it makes
//! on disk, and each change refused. And the first open of a directory, which gives it its role.
//!
//! This binary has its own definitions of the libc functions listed under `in_front_of_libc!`, so it sees each
//! call of them, wherever the store makes it, and a step added later that uses them is stopped too.
//! Not watched are the bytes of a copied file (`std::fs::copy`) and the removal of a directory with
//! all in it (`std::fs::remove_dir_all`), which go by other functions.
//! That needs a binary of its own, and Linux, whose names these are.
#![cfg(all(target_os = "linux", target_env = "gnu"))]
#![allow(clippy::disallowed_methods)] // an earlier version's literals

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{CStr, OsStr, c_char, c_int, c_uint, c_void};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use nrese_engine::{EncodedQuad, Engine, EngineConfig, QuadPattern, TermId};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term};
use nrese_store::{ReadModel, StoreConfig, StoreService, SystemStore};
use parking_lot::Mutex;

/// What the changes in a directory meet.
enum Watch {
    /// The directory is copied into this one before each change: what a stop there leaves.
    Copy(PathBuf),
    /// The change of this number is refused, and with `lasting` each one after it.
    Refuse { at: usize, lasting: bool },
}

struct Watched {
    dir: PathBuf,
    watch: Watch,
    /// The changes so far, each with the function that makes it.
    seen: Vec<(&'static str, PathBuf)>,
}

impl Watched {
    /// Takes note of a change: whether it is refused.
    fn refuses(&mut self, function: &'static str, path: PathBuf) -> bool {
        let number = self.seen.len();
        self.seen.push((function, path));
        match &self.watch {
            // A sync changes nothing a copy shows.
            Watch::Copy(_) if SYNCS.contains(&function) => false,
            Watch::Copy(copies) => {
                copy_dir(&self.dir, &copies.join(format!("{number:04}")));
                false
            }
            Watch::Refuse { at, lasting } => number == *at || (*lasting && number > *at),
        }
    }
}

const SYNCS: [&str; 2] = ["fsync", "fdatasync"];

static WATCHED: Mutex<Vec<Watched>> = Mutex::new(Vec::new());

thread_local! {
    /// Set while this thread is in [`change`], whose own calls are none of the store's.
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn __errno_location() -> *mut c_int;
}

const EIO: c_int = 5;
const CREATES: c_int = 0o100 | 0o1000;

/// Makes a change of `path` by libc's own function, or refuses it. One change is made at a time, so
/// that a copy holds what was on disk at one moment.
fn change<R: From<i8>>(
    function: &'static str,
    path: impl FnOnce() -> PathBuf,
    call: impl FnOnce() -> R,
) -> R {
    if INSIDE.replace(true) {
        return call();
    }
    let mut all = WATCHED.lock();
    let path = path();
    let watched = all
        .iter_mut()
        .find(|watched| path.starts_with(&watched.dir));
    let (result, error) = match watched.map(|watched| watched.refuses(function, path.clone())) {
        Some(true) => (R::from(-1_i8), EIO),
        // Nothing here loses power, and the syncs are most of the time an upgrade takes.
        Some(false) if SYNCS.contains(&function) => (R::from(0_i8), 0),
        _ => {
            let result = call();
            // SAFETY: libc's address of this thread's error number, always valid.
            (result, unsafe { *__errno_location() })
        }
    };
    drop(all);
    drop(path);
    // SAFETY: as above.
    unsafe { *__errno_location() = error };
    INSIDE.set(false);
    result
}

fn of_file(file: c_int) -> PathBuf {
    std::fs::read_link(format!("/proc/self/fd/{file}")).unwrap_or_default()
}

fn named(path: *const c_char) -> PathBuf {
    // SAFETY: the caller hands libc a path, a string that ends in a zero byte.
    let path = unsafe { CStr::from_ptr(path) };
    Path::new(OsStr::from_bytes(path.to_bytes())).to_path_buf()
}

/// Defines each function in front of libc's of the same name: a call is a change of the path named
/// where the condition holds.
macro_rules! in_front_of_libc {
    ($($name:ident($($argument:ident: $type:ty),*) -> $result:ty, $path:expr, if $changes:expr;)*) => {$(
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $name($($argument: $type),*) -> $result {
            let symbol = concat!(stringify!($name), "\0");
            // SAFETY: the symbol ends in a zero byte; -1 (`RTLD_NEXT`) asks for the definition
            // after this binary's, which is libc's.
            let libc = unsafe { dlsym(std::ptr::without_provenance_mut(usize::MAX), symbol.as_ptr().cast()) };
            assert!(!libc.is_null(), "libc has {}", stringify!($name));
            // SAFETY: libc's function of that name has this signature.
            let libc = unsafe {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($type),*) -> $result>(libc)
            };
            // SAFETY: the caller's arguments, as the caller gave them.
            let call = || unsafe { libc($($argument),*) };
            match $changes {
                true => change(stringify!($name), || $path, call),
                false => call(),
            }
        }
    )*};
}

in_front_of_libc! {
    open64(path: *const c_char, flags: c_int, mode: c_uint) -> c_int, named(path), if flags & CREATES != 0;
    write(file: c_int, bytes: *const c_void, count: usize) -> isize, of_file(file), if true;
    writev(file: c_int, parts: *const c_void, count: c_int) -> isize, of_file(file), if true;
    pwrite64(file: c_int, bytes: *const c_void, count: usize, at: i64) -> isize, of_file(file), if true;
    ftruncate64(file: c_int, length: i64) -> c_int, of_file(file), if true;
    fallocate64(file: c_int, mode: c_int, at: i64, length: i64) -> c_int, of_file(file), if true;
    fsync(file: c_int) -> c_int, of_file(file), if true;
    fdatasync(file: c_int) -> c_int, of_file(file), if true;
    rename(from: *const c_char, to: *const c_char) -> c_int, named(to), if true;
    link(from: *const c_char, to: *const c_char) -> c_int, named(to), if true;
    unlink(path: *const c_char) -> c_int, named(path), if true;
    mkdir(path: *const c_char, mode: c_uint) -> c_int, named(path), if true;
    rmdir(path: *const c_char) -> c_int, named(path), if true;
}

/// Runs `upgrade` on `dir` with its changes watched: what it gives, and the changes.
fn watched<R>(
    dir: &Path,
    watch: Watch,
    upgrade: impl FnOnce() -> R,
) -> (R, Vec<(&'static str, PathBuf)>) {
    WATCHED.lock().push(Watched {
        dir: dir.to_path_buf(),
        watch,
        seen: Vec::new(),
    });
    let result = upgrade();
    let mut all = WATCHED.lock();
    let at = all.iter().position(|watched| watched.dir == dir);
    (result, all.swap_remove(at.expect("watched")).seen)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a directory");
    for entry in std::fs::read_dir(from).expect("a listing") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        match entry.file_type().expect("a type").is_dir() {
            true => copy_dir(&entry.path(), &target),
            false => drop(std::fs::copy(entry.path(), target).expect("copied")),
        }
    }
}

fn quad(subject: &str, object: impl Into<Term>) -> Quad {
    let iri = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
    Quad::new(iri(subject), iri("p"), object, GraphName::DefaultGraph)
}

fn plain(value: &str) -> Term {
    Literal::new_simple_literal(value).into()
}

fn untagged(value: &str) -> Term {
    Literal::new_typed_literal(value, Datatype::stored(rdf::LANG_STRING.into_owned())).into()
}

/// A text that fills one commit of a conversion.
fn long() -> String {
    "x".repeat(1 << 20)
}

/// A store of the earlier format in `dir`, two commits long: a long old literal in its checkpoint;
/// in its log another, and the plain string that one becomes.
fn older(dir: &Path) {
    let engine = Engine::open(dir, EngineConfig::default()).expect("a new store");
    for quads in [
        vec![quad("a", untagged(&long()))],
        vec![quad("b", untagged("y")), quad("b", plain("y"))],
    ] {
        let mut tx = engine.transaction();
        for quad in quads {
            let encoded = EncodedQuad {
                subject: tx.intern(quad.subject.as_ref().into()),
                predicate: tx.intern(quad.predicate.as_ref().into()),
                object: tx.intern(quad.object.as_ref()),
                graph: TermId::DEFAULT_GRAPH,
            };
            assert!(tx.insert_encoded(encoded));
        }
        if tx.commit().expect("committed").revision == 1 {
            engine.checkpoint().expect("a checkpoint");
        }
    }
}

/// Opens the store in `dir` for writing; it writes a checkpoint after every commit, and with
/// `archive` keeps the log that covers.
fn open(dir: &Path, archive: bool) -> nrese_store::StoreResult<StoreService> {
    StoreService::new(StoreConfig {
        checkpoint_after_wal_bytes: 1,
        wal_archive: archive,
        ..StoreConfig::on_disk(dir)
    })
}

/// The stated statements, each in N-Quads.
fn held(store: &StoreService) -> BTreeSet<String> {
    let snapshot = store.read_snapshot(None).expect("a snapshot");
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect()
}

/// The texts of the files of originals in `dir`.
fn originals(dir: &Path) -> Vec<String> {
    let files = std::fs::read_dir(dir.join("quarantine"))
        .into_iter()
        .flatten();
    files
        .map(|file| file.expect("an entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .map(|path| std::fs::read_to_string(path).expect("a text"))
        .collect()
}

/// The next open of `dir` ends the upgrade, and the files of originals list every changed statement,
/// each once. `after` says what it was stopped by. With an `image` of the store before the upgrade
/// the log is archived, and a restore from the two goes to the upgrade's end.
fn ends(dir: &Path, after: &str, image: Option<&Path>) {
    let store = open(dir, image.is_some())
        .unwrap_or_else(|error| panic!("{after}: the next open: {error}"));
    let expected = [quad("a", plain(&long())), quad("b", plain("y"))];
    let expected: BTreeSet<String> = expected.iter().map(Quad::to_string).collect();
    assert!(held(&store) == expected, "{after}: the statements");
    assert_eq!(
        store.current_revision(),
        4,
        "{after}: one commit for each literal"
    );
    drop(store);
    if let Some(image) = image {
        let target = tempfile::tempdir().expect("dir");
        let logs = [dir.join("wal-archive"), dir.join("wal")];
        nrese_store::restore_until(image, target.path(), &logs, Some(4), None)
            .unwrap_or_else(|error| panic!("{after}: a restore: {error}"));
        let restored = open(target.path(), false).expect("the restored store opens");
        assert!(
            held(&restored) == expected,
            "{after}: the restored statements"
        );
    }
    let log = std::fs::read_dir(dir.join("wal")).expect("a log");
    let newest = log.map(|file| file.expect("an entry").path()).max();
    let newest = std::fs::read(newest.expect("a log file")).expect("a file");
    assert!(newest.starts_with(b"NRESEWL7"), "{after}: the new format");
    let mut listed: Vec<String> = originals(dir)
        .iter()
        .flat_map(|text| text.lines())
        .map(|line| {
            let line: serde_json::Value = serde_json::from_str(line).expect("JSON");
            line["was"].as_str().expect("a statement").to_owned()
        })
        .collect();
    listed.sort_unstable();
    let changed = [quad("a", untagged(&long())), quad("b", untagged("y"))];
    let changed: Vec<String> = changed.iter().map(|quad| format!("{quad} .")).collect();
    assert!(listed == changed, "{after}: {} originals", listed.len());
}

/// A directory under its physical path, as the system tells it for an open file.
fn directory(holder: &tempfile::TempDir, name: &str) -> PathBuf {
    holder
        .path()
        .canonicalize()
        .expect("a directory")
        .join(name)
}

/// Spec: the upgrade can be stopped at any change it makes on disk, over both its opens. The next
/// open ends it in the same state: the plain strings, one commit for each of the two pieces, the
/// new format, and every original kept, once.
#[test]
fn an_upgrade_stopped_at_any_change_is_ended_by_the_next_open() {
    stopped(false);
}

/// Spec: the same where the store archives its log. A stop loses no record of the archive's: the
/// store can still be restored to any commit of the upgrade.
#[test]
fn an_upgrade_that_archives_its_log_is_ended_by_the_next_open() {
    stopped(true);
}

fn stopped(archive: bool) {
    let holder = tempfile::tempdir().expect("dir");
    let (dir, copies) = (directory(&holder, "store"), directory(&holder, "copies"));
    older(&dir);
    let backup = directory(&holder, "backup");
    let image = archive.then_some(backup.as_path());
    if archive {
        let store = StoreService::new(StoreConfig {
            format: nrese_store::StoreFormat::AsFound,
            ..StoreConfig::on_disk(&dir)
        });
        let store = store.expect("the store opens");
        store.backup_image(&backup).expect("an image");
    }
    let (opened, seen) = watched(&dir, Watch::Copy(copies.clone()), || {
        open(&dir, archive).map(drop)
    });
    opened.expect("the store opens");
    // Each of them is seen: a store that changed a file another way would be watched in vain.
    let functions: BTreeSet<&str> = seen.iter().map(|(function, _)| *function).collect();
    for function in [
        "open64",
        "write",
        "fsync",
        "fdatasync",
        "rename",
        "unlink",
        "mkdir",
    ] {
        assert!(functions.contains(function), "{function} in {functions:?}");
    }
    let archived = dir.join("wal-archive");
    let moved =
        |(function, path): &(&str, PathBuf)| *function == "rename" && path.starts_with(&archived);
    assert_eq!(
        seen.iter().any(moved),
        archive,
        "log files moved to the archive"
    );
    for (number, (function, path)) in seen.iter().enumerate() {
        let copy = copies.join(format!("{number:04}"));
        if !SYNCS.contains(function) {
            ends(
                &copy,
                &format!(
                    "stopped before change {number}, {function} {}",
                    path.display()
                ),
                image,
            );
        }
    }
    ends(&dir, "not stopped", image);
}

/// Each change is refused in turn, with `lasting` every later one too.
fn refused(lasting: bool) {
    let holder = tempfile::tempdir().expect("dir");
    let before = directory(&holder, "before");
    older(&before);
    let as_found = held(
        &StoreService::new(StoreConfig {
            format: nrese_store::StoreFormat::AsFound,
            ..StoreConfig::on_disk(&before)
        })
        .expect("the store opens"),
    );
    for at in 0.. {
        let dir = directory(&holder, "store");
        copy_dir(&before, &dir);
        let (opened, seen) = watched(&dir, Watch::Refuse { at, lasting }, || {
            open(&dir, false).map(|store| held(&store))
        });
        let Some((function, path)) = seen.get(at) else {
            assert!(at > 20, "{at} changes");
            opened.expect("nothing was refused");
            break;
        };
        let after = format!("change {at} refused, {function} {}", path.display());
        if let Ok(held) = opened {
            let values = held
                .iter()
                .filter(|statement| statement.contains("langString"));
            assert!(
                held == as_found || values.count() == 0,
                "{after}: half the values"
            );
        }
        ends(&dir, &after, None);
        std::fs::remove_dir_all(&dir).expect("removed");
    }
}

/// Spec: where the system refuses a change once, the store opens with all of its old values or with
/// none, or it doesn't open. The next open ends the upgrade as above.
#[test]
fn an_upgrade_refused_a_change_is_ended_by_the_next_open() {
    refused(false);
}

/// Spec: the same where every later change is refused too, as on a disk that fails or is full.
#[test]
fn an_upgrade_refused_every_later_change_is_ended_by_the_next_open() {
    refused(true);
}

/// Spec (`docs/ops/server-setup.md`, data directories): a directory gets the same role whenever its first
/// open is stopped: before the role is written nothing else in it has changed, and after it the file
/// says it. A new directory, one that holds a repository and one that holds the server's own store.
#[test]
fn a_first_open_stopped_at_any_change_leaves_the_role_to_the_next() {
    let system = |data: &Path| {
        let runtime = std::sync::Arc::new(nrese_store::Runtime::new(0, 0));
        SystemStore::beside(&StoreConfig::on_disk(data), runtime).map(drop)
    };
    let repository = |data: &Path| open(&data.join("system"), false).map(drop);
    let own = nrese_store::access::STATE_GRAPH;
    for (graph, role) in [
        (None, "repository"),
        (Some(""), "repository"),
        (Some(own), "system"),
    ] {
        let holder = tempfile::tempdir().expect("dir");
        let (data, copies) = (directory(&holder, "data"), directory(&holder, "copies"));
        let dir = data.join("system");
        std::fs::create_dir_all(&dir).expect("a directory");
        if let Some(graph) = graph {
            let engine = Engine::open(&dir, EngineConfig::default()).expect("a new store");
            let mut statement = quad("a", plain("a"));
            if !graph.is_empty() {
                statement.graph_name = NamedNode::new_unchecked(graph).into();
            }
            let mut tx = engine.transaction();
            assert!(tx.insert(statement.as_ref()));
            tx.commit().expect("committed");
        }
        let opens = |data: &Path| match role {
            "system" => system(data),
            _ => repository(data),
        };
        let before = contents(&dir);
        let (opened, seen) = watched(&dir, Watch::Copy(copies.clone()), || opens(&data));
        opened.expect("the directory opens");
        let said = format!("role {role}\n");
        let mut undecided = 0;
        for (number, (function, path)) in seen.iter().enumerate() {
            if SYNCS.contains(function) {
                continue;
            }
            let after = format!(
                "{role}, stopped before change {number}, {function} {}",
                path.display()
            );
            let stopped = directory(&holder, &format!("stopped-{number}"));
            std::fs::create_dir(&stopped).expect("a directory");
            let dir = stopped.join("system");
            std::fs::rename(copies.join(format!("{number:04}")), &dir).expect("moved");
            if !dir.join("store.role").exists() {
                undecided += 1;
                assert!(contents(&dir) == before, "{after}: changed");
            }
            opens(&stopped).unwrap_or_else(|error| panic!("{after}: {error}"));
            let file = std::fs::read_to_string(dir.join("store.role")).expect("a role");
            assert_eq!(file, said, "{after}");
            if role == "system" {
                assert!(repository(&stopped).is_err(), "{after}: a repository too");
            }
        }
        assert!(
            undecided > 1 && undecided < seen.len(),
            "{role}: {undecided} of {}",
            seen.len()
        );
    }
}

/// The files in `dir` with their bytes, but the lock file and the role on its way to its name.
fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("a listing") {
        let path = entry.expect("an entry").path();
        let name = PathBuf::from(path.file_name().expect("a name"));
        if path.is_dir() {
            let within = contents(&path).into_iter();
            found.push((name.clone(), Vec::new()));
            found.extend(within.map(|(inner, bytes)| (name.join(inner), bytes)));
        } else if name != Path::new("LOCK") && name != Path::new("store.role.tmp") {
            found.push((name, std::fs::read(&path).expect("a file")));
        }
    }
    found.sort_unstable();
    found
}
