//! What the disk takes of a commit, and the proof that its log got there (`--disk-proof`, with
//! `--commits`), on a store on disk and, for the same commits, on one in memory.
//!
//! `proof` is `held`, or says which of three points failed:
//! 1. the syncs: on disk every single commit made an `fdatasync` before it returned, each of a file longer
//!    than the one before it, and the last of one as long as the log then was; in memory none made any;
//! 2. the file system under the store is one that keeps its files on a disk;
//! 3. the store's files, copied as the last commit left them and opened: the same revision and as many
//!    statements.
//!
//! The commits are expected to stay within one file of the log: a new one, shorter, fails point 1.
//!
//! Not proven: that the data outlives a power cut. That is the disk's word, and a virtual one's host's.
//!
//! Beside it, medians, all outside the commits' times:
//! - `probe_p50_ms`, taken after every [`EVERY`]th commit: as many bytes as that commit logged, appended to
//!   a file beside the store and synced. The disk's own share at the time of the commits.
//! - `marker_write_ms`, [`TIMES`] times after the commits: a small file beside the store replaced durably by
//!   the product's own steps (`nrese_engine::place`): the directories above synced, the file written aside,
//!   synced and renamed, its directory synced. `marker_write_many_ms` is the same in a directory of
//!   [`MANY`] files. What the product's own write of such a file, as it stands, costs the disk.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nrese_engine::place;
use nrese_store::{StoreConfig, StoreMode, StoreService};
use tempfile::TempDir;

const EVERY: usize = 20;
const TIMES: usize = 200;
const MANY: usize = 10_000;
/// The file systems taken for a disk's. Any other fails the proof: one in memory, a container's
/// overlay, a share.
const ON_A_DISK: [&str; 8] = [
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "zfs", "bcachefs",
];

static SYNCS: AtomicU64 = AtomicU64::new(0);
static SYNCED_LENGTH: AtomicU64 = AtomicU64::new(0);

/// How often this process has synced a file's data (`fdatasync`, as the log does after a record).
pub fn syncs() -> u64 {
    SYNCS.load(Ordering::SeqCst)
}

/// The C library's `fdatasync`, defined here: the linker takes this one, for the standard library's
/// calls too, so every product is counted as it is. Elsewhere nothing is counted, and the proof fails.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod counted {
    use std::ffi::{c_int, c_long};
    use std::mem::ManuallyDrop;
    use std::os::fd::FromRawFd;

    use super::{File, Ordering, SYNCED_LENGTH, SYNCS};

    #[cfg(target_arch = "x86_64")]
    const FDATASYNC: c_long = 75;
    #[cfg(target_arch = "aarch64")]
    const FDATASYNC: c_long = 83;

    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    #[unsafe(no_mangle)]
    extern "C" fn fdatasync(file: c_int) -> c_int {
        if file >= 0 {
            // SAFETY: the caller's descriptor, open for the call; never closed here.
            let file = ManuallyDrop::new(unsafe { File::from_raw_fd(file) });
            let length = file.metadata().map_or(0, |file| file.len());
            SYNCED_LENGTH.store(length, Ordering::SeqCst);
        }
        SYNCS.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the kernel's call of that number with its one argument, a file descriptor of any
        // value; `syscall` returns and sets `errno` as the C library's own `fdatasync` does.
        unsafe { syscall(FDATASYNC, file) as c_int }
    }
}

/// A commit's syncs of a file's data, and how long the file of its last one was.
#[derive(Clone, Copy)]
struct Synced {
    times: u64,
    length: u64,
}

/// What each commit synced, and between them the disk's own time for the same.
pub struct Watch {
    commits: Vec<Synced>,
    beside: Option<Beside>,
}

/// A directory beside a store on disk, so on its file system, with the probe's file.
struct Beside {
    dir: TempDir,
    store: PathBuf,
    probe: File,
    times: Vec<Duration>,
}

fn temporary_beside(store: &Path) -> io::Result<TempDir> {
    let parent = store.parent().ok_or(io::ErrorKind::InvalidInput)?;
    tempfile::tempdir_in(parent)
}

