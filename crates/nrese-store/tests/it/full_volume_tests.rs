//! A DELETE where no byte more can be written, as on a full volume: an empty file can still be
//! made there, a byte can't. A file-size limit of 0 in a child process stands in for the volume
//! (Linux): no mount, no rights. The child ignores `SIGXFSZ` (set by `sh` before it runs this
//! binary again, kept across `exec`) and sets the limit itself once the catalogue is open.

use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::catalog::{Catalog, RepositorySettings};
use nrese_store::{StoreConfig, StoreService};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

/// The child's store, and a folder for its proof of the condition.
const ROOT: &str = "NRESE_NO_MORE_BYTES_ROOT";
const PROBES: &str = "NRESE_NO_MORE_BYTES_PROBES";
/// The child's exit where the condition couldn't be made.
const NOT_RUN: i32 = 3;

fn open(dir: &Path) -> Catalog {
    let store = StoreService::new(StoreConfig::on_disk(dir)).expect("store");
    Catalog::open(store, ReasonerService::new(ReasonerConfig::default())).expect("catalogue")
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("repositories"))
        .expect("the repositories' folder")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Spec: where no byte more can be written but an empty file can be made (a full volume),
/// a DELETE removes the repository as v1.5.0's does, a second one in a row too, and both
/// stay gone after a restart. Where that condition can't be made, the test doesn't pass.
#[test]
fn a_delete_where_no_byte_more_fits_removes_and_stays_gone() {
    if let (Some(root), Some(probes)) = (std::env::var_os(ROOT), std::env::var_os(PROBES)) {
        child(Path::new(&root), Path::new(&probes));
    }
    let dir = tempfile::tempdir().expect("temp dir");
    let probes = tempfile::tempdir().expect("temp dir");
    let before = {
        let catalog = open(dir.path());
        for id in ["a", "b"] {
            catalog
                .create(id, RepositorySettings::default())
                .expect("created");
            catalog
                .get(id)
                .expect(id)
                .pipeline
                .read()
                .execute_update_str("INSERT DATA { <urn:a> <urn:p> <urn:b> }")
                .expect("written");
        }
        // What is there besides the two, the folder read now that it is surely there.
        let mut before = entries(dir.path());
        before.retain(|name| name != "a" && name != "b");
        before
    };
    let name = module_path!().split_once("::").map_or("", |(_, m)| m);
    let output = Command::new("sh")
        .args(["-c", "trap '' XFSZ; exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().expect("this test"))
        .args([
            "--exact",
            &format!("{name}::a_delete_where_no_byte_more_fits_removes_and_stays_gone"),
        ])
        .args(["--nocapture", "--test-threads=1"])
        .env(ROOT, dir.path())
        .env(PROBES, probes.path())
        .output()
        .expect("the child");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.code() == Some(NOT_RUN) {
        panic!("not run: {text}");
    }
    assert!(
        output.status.success(),
        "the DELETEs where no byte fits: {text}"
    );
    // A restart, without the limit: neither is served or listed, and nothing of theirs is left.
    let catalog = open(dir.path());
    assert!(catalog.get("a").is_none() && catalog.get("b").is_none());
    assert!(catalog.list().is_empty(), "{:?}", catalog.list());
    let listed = catalog.unavailable_list();
    assert!(listed.is_empty(), "listed: {listed:?}");
    drop(catalog);
    assert_eq!(entries(dir.path()), before, "left in the folder");
}

/// Opens the catalogue, takes away every byte, proves that, then DELETEs `a` and `b`.
fn child(root: &Path, probes: &Path) -> ! {
    let catalog = open(root);
    let hard = getrlimit(Resource::Fsize).maximum;
    let limited = setrlimit(
        Resource::Fsize,
        Rlimit {
            current: Some(0),
            maximum: hard,
        },
    );
    let probe = |name: &str| -> PathBuf { probes.join(name) };
    let empty = std::fs::File::create_new(probe("empty")).map(drop);
    let bytes =
        std::fs::File::create_new(probe("eight")).and_then(|mut f| f.write_all(b"8 bytes."));
    let refused = matches!(&bytes, Err(e) if e.raw_os_error() == Some(rustix::io::Errno::FBIG.raw_os_error()));
    if limited.is_err() || empty.is_err() || !refused {
        println!(
            "the condition wasn't made: the limit {limited:?}, an empty file {empty:?}, 8 bytes {bytes:?}"
        );
        exit(NOT_RUN);
    }
    for id in ["a", "b"] {
        let answer = catalog.delete(id);
        let left = root.join("repositories").join(id).exists();
        println!("delete {id}: {answer:?}, its directory left: {left}");
        if answer.is_err() || left {
            exit(1);
        }
    }
    exit(0);
}
