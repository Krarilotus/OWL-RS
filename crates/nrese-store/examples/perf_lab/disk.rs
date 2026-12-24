//! What the disk takes of a commit, and the proof that its log got there (`--disk-proof`, after
//! `--commits`), on a store on disk and, for the same commits, on one in memory.
//!
//! `proof` is `held`, or says which of three points failed:
//! 1. the syncs: on disk every single commit synced a file's data before it returned, in memory none did;
//! 2. the file system under the store is one that keeps its files on a disk;
//! 3. the store's files, copied as the last commit left them and opened: the same revision and as many
//!    statements.
//!
//! Not proven: that the data outlives a power cut. That is the disk's word, and a virtual one's host's.
//!
//! Beside it, each a median over [`TIMES`], after the commits: `probe_p50_ms`, as many bytes as a commit
//! logged, appended to a file and synced, which no commit that syncs can be faster than; and
//! `marker_write_ms`, a small file replaced durably (written aside, synced, renamed, its directory
//! synced), in an empty directory and, `marker_write_many_ms`, in one of [`MANY`] files: the disk's part
//! of what such a write would add to a commit, so the lower bound of its price.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use nrese_store::{StoreConfig, StoreMode, StoreService};

const TIMES: usize = 200;
const MANY: usize = 10_000;
/// The file systems taken for a disk's. Any other fails the proof: one in memory, a container's
/// overlay, a share.
const ON_A_DISK: [&str; 8] = [
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "zfs", "bcachefs",
];

static SYNCED: AtomicU64 = AtomicU64::new(0);

/// How often this process has synced a file's data (`fdatasync`, as the log does after a record).
pub fn synced() -> u64 {
    SYNCED.load(Ordering::SeqCst)
}

/// The C library's `fdatasync`, defined here: the linker takes this one, for the standard library's
/// calls too, so every product is counted as it is. Elsewhere nothing is counted, and the proof fails.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod counted {
    use std::ffi::{c_int, c_long};

    #[cfg(target_arch = "x86_64")]
    const FDATASYNC: c_long = 75;
    #[cfg(target_arch = "aarch64")]
    const FDATASYNC: c_long = 83;

    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    #[unsafe(no_mangle)]
    extern "C" fn fdatasync(file: c_int) -> c_int {
        super::SYNCED.fetch_add(1, super::Ordering::SeqCst);
        // SAFETY: the kernel's call of that number with its one argument, a file descriptor of any
        // value; `syscall` returns and sets `errno` as the C library's own `fdatasync` does.
        unsafe { syscall(FDATASYNC, file) as c_int }
    }
}

