//! A store whose process was killed, and its reopen.
//!
//! `--killed`, a case's set-up: this program started once more with the same arguments. That child loads,
//! commits, says what its store holds (`DIR.killed.json`) and waits with it open, until it is killed
//! (`SIGKILL`). So nothing closes the store, every commit was acknowledged, and the log ends whole: a
//! crash in the middle of an append, which leaves a torn end, is another case. So is a crash of the
//! machine: here it kept running, and has the files in memory. Beside the store stays a copy without its
//! log (`DIR.without-log`).
//!
//! `--reopened`, a fresh process each time: the store's open, then, as the server does after it, whether
//! its inferences are current, rebuilt where they aren't (`settle_ms`), then the queries. The `reopen`
//! section's `proof` is `held`, or says which of four points failed:
//! 1. the store holds what it held when it was killed;
//! 2. the replay: its copy without the log lacks every commit that the child was given (`replayed` tells
//!    how many it lacks), so they came from the log;
//! 3. the log as it was: its file as long as at the kill, and no checkpoint written, so the next process
//!    replays the same;
//! 4. the inferences: current as they were opened, not rebuilt. Asked with `--reason` only.

use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use nrese_reasoner::RuleProgram;
use nrese_store::{StoreConfig, StoreService};
use serde_json::{Value, json};

use crate::disk::{self, Held};

pub const KILLED: &str = "--killed";
pub const TO_BE_KILLED: &str = "--to-be-killed";

fn beside(store: &Path, what: &str) -> PathBuf {
    let mut name = store.as_os_str().to_owned();
    name.push(what);
    name.into()
}

fn killed_file(store: &Path) -> PathBuf {
    beside(store, ".killed.json")
}

fn without_log(store: &Path) -> PathBuf {
    beside(store, ".without-log")
}

/// What a store holds, and how long its log is on disk. (The store's own count of it,
/// `wal_bytes_since_checkpoint`, starts at zero with each open.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    held: Held,
    log: u64,
}

fn state(store: &StoreService, dir: &Path) -> io::Result<State> {
    Ok(State {
        held: disk::held(store),
        log: disk::log_length(dir)?,
    })
}

/// Two functions of the C library's 2.39 that the standard library's `Command` names, defined here:
/// left to the linker, they tie a lab built on such a host to that version, and it doesn't start in
/// an image with an older one. `Command` calls them only where a program asks for its child's pidfd,
/// which the lab never does; they say that there is none.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod not_from_the_c_library {
    use std::ffi::{c_char, c_int, c_void};

    const ENOSYS: c_int = 38;

    #[unsafe(no_mangle)]
    extern "C" fn pidfd_spawnp(
        _pidfd: *mut c_int,
        _path: *const c_char,
        _actions: *const c_void,
        _attributes: *const c_void,
        _arguments: *const *mut c_char,
        _environment: *const *mut c_char,
    ) -> c_int {
        ENOSYS
    }

    #[unsafe(no_mangle)]
    extern "C" fn pidfd_getpid(_pidfd: c_int) -> c_int {
        -1
    }
}

#[cfg(unix)]
fn was_killed(ended: ExitStatus) -> bool {
    std::os::unix::process::ExitStatusExt::signal(&ended) == Some(9)
}

#[cfg(not(unix))]
fn was_killed(_: ExitStatus) -> bool {
    false
}

/// An earlier set-up's word for `store` would be taken for the child's, which would be killed at once.
fn refuse_a_leftover(store: &Path) -> Result<(), String> {
    let file = killed_file(store);
    match file.exists() {
        true => Err(format!(
            "{} is there from an earlier --killed: remove it with its store",
            file.display()
        )),
        false => Ok(()),
    }
}