impl Watch {
    /// For commits to the open store of `config`.
    pub fn new(config: &StoreConfig) -> io::Result<Self> {
        let beside = || {
            let store = config.data_dir.canonicalize()?;
            let dir = temporary_beside(&store)?;
            let probe = File::create_new(dir.path().join("probe"))?;
            let times = Vec::new();
            io::Result::Ok(Beside {
                dir,
                store,
                probe,
                times,
            })
        };
        let on_disk = config.mode == StoreMode::OnDisk;
        Ok(Self {
            commits: Vec::new(),
            beside: on_disk.then(beside).transpose()?,
        })
    }

    /// After a commit, its time taken: `before` is [`syncs`] from before it.
    pub fn commit(&mut self, before: u64) -> io::Result<()> {
        let length = SYNCED_LENGTH.load(Ordering::SeqCst);
        let earlier = self.commits.last().map_or(length, |last| last.length);
        self.commits.push(Synced {
            times: syncs() - before,
            length,
        });
        let Some(beside) = &mut self.beside else {
            return Ok(());
        };
        if self.commits.len().is_multiple_of(EVERY) {
            let record = vec![b'r'; length.saturating_sub(earlier) as usize];
            let at = Instant::now();
            beside.probe.write_all(&record)?;
            beside.probe.sync_data()?;
            beside.times.push(at.elapsed());
        }
        Ok(())
    }
}

/// The type of the file system that holds `path` (absolute, no links), by the kernel's list of mounts.
/// None for a path with a blank or a backslash, which that list writes in another way.
fn mounted(mounts: &str, path: &str) -> Option<String> {
    if path.contains(|c: char| c.is_whitespace() || c == '\\') {
        return None;
    }
    let mut found: Option<(usize, String)> = None;
    for line in mounts.lines() {
        let Some((mount, kind)) = line.split_once(" - ") else {
            continue;
        };
        let (Some(point), Some(kind)) = (mount.split(' ').nth(4), kind.split(' ').next()) else {
            continue;
        };
        let below = path.strip_prefix(point.trim_end_matches('/'));
        let holds = below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        // Of two on one point the later one is on top.
        if holds
            && found
                .as_ref()
                .is_none_or(|(length, _)| point.len() >= *length)
        {
            found = Some((point.len(), kind.to_owned()));
        }
    }
    found.map(|(_, kind)| kind)
}

/// What a store holds: its revision, its statements and the inferred ones.
pub type Held = (u64, u64, u64);

pub fn held(store: &StoreService) -> Held {
    let stats = store.engine_stats();
    (store.current_revision(), stats.quads, stats.inferred)
}

/// What is under a store on disk: its file system, how long its log is, what its copied files hold.
struct Files {
    system: String,
    log: u64,
    copy: Held,
}

/// The points that failed for `commits` to a store that now holds `store`, on disk with `files`.
fn failed(commits: &[Synced], store: Held, files: Option<&Files>) -> Vec<String> {
    let (all, mut failed) = (commits.len(), Vec::new());
    let mut wrong = |wrong: usize, what: &str| {
        if wrong > 0 || all == 0 {
            failed.push(format!("1 {wrong} of {all} commits {what}"));
        }
    };
    let Some(files) = files else {
        let synced = commits.iter().filter(|commit| commit.times > 0);
        wrong(synced.count(), "with a sync");
        return failed;
    };
    let without = commits.iter().filter(|commit| commit.times == 0);
    wrong(without.count(), "without a sync");
    let pairs = commits.windows(2);
    let no_longer = pairs.filter(|pair| pair[1].length <= pair[0].length);
    wrong(no_longer.count(), "synced a file no longer than before");
    if let Some(last) = commits.last().filter(|last| last.length != files.log) {
        let (synced, log) = (last.length, files.log);
        failed.push(format!("1 {synced} bytes synced last, the log has {log}"));
    }
    if !ON_A_DISK.contains(&files.system.as_str()) {
        failed.push(format!("2 the file system: {}", files.system));
    }
    if files.copy != store {
        let copy = files.copy;
        failed.push(format!("3 the store holds {store:?}, its files {copy:?}"));
    }
    failed
}

