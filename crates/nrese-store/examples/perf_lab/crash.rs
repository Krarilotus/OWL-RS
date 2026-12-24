//! A store whose process was killed, and its reopen.
//!
//! `--killed`, a case's set-up: this program started once more with the same arguments. That child loads,
//! commits, says what its store holds (`DIR.killed.json`) and waits with it open, until it is killed
//! (`SIGKILL`). So nothing closes the store, every commit was acknowledged, and the log ends whole: a
//! crash in the middle of an append, which leaves a torn end, is another case. Beside the store stays a
//! copy without its log (`DIR.without-log`).
//!
//! `--reopened`, a fresh process each time: the store's open, then, as the server does after it, whether
//! its inferences are current, rebuilt where they aren't (`settle_ms`), then the queries. The `reopen`
//! section's `proof` is `held`, or says which of three points failed:
//! 1. the replay: the store holds what it held when it was killed, and its copy without the log is at an
//!    earlier revision, so the commits since came from the log (`replayed` tells how many);
//! 2. the log as it was: its file as long as at the kill, and no checkpoint written, so the next process
//!    replays the same;
//! 3. the inferences: current as they were opened, not rebuilt.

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

#[cfg(unix)]
fn was_killed(ended: ExitStatus) -> bool {
    std::os::unix::process::ExitStatusExt::signal(&ended) == Some(9)
}

#[cfg(not(unix))]
fn was_killed(_: ExitStatus) -> bool {
    false
}

/// The set-up: a child with this process's arguments, killed once it has said that its commits are done.
pub fn prepare(store: &Path) -> Result<(), Box<dyn Error>> {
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

/// The child, its commits done: says what `store` in `dir` holds, then waits to be killed. Without a
/// parent any more it ends.
pub fn wait(store: &StoreService, dir: &Path) -> Result<(), Box<dyn Error>> {
    let State { held, log } = state(store, dir)?;
    let written = beside(dir, ".killed.tmp");
    let (revision, quads, inferred) = held;
    let said = json!({"revision": revision, "quads": quads, "inferred": inferred, "log": log});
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

/// The points that failed: `killed` is the store's state at the kill, `opened` after the reopen, which
/// wrote `checkpoints`; the copy without its log opened at `earlier`.
fn failed(
    killed: State,
    opened: State,
    checkpoints: u64,
    earlier: u64,
    current: bool,
) -> Vec<String> {
    let mut failed = Vec::new();
    let (was, is) = (killed.held, opened.held);
    if was != is {
        failed.push(format!("1 killed with {was:?}, opened with {is:?}"));
    }
    if earlier >= is.0 {
        failed.push(format!("1 without its log at revision {earlier} too"));
    }
    if killed.log != opened.log || checkpoints > 0 {
        let (was, is) = (killed.log, opened.log);
        failed.push(format!(
            "2 a log of {was} bytes, then of {is}; {checkpoints} checkpoints written"
        ));
    }
    if !current {
        failed.push("3 the inferences were rebuilt".to_owned());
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
    let earlier = copy.current_revision();
    let failed = failed(killed, opened, checkpoints, earlier, settled.current);
    let proof = match failed.is_empty() {
        true => "held".to_owned(),
        false => format!("failed: {}", failed.join("; ")),
    };
    let (revision, log) = (opened.held.0, opened.log);
    let replayed = revision.saturating_sub(earlier);
    let settle = settled.took.as_secs_f64() * 1e3;
    eprintln!("reopened: {proof}; {replayed} commits from a log of {log} bytes");
    Ok(format!(
        "{{\"revision\": {revision}, \"replayed\": {replayed}, \"log_bytes\": {log}, \"settle_ms\": {settle:.4}, \
         \"without_log_ms\": {alone:.4}, \"proof\": {proof:?}}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::{State, failed};

    const KILLED: State = State {
        held: (30, 100, 7),
        log: 500,
    };

    /// Spec: the store opens with what it held when it was killed, not with less or more.
    #[test]
    fn a_store_that_lost_a_commit_is_not_the_one_that_was_killed() {
        assert!(failed(KILLED, KILLED, 0, 10, true).is_empty());
        for held in [(29, 100, 7), (30, 99, 7), (30, 100, 6), (31, 100, 7)] {
            let opened = State { held, ..KILLED };
            assert_eq!(failed(KILLED, opened, 0, 10, true).len(), 1, "{held:?}");
        }
    }

    /// Spec: only commits that the checkpoint lacks are replayed: a store that opens at its revision
    /// without the log too has replayed nothing.
    #[test]
    fn a_checkpoint_that_holds_the_commits_is_no_replay() {
        assert!(failed(KILLED, KILLED, 0, 29, true).is_empty());
        let all = failed(KILLED, KILLED, 0, 30, true);
        assert_eq!(all, ["1 without its log at revision 30 too"]);
    }

    /// Spec: an open that shortens the log or writes a checkpoint leaves the next process another
    /// store, and rebuilt inferences are no replayed ones.
    #[test]
    fn an_open_that_writes_or_rebuilds_is_not_a_replay_alone() {
        let shorter = State { log: 0, ..KILLED };
        for (opened, checkpoints) in [(shorter, 0), (KILLED, 1)] {
            let points = failed(KILLED, opened, checkpoints, 10, true);
            assert!(
                points.len() == 1 && points[0].starts_with("2 "),
                "{points:?}"
            );
        }
        let rebuilt = failed(KILLED, KILLED, 0, 10, false);
        assert_eq!(rebuilt, ["3 the inferences were rebuilt"]);
    }
}