/// The set-up: a child with this process's arguments, killed once it has said that its commits are done.
pub fn prepare(store: &Path) -> Result<(), Box<dyn Error>> {
    refuse_a_leftover(store)?;
    let arguments = std::env::args_os().skip(1).map(|arg| match arg == KILLED {
        true => TO_BE_KILLED.into(),
        false => arg,
    });
    let mut child = Command::new(std::env::current_exe()?)
        .args(arguments)
        .stdin(Stdio::piped())
        .spawn()?;
    while !killed_file(store).exists() {
        if let Some(ended) = child.try_wait()? {
            return Err(format!("not killed, it ended by itself: {ended}").into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill()?;
    let ended = child.wait()?;
    if !was_killed(ended) {
        return Err(format!("not killed by the signal: {ended}").into());
    }
    let copy = without_log(store);
    disk::copy(store, &copy)?;
    fs::remove_dir_all(copy.join("wal"))?;
    eprintln!("killed: {ended}");
    Ok(())
}

/// The child, its commits done: says what `store` in `dir` holds and how many commits it was given in
/// `file`, then waits to be killed. Without a parent any more it ends.
pub fn wait(store: &StoreService, dir: &Path, file: &Path) -> Result<(), Box<dyn Error>> {
    let updates = fs::read_to_string(file)?;
    let commits = updates.lines().filter(|line| !line.trim().is_empty());
    let State { held, log } = state(store, dir)?;
    let written = beside(dir, ".killed.tmp");
    let (revision, quads, inferred) = held;
    let said = json!({"revision": revision, "quads": quads, "inferred": inferred, "log": log, "commits": commits.count()});
    fs::write(&written, said.to_string())?;
    fs::rename(&written, killed_file(dir))?;
    io::stdin().read_to_end(&mut Vec::new())?;
    Err("nobody killed it".into())
}

/// The inferences after an open: whether they were current, and how long it took to say so or to rebuild.
pub struct Settled {
    current: bool,
    took: Duration,
}

pub fn settle(
    store: &StoreService,
    program: Option<&RuleProgram>,
) -> Result<Settled, Box<dyn Error>> {
    let at = Instant::now();
    let stale = program.filter(|program| !store.reasoning_is_current(*program));
    if let Some(program) = stale {
        store.rematerialise(program)?;
    }
    Ok(Settled {
        current: stale.is_none(),
        took: at.elapsed(),
    })
}

/// The points that failed: `killed` is the store's state at the kill, after `commits`, `opened` after the
/// reopen, which replayed `replayed` commits and wrote `checkpoints`.
fn failed(
    (killed, commits): (State, u64),
    (opened, replayed): (State, u64),
    checkpoints: u64,
    current: bool,
) -> Vec<String> {
    let mut failed = Vec::new();
    let (was, is) = (killed.held, opened.held);
    if was != is {
        failed.push(format!("1 killed with {was:?}, opened with {is:?}"));
    }
    if replayed != commits || commits == 0 {
        failed.push(format!("2 {replayed} of {commits} commits replayed"));
    }
    if killed.log != opened.log || checkpoints > 0 {
        let (was, is) = (killed.log, opened.log);
        failed.push(format!(
            "3 a log of {was} bytes, then of {is}; {checkpoints} checkpoints written"
        ));
    }
    if !current {
        failed.push("4 the inferences were rebuilt".to_owned());
    }
    failed
}

/// The `reopen` section, after everything timed on `store`, which `config` opened.
pub fn proof(
    store: &StoreService,
    config: &StoreConfig,
    settled: &Settled,
) -> Result<String, Box<dyn Error>> {
    let dir = &config.data_dir;
    let said: Value = serde_json::from_str(&fs::read_to_string(killed_file(dir))?)?;
    let field = |name: &str| said[name].as_u64().ok_or(format!("no {name} at the kill"));
    let killed = State {
        held: (field("revision")?, field("quads")?, field("inferred")?),
        log: field("log")?,
    };
    let (opened, checkpoints) = (state(store, dir)?, store.engine_stats().checkpoints);
    let at = Instant::now();
    let copy = StoreService::new(StoreConfig {
        data_dir: without_log(dir),
        ..config.clone()
    })?;
    let alone = at.elapsed().as_secs_f64() * 1e3;
    let (revision, log) = (opened.held.0, opened.log);
    let replayed = revision.saturating_sub(copy.current_revision());
    let killed = (killed, field("commits")?);
    let failed = failed(killed, (opened, replayed), checkpoints, settled.current);
    let proof = match failed.is_empty() {
        true => "held".to_owned(),
        false => format!("failed: {}", failed.join("; ")),
    };
    let settle = settled.took.as_secs_f64() * 1e3;
    eprintln!("reopened: {proof}; {replayed} commits from a log of {log} bytes");
    Ok(format!(
        "{{\"revision\": {revision}, \"replayed\": {replayed}, \"log_bytes\": {log}, \"settle_ms\": {settle:.4}, \
         \"without_log_ms\": {alone:.4}, \"proof\": {proof:?}}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::{State, failed, killed_file, refuse_a_leftover};

    /// Spec: a lab built on a newer host runs in the benchmarks' image, whose C library is 2.36, so
    /// it asks for no later version of it. Built on an older host this holds by itself.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn the_program_asks_for_no_c_library_newer_than_the_image_s() {
        let program = std::fs::read(std::env::current_exe().expect("this program")).expect("read");
        // The names in its version table end with a zero byte, each a string of its own. That is
        // enough here: this program carries no such string as a text, whole and between zero bytes.
        let newest = program
            .split(|&byte| byte == 0)
            .filter_map(|name| std::str::from_utf8(name.strip_prefix(b"GLIBC_2.")?).ok())
            .filter_map(|minor| minor.split('.').next()?.parse::<u32>().ok())
            .max()
            .expect("a program for this C library asks for some version of it");
        assert!(newest <= 36, "GLIBC_2.{newest}");
    }

    const KILLED: State = State {
        held: (30, 100, 7),
        log: 500,
    };

    /// Spec: the store opens with what it held when it was killed, not with less or more.
    #[test]
    fn a_store_that_lost_a_commit_is_not_the_one_that_was_killed() {
        assert!(failed((KILLED, 20), (KILLED, 20), 0, true).is_empty());
        for held in [(29, 100, 7), (30, 99, 7), (30, 100, 6), (31, 100, 7)] {
            let opened = State { held, ..KILLED };
            let points = failed((KILLED, 20), (opened, 20), 0, true);
            assert!(
                points.len() == 1 && points[0].starts_with("1 "),
                "{points:?}"
            );
        }
    }

    /// Spec: every commit given is replayed. Where a checkpoint already held some or all of them, or one
    /// was refused, fewer are; and no commits prove nothing.
    #[test]
    fn every_commit_given_is_replayed() {
        for replayed in [0, 1, 19] {
            let points = failed((KILLED, 20), (KILLED, replayed), 0, true);
            assert_eq!(points, [format!("2 {replayed} of 20 commits replayed")]);
        }
        assert_eq!(failed((KILLED, 0), (KILLED, 0), 0, true).len(), 1);
    }

    /// Spec: what an earlier set-up left beside a store is refused by its name, and left there.
    #[test]
    fn a_leftover_of_an_earlier_kill_is_refused() {
        let dir = tempfile::tempdir().expect("a directory");
        let store = dir.path().join("store");
        assert_eq!(refuse_a_leftover(&store), Ok(()));
        std::fs::write(killed_file(&store), "{}").expect("written");
        let refused = refuse_a_leftover(&store).expect_err("refused");
        assert!(refused.contains("store.killed.json"), "{refused}");
        assert!(killed_file(&store).exists());
    }

    /// Spec: an open that shortens the log or writes a checkpoint leaves the next process another
    /// store, and rebuilt inferences are no replayed ones.
    #[test]
    fn an_open_that_writes_or_rebuilds_is_not_a_replay_alone() {
        let shorter = State { log: 0, ..KILLED };
        for (opened, checkpoints) in [(shorter, 0), (KILLED, 1)] {
            let points = failed((KILLED, 20), (opened, 20), checkpoints, true);
            assert!(
                points.len() == 1 && points[0].starts_with("3 "),
                "{points:?}"
            );
        }
        let rebuilt = failed((KILLED, 20), (KILLED, 20), 0, false);
        assert_eq!(rebuilt, ["4 the inferences were rebuilt"]);
    }
}