/// The type of the file system that holds `path` (absolute, no links), by the kernel's list of mounts.
fn mounted(mounts: &str, path: &str) -> Option<String> {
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
type Held = (u64, u64, u64);

fn held(store: &StoreService) -> Held {
    let stats = store.engine_stats();
    (store.current_revision(), stats.quads, stats.inferred)
}

/// The points that failed: `synced` counts each commit's syncs, `disk` is, on disk, the store's file
/// system and what its copied files hold.
fn failed(synced: &[u64], store: Held, disk: Option<(&str, Held)>) -> Vec<String> {
    let mut failed = Vec::new();
    let wrong = synced.iter().filter(|&&n| (n > 0) != disk.is_some());
    let wrong = wrong.count();
    if wrong > 0 || synced.is_empty() {
        let kind = if disk.is_some() {
            "without a"
        } else {
            "with a"
        };
        failed.push(format!("1 {wrong} of {} commits {kind} sync", synced.len()));
    }
    if let Some((system, copy)) = disk {
        if !ON_A_DISK.contains(&system) {
            failed.push(format!("2 the file system: {system}"));
        }
        if copy != store {
            failed.push(format!("3 the store holds {store:?}, its files {copy:?}"));
        }
    }
    failed
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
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

/// The median time of `step`, in ms.
fn median(mut step: impl FnMut() -> io::Result<()>) -> io::Result<f64> {
    let mut times = Vec::with_capacity(TIMES);
    for _ in 0..TIMES {
        let at = Instant::now();
        step()?;
        times.push(at.elapsed());
    }
    Ok(crate::modes::percentiles(&mut times).0)
}

fn marker_write(dir: &Path) -> io::Result<f64> {
    let (staged, named) = (dir.join("marker.tmp"), dir.join("marker"));
    median(|| {
        let mut file = File::create_new(&staged)?;
        file.write_all(&[b'm'; 200])?;
        file.sync_all()?;
        drop(file);
        fs::rename(&staged, &named)?;
        File::open(dir)?.sync_all()
    })
}

/// The `disk` section, after commits that synced as often as `synced` says, one by one, and logged
/// `logged` bytes together, on the store that `config` opened.
pub fn proof(
    store: &StoreService,
    config: &StoreConfig,
    synced: &[u64],
    logged: u64,
) -> Result<String, Box<dyn std::error::Error>> {
    let least = synced.iter().min().copied().unwrap_or(0);
    let most = synced.iter().max().copied().unwrap_or(0);
    let counts = format!(
        "\"commits\": {}, \"synced_min\": {least}, \"synced_max\": {most}",
        synced.len()
    );
    let verdict = |failed: Vec<String>| match failed.is_empty() {
        true => "held".to_owned(),
        false => format!("failed: {}", failed.join("; ")),
    };
    if config.mode != StoreMode::OnDisk {
        let proof = verdict(failed(synced, held(store), None));
        eprintln!("in memory: {proof}");
        return Ok(format!(
            "{{\"store\": \"in memory\", {counts}, \"proof\": {proof:?}}}"
        ));
    }
    let at = config.data_dir.canonicalize()?;
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let system = mounted(&mounts, &at.to_string_lossy()).unwrap_or("unknown".to_owned());
    // Beside the store, so on its file system.
    let beside = tempfile::tempdir_in(at.parent().ok_or("a store at the root")?)?;
    let files = beside.path().join("store");
    copy(&at, &files)?;
    let copied = held(&StoreService::new(StoreConfig {
        data_dir: files,
        ..config.clone()
    })?);
    let proof = verdict(failed(synced, held(store), Some((&system, copied))));

    let bytes = usize::try_from(logged)? / synced.len().max(1);
    let mut log = File::create_new(beside.path().join("log"))?;
    let record = vec![b'r'; bytes];
    let probe = median(|| log.write_all(&record).and_then(|()| log.sync_data()))?;
    let (few, many) = (beside.path().join("few"), beside.path().join("many"));
    fs::create_dir(&few)?;
    fs::create_dir(&many)?;
    for i in 0..MANY {
        File::create_new(many.join(i.to_string()))?;
    }
    File::open(&many)?.sync_all()?;
    let (few, many) = (marker_write(&few)?, marker_write(&many)?);
    eprintln!(
        "on disk ({system}): {proof}; {bytes} bytes appended and synced {probe:.3} ms; \
         a marker written {few:.3} ms, among {MANY} files {many:.3} ms"
    );
    Ok(format!(
        "{{\"store\": \"on disk\", \"file_system\": {system:?}, {counts}, \"bytes_a_commit\": {bytes}, \
         \"probe_p50_ms\": {probe:.4}, \"marker_write_ms\": {few:.4}, \"marker_write_many_ms\": {many:.4}, \
         \"proof\": {proof:?}}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::{failed, mounted};

    const STORE: super::Held = (9, 100, 7);

    /// Spec: one commit without its sync fails a store on disk, one with a sync a store in memory; no
    /// commit at all proves nothing.
    #[test]
    fn every_single_commit_counts() {
        let disk = Some(("ext4", STORE));
        assert!(failed(&[1, 2, 1], STORE, disk).is_empty());
        assert!(failed(&[0, 0, 0], STORE, None).is_empty());
        let one = failed(&[1, 0, 1], STORE, disk);
        assert_eq!(one, ["1 1 of 3 commits without a sync"]);
        let one = failed(&[0, 1, 0], STORE, None);
        assert_eq!(one, ["1 1 of 3 commits with a sync"]);
        assert_eq!(failed(&[], STORE, disk).len(), 1);
        assert_eq!(failed(&[], STORE, None).len(), 1);
    }

    /// Spec: files in memory, on a container's overlay or on a share are no disk's, and files that hold
    /// another revision, or more or fewer statements, are not the store's.
    #[test]
    fn the_files_must_be_on_a_disk_and_hold_the_store() {
        for system in ["tmpfs", "overlay", "9p", "unknown"] {
            let points = failed(&[1], STORE, Some((system, STORE)));
            assert_eq!(points, [format!("2 the file system: {system}")]);
        }
        for copy in [(8, 100, 7), (9, 99, 7), (9, 100, 0)] {
            assert_eq!(failed(&[1], STORE, Some(("ext4", copy))).len(), 1);
        }
    }

    /// Spec: the innermost mount holds a path, the later one of two on one point; a name that only
    /// begins like a mount's isn't below it.
    #[test]
    fn a_path_is_on_its_innermost_mount() {
        let mounts = "22 1 8:32 / / rw,relatime - ext4 /dev/sdc rw\n\
                      30 22 0:25 / /tmp rw - ext4 /dev/sdd rw\n\
                      31 22 0:26 / /tmp rw,nosuid shared:5 - tmpfs tmpfs rw\n\
                      40 31 8:48 / /tmp/disk rw - xfs /dev/sde rw\n";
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
        assert_eq!(mounted("", "/home"), None);
    }

    /// Spec: a file's data synced by the standard library is counted, as the log's is.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn a_sync_of_the_standard_library_is_counted() {
        let before = super::synced();
        let file = tempfile::tempfile().expect("a file");
        file.sync_data().expect("synced");
        assert!(super::synced() > before);
    }
}
