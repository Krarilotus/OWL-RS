//! The names of the log's segments. A segment is named after its first revision or a later one:
//! its records all come before the next segment's name, and a new segment is named after every
//! segment there, so that none that holds a record is replaced. The stores here are made of
//! files: an image and segments, `12[10,11] 13[12]` being segments named 12 and 13 with the
//! records of revisions 10 and 11, and 12.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use nrese_engine::{
    BulkMode, DurabilityConfig, Engine, EngineConfig, EngineResult, RestoreReport, RestoreStop,
    StoreLock,
};
use nrese_rdf::Quad;

use crate::durability_tests::{config, contents, frame_starts, label, segments};

/// The log format written now, and the one before it.
const NOW: &[u8; 8] = b"NRESEWL6";
const BEFORE: &[u8; 8] = b"NRESEWL5";

/// A way to open the store of a directory.
type Open = fn(&Path, EngineConfig) -> EngineResult<Engine>;

/// Each of them: the open locks the directory, or its caller did.
const OPENS: [(&str, Open); 2] = [
    ("open", |dir, config| Engine::open(dir, config)),
    ("open_locked", |dir, config| {
        Engine::open_locked(dir, StoreLock::acquire(dir)?, config, None)
    }),
];

fn small_segments() -> EngineConfig {
    EngineConfig {
        durability: DurabilityConfig {
            wal_segment_bytes: 1,
            ..config().durability
        },
        ..config()
    }
}

/// Commits `quad` and returns the revision it made.
fn commit(engine: &Engine, quad: &Quad) -> Result<u64, String> {
    let mut tx = engine.transaction();
    tx.insert(quad.as_ref());
    let summary = tx.commit().map_err(|error| format!("a commit: {error}"))?;
    Ok(summary.revision)
}

/// Twelve commits, one quad each: the log's record of each, and images of revisions 10 and 11.
struct History {
    records: Vec<Vec<u8>>,
    images: [PathBuf; 2],
    _dir: tempfile::TempDir,
}

fn history() -> History {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let engine = Engine::open(&store, config()).unwrap();
    let mut images = Vec::new();
    for n in 1..=12 {
        assert_eq!(commit(&engine, &label(n)), Ok(n));
        if n == 10 || n == 11 {
            let at = dir.path().join(format!("image-{n}"));
            fs::create_dir(&at).unwrap();
            images.push(engine.write_image(&at).unwrap().path);
        }
    }
    let log = fs::read(&segments(&store)[0]).unwrap();
    let mut starts = frame_starts(&log);
    assert_eq!(starts.len(), 12, "one segment, a record per commit");
    starts.push(log.len());
    let records = starts.windows(2).map(|at| log[at[0]..at[1]].to_vec());
    History {
        records: records.collect(),
        images: images.try_into().unwrap(),
        _dir: dir,
    }
}

type Files<'a> = &'a [(u64, &'a [u8; 8], &'a [usize])];

/// A store of the image of revision `image` and of `files`: each a segment's name, its format
/// and the revisions whose records it holds.
fn store_of(history: &History, image: u64, files: Files<'_>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let image = &history.images[usize::from(image == 11)];
    fs::copy(image, dir.path().join(image.file_name().unwrap())).unwrap();
    fs::create_dir(dir.path().join("wal")).unwrap();
    for (name, format, revisions) in files {
        let mut bytes = format.to_vec();
        for revision in *revisions {
            bytes.extend_from_slice(&history.records[revision - 1]);
        }
        fs::write(
            dir.path().join("wal").join(format!("{name:020}.wal")),
            bytes,
        )
        .unwrap();
    }
    dir
}

/// Opens the store, which must be at `revision` with `model`.
fn opened(
    open: Open,
    dir: &Path,
    config: &EngineConfig,
    (revision, model): (u64, &HashSet<Quad>),
    when: &str,
) -> Result<Engine, String> {
    let engine = open(dir, config.clone()).map_err(|error| format!("{when}: {error}"))?;
    let found = engine.stats().revision;
    if found != revision {
        return Err(format!("{when}: at revision {found}, not {revision}"));
    }
    match &contents(&engine) == model {
        true => Ok(engine),
        false => Err(format!("{when}: other statements at revision {found}")),
    }
}