/// The length of the newest file of the log of the store in `dir`.
pub fn log_length(dir: &Path) -> io::Result<u64> {
    let mut newest = None;
    for entry in fs::read_dir(dir.join("wal"))? {
        // Named by their first revision, in as many digits each.
        newest = newest.max(Some(entry?.path()));
    }
    newest.map_or(Ok(0), |file| Ok(fs::metadata(file)?.len()))
}

pub fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        match entry.file_type()?.is_dir() {
            true => copy(&entry.path(), &target)?,
            false => fs::copy(entry.path(), target).map(drop)?,
        }
    }
    Ok(())
}

fn marker_write(dir: &Path) -> io::Result<f64> {
    let (staged, named) = (dir.join("marker.tmp"), dir.join("marker"));
    let mut times = Vec::with_capacity(TIMES);
    for _ in 0..TIMES {
        let at = Instant::now();
        place::name_existing(dir)?;
        let mut file = File::create_new(&staged)?;
        file.write_all(&[b'm'; 200])?;
        file.sync_all()?;
        drop(file);
        place::rename(&staged, &named)?;
        place::sync_dir(dir)?;
        times.push(at.elapsed());
    }
    Ok(crate::modes::percentiles(&mut times).0)
}

/// The `disk` section, after the commits `watch` saw on `store`, which `config` opened.
pub fn proof(
    store: &StoreService,
    config: &StoreConfig,
    watch: Watch,
) -> Result<String, Box<dyn std::error::Error>> {
    let Watch { commits, beside } = watch;
    let times = || commits.iter().map(|commit| commit.times);
    let counts = format!(
        "\"commits\": {}, \"synced_min\": {}, \"synced_max\": {}",
        commits.len(),
        times().min().unwrap_or(0),
        times().max().unwrap_or(0)
    );
    let verdict = |failed: Vec<String>| match failed.is_empty() {
        true => "held".to_owned(),
        false => format!("failed: {}", failed.join("; ")),
    };
    let Some(mut beside) = beside else {
        let proof = verdict(failed(&commits, held(store), None));
        eprintln!("in memory: {proof}");
        return Ok(format!(
            "{{\"store\": \"in memory\", {counts}, \"proof\": {proof:?}}}"
        ));
    };
    let probes = beside.times.len();
    let probe = crate::modes::percentiles(&mut beside.times).0;
    // The marker's steps before the copy, which leaves the disk much to write.
    let marker = marker_write(beside.dir.path())?;
    let full = temporary_beside(&beside.store)?;
    for i in 0..MANY {
        File::create_new(full.path().join(i.to_string()))?;
    }
    place::sync_dir(full.path())?;
    let marker_many = marker_write(full.path())?;

    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let system = mounted(&mounts, &beside.store.to_string_lossy());
    let data_dir = beside.dir.path().join("store");
    copy(&beside.store, &data_dir)?;
    let copied = StoreService::new(StoreConfig {
        data_dir,
        ..config.clone()
    })?;
    let files = Files {
        system: system.unwrap_or("unknown".to_owned()),
        log: log_length(&beside.store)?,
        copy: held(&copied),
    };
    let proof = verdict(failed(&commits, held(store), Some(&files)));
    let system = files.system;
    eprintln!(
        "on disk ({system}): {proof}; a commit's bytes appended and synced {probe:.3} ms ({probes} times between \
         the commits); a marker written {marker:.3} ms, among {MANY} files {marker_many:.3} ms"
    );
    Ok(format!(
        "{{\"store\": \"on disk\", \"file_system\": {system:?}, {counts}, \"log_bytes\": {}, \"probes\": {probes}, \
         \"probe_p50_ms\": {probe:.4}, \"marker_write_ms\": {marker:.4}, \
         \"marker_write_many_ms\": {marker_many:.4}, \"proof\": {proof:?}}}",
        files.log
    ))
}

#[cfg(test)]
mod tests {
    use super::{Files, Held, Synced, failed, mounted};

    const STORE: Held = (9, 100, 7);

    fn commits(synced: &[(u64, u64)]) -> Vec<Synced> {
        let one = |&(times, length): &(u64, u64)| Synced { times, length };
        synced.iter().map(one).collect()
    }

