//! Point-in-time restore through the command an operator runs (`nrese-server restore --wal`),
//! over logs of more than one history of a store.

use std::error::Error;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::{StoreConfig, StoreService};

use super::upgrade_tests::{Process, configure};

const EX: &str = "http://example.org/";
/// The longest `nrese-server restore` may take.
const RESTORE: Duration = Duration::from_secs(300);

/// Inserts `<s> <p> <object>` as one commit, through the mutation pipeline as a store without a
/// reasoner is written: the store's revision after it.
fn insert(store: &StoreService, object: &str) -> u64 {
    nrese_store::MutationPipeline::new(
        std::sync::Arc::new(store.clone()),
        std::sync::Arc::new(ReasonerService::new(ReasonerConfig::default())),
    )
    .execute_update_str(&format!("INSERT DATA {{ <{EX}s> <{EX}p> <{EX}{object}> }}"))
    .expect("insert");
    store.current_revision()
}

/// Which of `objects` the store in `data` holds as `<s> <p> <object>`.
fn holds(data: &Path, objects: &[&str]) -> Vec<bool> {
    let store = StoreService::new(StoreConfig::on_disk(data)).expect("open");
    objects
        .iter()
        .map(|object| {
            let answer = store
                .execute_query_str(&format!("ASK {{ <{EX}s> <{EX}p> <{EX}{object}> }}"))
                .expect("ask");
            String::from_utf8_lossy(&answer.payload).contains("true")
        })
        .collect()
}

/// The segment file names in a log directory, sorted.
fn segments(log: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(log)
        .expect("log directory")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".wal"))
        .collect();
    names.sort_unstable();
    names
}

/// `nrese-server restore backup --wal log... --until-revision until` into the data directory
/// `config` names, ended within `limit`: its exit and output.
fn restore(
    config: &Path,
    backup: &Path,
    logs: &[&Path],
    until: u64,
    limit: Duration,
) -> Result<(ExitStatus, String), Box<dyn Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nrese-server"));
    command.arg("restore").arg(backup);
    for log in logs {
        command.arg("--wal").arg(log);
    }
    command
        .arg("--until-revision")
        .arg(until.to_string())
        .arg("--config")
        .arg(config)
        .env("RUST_LOG", "warn");
    Process::spawn(&mut command)?.finish(limit)
}

/// Spec (ops/backups.md, point-in-time restore): one segment name, one history. Of two copies of
/// a segment in the supplied log directories, a copy that is the other's beginning gives the
/// longer; copies that differ are refused, and the refusal leaves the target directory as it
/// was (here: absent).
#[test]
fn a_restore_refuses_two_histories_under_one_segment_name() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let path = |name: &str| root.path().join(name);
    for dir in ["rewound-config", "target-config"] {
        std::fs::create_dir_all(path(dir))?;
    }
    let (first, backup, rewound) = (path("first"), path("backup"), path("rewound"));
    {
        let store = StoreService::new(StoreConfig::on_disk(&first))?;
        for n in 1..=10 {
            assert_eq!(
                insert(&store, &format!("o{n}")),
                n,
                "setup: one revision per commit"
            );
        }
        assert_eq!(store.backup_image(&backup)?.revision, 10);
        assert_eq!(insert(&store, "first-11"), 11);
        assert_eq!(insert(&store, "first-12"), 12);
    }
    let first_log = first.join("wal");
    let (status, output) = restore(
        &configure(&path("rewound-config"), &rewound)?,
        &backup,
        &[first_log.as_path()],
        10,
        RESTORE,
    )?;
    assert!(status.success(), "setup: the rewind to 10: {output}");
    {
        let store = StoreService::new(StoreConfig::on_disk(&rewound))?;
        assert_eq!(insert(&store, "rewound-11"), 11);
    }
    let rewound_log = rewound.join("wal");
    assert_eq!(
        segments(&first_log),
        segments(&rewound_log),
        "setup: both logs hold their history under the same segment names"
    );

    let target = path("target");
    let config = configure(&path("target-config"), &target)?;
    let logs = [first_log.as_path(), rewound_log.as_path()];
    let (status, output) = restore(&config, &backup, &logs, 11, RESTORE)?;
    if status.success() {
        let held = holds(&target, &["first-11", "rewound-11"]);
        panic!(
            "the restore was not refused: it restored revision 11 holding the first history's \
             commit: {}, the rewound history's: {}\n{output}",
            held[0], held[1]
        );
    }
    assert!(output.contains("two histories"), "{output}");
    assert!(
        !target.exists(),
        "the refusal left {} behind",
        target.display()
    );
    // The rewound store's log alone restores into the same directory.
    let rewound_only = [rewound_log.as_path()];
    let (status, output) = restore(&config, &backup, &rewound_only, 11, RESTORE)?;
    assert!(status.success(), "{output}");
    assert_eq!(holds(&target, &["first-11", "rewound-11"]), [false, true]);
    Ok(())
}

/// The longest a restore given a named pipe may take: it never waits on one.
#[cfg(unix)]
const PIPE: Duration = Duration::from_secs(60);

/// Spec (ops/backups.md, point-in-time restore): a log segment is a regular file. A named pipe
/// under a segment's name beside a regular segment is refused, naming it, without waiting on
/// it, and the refusal leaves the target directory as it was (here: absent).
#[cfg(unix)]
#[test]
fn a_restore_refuses_a_segment_that_is_not_a_regular_file() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let path = |name: &str| root.path().join(name);
    let (store_dir, backup, pipes) = (path("store"), path("backup"), path("pipes"));
    std::fs::create_dir_all(&pipes)?;
    std::fs::create_dir_all(path("target-config"))?;
    {
        let store = StoreService::new(StoreConfig::on_disk(&store_dir))?;
        assert_eq!(insert(&store, "o1"), 1, "setup: one revision per commit");
        assert_eq!(store.backup_image(&backup)?.revision, 1);
        assert_eq!(insert(&store, "o2"), 2);
    }
    let log = store_dir.join("wal");
    let names = segments(&log);
    assert_eq!(names.len(), 1, "setup: one segment");
    let pipe = pipes.join(&names[0]);
    let made = Command::new("mkfifo").arg(&pipe).status()?;
    assert!(made.success(), "setup: mkfifo {}", pipe.display());

    let target = path("target");
    let config = configure(&path("target-config"), &target)?;
    let logs = [log.as_path(), pipes.as_path()];
    let (status, output) = restore(&config, &backup, &logs, 2, PIPE)?;
    assert!(!status.success(), "the restore was not refused:\n{output}");
    assert!(
        output.contains(&pipe.display().to_string()) && output.contains("regular file"),
        "{output}"
    );
    assert!(
        !target.exists(),
        "the refusal left {} behind",
        target.display()
    );
    Ok(())
}