/// The store of `files` through `commits` commits, a checkpoint stopped after its new segment,
/// one more commit, a checkpoint that completes and one more commit, reopened after each: what
/// went missing, if anything did.
fn lived_through(
    open: Open,
    config: &EngineConfig,
    dir: &Path,
    reached: u64,
    commits: u64,
) -> Result<(), String> {
    let mut model: HashSet<Quad> = (1..=reached).map(label).collect();
    let mut at = reached;
    let mut add = |engine: &Engine, model: &mut HashSet<Quad>| {
        at += 1;
        model.insert(label(at));
        match commit(engine, &label(at))? {
            made if made == at => Ok(at),
            made => Err(format!("the commit of revision {at} made {made}")),
        }
    };
    let engine = opened(open, dir, config, (reached, &model), "the first open")?;
    let mut now = reached;
    for _ in 0..commits {
        now = add(&engine, &mut model)?;
    }
    // A directory holds the name the image is written under.
    let held = dir.join(format!("checkpoint-{now:020}.tmp"));
    fs::create_dir(&held).unwrap();
    let stopped = engine.checkpoint();
    fs::remove_dir(&held).unwrap();
    if stopped.is_ok() {
        return Err("the checkpoint wasn't stopped".to_owned());
    }
    drop(engine);
    let engine = opened(
        open,
        dir,
        config,
        (now, &model),
        "after the stopped checkpoint",
    )?;
    now = add(&engine, &mut model)?;
    drop(engine);
    let engine = opened(open, dir, config, (now, &model), "after a commit")?;
    engine
        .checkpoint()
        .map_err(|error| format!("a checkpoint: {error}"))?;
    now = add(&engine, &mut model)?;
    drop(engine);
    opened(open, dir, config, (now, &model), "after the checkpoint").map(drop)
}

/// Every commit of the store of `files`, which reaches revision `reached`, stays: with one to
/// four commits made before the first checkpoint, in segments of the usual size and in ones
/// that end after each record.
fn keeps_every_commit(image: u64, files: Files<'_>, reached: u64) {
    let history = history();
    let mut lost = Vec::new();
    for (way, open) in OPENS {
        for (segments, config) in [("usual", config()), ("small", small_segments())] {
            for commits in 1..=4 {
                let dir = store_of(&history, image, files);
                if let Err(why) = lived_through(open, &config, dir.path(), reached, commits) {
                    lost.push(format!(
                        "{way}, {segments} segments, {commits} commits: {why}"
                    ));
                }
            }
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

/// Spec (docs/spec/02-storage-and-transactions.md, recovery): a new segment replaces none that
/// holds a record. Here revision 11 is missing: the log starts at 12, with no record yet, and
/// the next commit is written into that segment.
#[test]
fn commits_into_an_empty_segment_that_starts_one_late_stay() {
    keeps_every_commit(10, &[(12, NOW, &[])], 10);
}

/// The same with three revisions missing.
#[test]
fn commits_into_an_empty_segment_that_starts_three_late_stay() {
    keeps_every_commit(10, &[(14, NOW, &[])], 10);
}

/// Spec: the segments are read in their order whatever the first one is named, `12[11]`.
#[test]
fn a_store_whose_log_is_named_after_its_first_record_keeps_its_commits() {
    keeps_every_commit(10, &[(12, NOW, &[11])], 11);
}

/// `12[10,11] 13[12]` beside an image of 10: the first segment starts with a covered record.
#[test]
fn a_store_whose_late_named_segment_starts_covered_keeps_its_commits() {
    keeps_every_commit(10, &[(12, NOW, &[10, 11]), (13, NOW, &[12])], 12);
}

/// `12[] 15[11,12]` beside an image of 10: an empty segment before the one that holds the log.
#[test]
fn a_store_with_an_empty_segment_before_its_log_keeps_its_commits() {
    keeps_every_commit(10, &[(12, NOW, &[]), (15, NOW, &[11, 12])], 12);
}

/// `15[11,12]` beside an image of 11.
#[test]
fn a_store_whose_log_is_named_three_late_keeps_its_commits() {
    keeps_every_commit(11, &[(15, NOW, &[11, 12])], 12);
}

/// `13[11,12]` in the format before, beside an image of 11: the open starts a segment of the
/// format written now, after that one.
#[test]
fn a_store_whose_older_segment_has_the_next_name_keeps_its_commits() {
    keeps_every_commit(11, &[(13, BEFORE, &[11, 12])], 12);
}

/// The store of `files`, beside an image of 10, restored with the commits made up to `until`
/// (`None`: all): the revision reached and the report.
fn restored(
    history: &History,
    files: Files<'_>,
    until: Option<u64>,
) -> Result<(u64, RestoreReport), String> {
    let dir = store_of(history, 10, files);
    let cut = DurabilityConfig {
        recover_until_micros: until,
        ..DurabilityConfig::default()
    };
    let lock = StoreLock::acquire(dir.path()).unwrap();
    lock.recover_restore(cut, None)
        .map(|(_, revision, report)| (revision, report))
        .map_err(|error| error.to_string())
}

/// Spec (docs/ops/backups.md, point-in-time restore): a restore by time ends at the last
/// commit made by then. Of `12[] 15[11,12]` beside an image of 10, cut at 10's time, the record
/// of 11 is the next one, made later: nothing is missing, whatever 12 starts at. Where the next
/// record is 12's, a revision is, and the restore is refused before any time is compared.
#[test]
fn a_restore_by_time_ends_before_the_next_record_whatever_an_empty_segment_starts_at() {
    let history = history();
    let (at, image) = restored(&history, &[], None).unwrap();
    assert_eq!(at, 10);
    let until = image.latest_commit_micros;
    assert!(until.is_some(), "the image's last commit has a time");
    let whole: Files<'_> = &[(12, NOW, &[]), (15, NOW, &[11, 12])];
    let (at, report) = restored(&history, whole, until).unwrap();
    assert_eq!((at, report.stop), (10, RestoreStop::PastTime));
    assert_eq!(report.latest_commit_micros, until);
    let gap: Files<'_> = &[(12, NOW, &[]), (15, NOW, &[12])];
    let refused = restored(&history, gap, until).unwrap_err();
    assert!(
        refused.contains("WAL gap: expected revision 11"),
        "{refused}"
    );
}

/// The files of a store but for its lock file, by path, with their bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.insert(path.clone(), Vec::new());
            found.extend(files(&path));
        } else if !path.ends_with("LOCK") {
            let bytes = fs::read(&path).unwrap();
            found.insert(path, bytes);
        }
    }
    found
}