    fn files(system: &str, log: u64, copy: Held) -> Files {
        let system = system.to_owned();
        Files { system, log, copy }
    }

    /// Spec: one commit without its sync fails a store on disk, one with a sync a store in memory; no
    /// commit at all proves nothing.
    #[test]
    fn every_single_commit_counts() {
        let disk = files("ext4", 30, STORE);
        let on_disk = |synced: &[(u64, u64)]| failed(&commits(synced), STORE, Some(&disk));
        assert!(on_disk(&[(1, 10), (2, 20), (1, 30)]).is_empty());
        let one = on_disk(&[(1, 10), (0, 20), (1, 30)]);
        assert_eq!(one, ["1 1 of 3 commits without a sync"]);
        assert!(!on_disk(&[]).is_empty());
        let in_memory = |synced: &[(u64, u64)]| failed(&commits(synced), STORE, None);
        assert!(in_memory(&[(0, 0), (0, 0)]).is_empty());
        let one = in_memory(&[(0, 0), (1, 5), (0, 5)]);
        assert_eq!(one, ["1 1 of 3 commits with a sync"]);
        assert!(!in_memory(&[]).is_empty());
    }

    /// Spec: a commit's sync is its log's: of a file that has grown since the last commit's, and that
    /// is no longer when all is done. So neither another file's sync counts, nor one before the write.
    #[test]
    fn a_sync_of_something_else_is_none() {
        let disk = files("ext4", 30, STORE);
        let on_disk = |synced: &[(u64, u64)]| failed(&commits(synced), STORE, Some(&disk));
        let another = on_disk(&[(1, 10), (1, 10), (1, 30)]);
        assert_eq!(
            another,
            ["1 1 of 3 commits synced a file no longer than before"]
        );
        let too_early = on_disk(&[(1, 0), (1, 10), (1, 20)]);
        assert_eq!(too_early, ["1 20 bytes synced last, the log has 30"]);
    }

    /// Spec: files in memory, on a container's overlay or on a share are no disk's, and files that hold
    /// another revision, or more or fewer statements, are not the store's.
    #[test]
    fn the_files_must_be_on_a_disk_and_hold_the_store() {
        let one = commits(&[(1, 30)]);
        for system in ["tmpfs", "overlay", "9p", "unknown"] {
            let points = failed(&one, STORE, Some(&files(system, 30, STORE)));
            assert_eq!(points, [format!("2 the file system: {system}")]);
        }
        for copy in [(8, 100, 7), (9, 99, 7), (9, 100, 0)] {
            assert_eq!(failed(&one, STORE, Some(&files("ext4", 30, copy))).len(), 1);
        }
    }

    /// Spec: the innermost mount holds a path, the later one of two on one point; a name that only
    /// begins like a mount's isn't below it. A path the list writes in another way isn't guessed at.
    #[test]
    fn a_path_is_on_its_innermost_mount() {
        let mounts = "22 1 8:32 / / rw,relatime - ext4 /dev/sdc rw\n\
                      30 22 0:25 / /tmp rw - ext4 /dev/sdd rw\n\
                      31 22 0:26 / /tmp rw,nosuid shared:5 - tmpfs tmpfs rw\n\
                      40 31 8:48 / /tmp/disk rw - xfs /dev/sde rw\n\
                      41 22 0:27 / /mnt/a\\040b rw - tmpfs tmpfs rw\n";
        for (path, system) in [
            ("/", "ext4"),
            ("/home/store", "ext4"),
            ("/tmp", "tmpfs"),
            ("/tmp/store", "tmpfs"),
            ("/tmpfiles/store", "ext4"),
            ("/tmp/disk/store", "xfs"),
        ] {
            assert_eq!(mounted(mounts, path).as_deref(), Some(system), "{path}");
        }
        assert_eq!(mounted(mounts, "/mnt/a b/store"), None);
        assert_eq!(mounted("", "/home"), None);
    }

    /// Spec: a file's data synced by the standard library is counted, as the log's is.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_sync_of_the_standard_library_is_counted() {
        let before = super::syncs();
        let file = tempfile::tempfile().expect("a file");
        file.sync_data().expect("synced");
        assert!(super::syncs() > before);
    }
}