/// Spec: an open that finds nothing to cut writes nothing, whatever the log's segments are
/// named: the store's files are what they were, byte for byte, but for the lock file.
#[test]
fn an_open_writes_nothing_whatever_the_segments_are_named() {
    let history = history();
    let stores: [(&str, u64, Files<'_>); 5] = [
        ("12[]", 10, &[(12, NOW, &[])]),
        ("12[11]", 10, &[(12, NOW, &[11])]),
        (
            "12[10,11] 13[12]",
            10,
            &[(12, NOW, &[10, 11]), (13, NOW, &[12])],
        ),
        (
            "12[] 15[11,12]",
            10,
            &[(12, NOW, &[]), (15, NOW, &[11, 12])],
        ),
        ("15[11,12]", 11, &[(15, NOW, &[11, 12])]),
    ];
    for (name, image, log) in stores {
        let dir = store_of(&history, image, log);
        let before = files(dir.path());
        for (way, open) in OPENS {
            drop(open(dir.path(), config()).unwrap());
            assert!(files(dir.path()) == before, "{name}: {way} wrote");
        }
    }
}

/// Spec: a store's own log is named after its records' revisions: each segment after its first
/// one, and after a bulk load, which writes none, after the load's.
#[test]
fn a_stores_own_segments_are_named_after_their_first_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let names = || -> Vec<u64> {
        let stem = |path: PathBuf| path.file_stem()?.to_str()?.parse().ok();
        segments(dir.path()).into_iter().filter_map(stem).collect()
    };
    let engine = Engine::open(dir.path(), small_segments()).unwrap();
    for n in 1..=3 {
        commit(&engine, &label(n)).unwrap();
    }
    assert_eq!(names(), [1, 2, 3]);
    engine.checkpoint().unwrap();
    assert_eq!(names(), [4]);
    commit(&engine, &label(4)).unwrap();
    let load = engine.bulk_load(BulkMode::Append);
    load.add(&[label(5)]);
    load.finish().unwrap();
    assert_eq!(names(), [5]);
    drop(engine);
    let engine = Engine::open(dir.path(), small_segments()).unwrap();
    assert_eq!((engine.stats().revision, names()), (5, vec![5]));
    commit(&engine, &label(6)).unwrap();
    commit(&engine, &label(7)).unwrap();
    assert_eq!(names(), [5, 7]);
}
