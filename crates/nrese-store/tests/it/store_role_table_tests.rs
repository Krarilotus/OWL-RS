//! A data directory opens only as what it is: a repository, or the server's own store. Its file
//! `store.role` says so (`role repository` or `role system`); one from before that file is judged by
//! what it holds, and gets the file when it is opened. A refusal changes nothing but the lock file.
//!
//! Each kind of directory is opened in every way there is, as each of the two, and in each
//! state a crash or a setting can leave it in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::access::{HISTORY_GRAPH, QUERIES_GRAPH, STATE_GRAPH};
use nrese_store::catalog::Catalog;
use nrese_store::{Runtime, StoreConfig, StoreFormat, StoreRole, StoreService, SystemStore};

use crate::store_role_tests::{earlier, entries};
use crate::support::copy_dir;

const FILE: &str = "store.role";
const REPOSITORY: &str = "role repository\n";
const SYSTEM: &str = "role system\n";

/// What an open of a directory comes to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Opens {
    Yes,
    /// It is known to be the other one.
    Other,
    /// It isn't known what it is, or its file can't be read.
    Unknown,
}
use Opens::{Other, Unknown, Yes};

/// What a directory holds.
struct Row {
    name: &'static str,
    /// The graphs of its statements, `""` the default one, each with whether the statement stays;
    /// `None` for a directory that isn't there.
    graphs: Option<&'static [(&'static str, bool)]>,
    file: Option<&'static str>,
    settings: bool,
    as_repository: Opens,
    as_system: Opens,
}

const ROWS: [Row; 17] = [
    Row {
        name: "no directory",
        graphs: None,
        file: None,
        settings: false,
        as_repository: Yes,
        as_system: Yes,
    },
    Row {
        name: "never a commit",
        graphs: Some(&[]),
        file: None,
        settings: false,
        as_repository: Yes,
        as_system: Yes,
    },
    Row {
        name: "a statement in the default graph",
        graphs: Some(&[("", true)]),
        file: None,
        settings: false,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "a statement in a graph of its own beside the server's",
        graphs: Some(&[(STATE_GRAPH, true), (HISTORY_GRAPH, true), ("urn:g", true)]),
        file: None,
        settings: false,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "the server's graphs alone",
        graphs: Some(&[
            (STATE_GRAPH, true),
            (HISTORY_GRAPH, true),
            (QUERIES_GRAPH, true),
        ]),
        file: None,
        settings: false,
        as_repository: Unknown,
        as_system: Yes,
    },
    Row {
        name: "one of the server's graphs, another graph emptied",
        graphs: Some(&[("urn:g", false), (QUERIES_GRAPH, true)]),
        file: None,
        settings: false,
        as_repository: Unknown,
        as_system: Yes,
    },
    Row {
        name: "emptied, never one of the server's graphs",
        graphs: Some(&[("", false), ("urn:g", false)]),
        file: None,
        settings: false,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "emptied, once one of the server's graphs",
        graphs: Some(&[("", false), (HISTORY_GRAPH, false)]),
        file: None,
        settings: false,
        as_repository: Unknown,
        as_system: Yes,
    },
    Row {
        name: "a repository's settings over the server's graphs",
        graphs: Some(&[(STATE_GRAPH, true)]),
        file: None,
        settings: true,
        as_repository: Unknown,
        as_system: Other,
    },
    Row {
        name: "a repository's settings, once one of the server's graphs",
        graphs: Some(&[(STATE_GRAPH, false)]),
        file: None,
        settings: true,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "a repository's settings, never a commit",
        graphs: Some(&[]),
        file: None,
        settings: true,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "said to be a repository, over the server's graphs",
        graphs: Some(&[(STATE_GRAPH, true)]),
        file: Some(REPOSITORY),
        settings: false,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "said to be the system store, over other data",
        graphs: Some(&[("", true)]),
        file: Some(SYSTEM),
        settings: false,
        as_repository: Other,
        as_system: Yes,
    },
    Row {
        name: "said to be the system store, with a repository's settings",
        graphs: Some(&[("", true)]),
        file: Some(SYSTEM),
        settings: true,
        as_repository: Other,
        as_system: Yes,
    },
    Row {
        name: "said to be a repository, never a commit",
        graphs: Some(&[]),
        file: Some(REPOSITORY),
        settings: false,
        as_repository: Yes,
        as_system: Other,
    },
    Row {
        name: "said to be the system store, never a commit",
        graphs: Some(&[]),
        file: Some(SYSTEM),
        settings: false,
        as_repository: Other,
        as_system: Yes,
    },
    Row {
        name: "a file that says something else",
        graphs: Some(&[("", true)]),
        file: Some("role other\n"),
        settings: false,
        as_repository: Unknown,
        as_system: Unknown,
    },
];

/// What a crash, or an operator, leaves of a store.
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Closed,
    /// The newest log file ends in a part of a record.
    TornTail,
    /// Files of a checkpoint, a load and a role that were being written.
    Leftovers,
    /// Everything is in its checkpoint, and there is no log.
    NoLog,
}

/// A way to open the directory `dir` of the server whose data directory is `data`: an error has
/// the refusal's text.
type Way = (&'static str, fn(&Path, &Path) -> Result<(), String>);

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn as_repository(dir: &Path, change: impl FnOnce(&mut StoreConfig)) -> Result<(), String> {
    let mut config = StoreConfig::on_disk(dir);
    change(&mut config);
    StoreService::new(config).map(drop).map_err(text)
}

/// Every way to open a directory as a repository.
const AS_REPOSITORY: [Way; 5] = [
    ("the server's or a command's open", |_, dir| {
        as_repository(dir, |_| {})
    }),
    ("the open of a command that only reads", |_, dir| {
        as_repository(dir, |config| config.format = StoreFormat::AsFound)
    }),
    ("a replica's open", |_, dir| {
        as_repository(dir, |config| config.replica = true)
    }),
    ("an open that archives the log", |_, dir| {
        as_repository(dir, |config| config.wal_archive = true)
    }),
    ("the catalogue", |data, dir| {
        let store = StoreService::new(StoreConfig::on_disk(data)).map_err(text)?;
        let reasoner = ReasonerService::new(ReasonerConfig::default());
        let catalog = Catalog::open(store, reasoner).map_err(text)?;
        let id = dir.file_name().expect("a name").to_str().expect("UTF-8");
        if catalog.get(id).is_some() {
            return Ok(());
        }
        if !dir.exists() {
            return as_repository(dir, |_| {}); // as every new repository is made
        }
        Err(catalog
            .unavailable(id)
            .unwrap_or_else(|| "holds another store and is left out".to_owned()))
    }),
];

fn beside(data: &Path) -> Result<SystemStore, String> {
    let runtime = Arc::new(Runtime::new(0, 0));
    SystemStore::beside(&StoreConfig::on_disk(data), runtime).map_err(text)
}

/// Every way to open a directory as the server's own store, and the server's question before it
/// opens any.
const AS_SYSTEM: [Way; 2] = [
    ("the server's open of its own store", |data, _| {
        beside(data).map(drop)
    }),
    ("the server's question", |data, _| {
        SystemStore::check_beside(&StoreConfig::on_disk(data)).map_err(text)
    }),
];

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(name)
}

/// The directory of `row` in `state`, as the engine alone leaves it, which knows no role.
fn made(row: &Row, state: State, dir: &Path) {
    let Some(graphs) = row.graphs else { return };
    std::fs::create_dir_all(dir).expect("a directory");
    let engine = Engine::open(dir, EngineConfig::default()).expect("a new store");
    let quad = |(at, (graph, _)): (usize, &(&str, bool))| {
        let graph = match *graph {
            "" => GraphName::DefaultGraph,
            graph => GraphName::NamedNode(iri(graph)),
        };
        Quad::new(
            iri(&format!("urn:s{at}")),
            iri("urn:p"),
            iri("urn:o"),
            graph,
        )
    };
    if !graphs.is_empty() {
        let mut tx = engine.transaction();
        for quad in graphs.iter().enumerate().map(quad) {
            assert!(tx.insert(quad.as_ref()));
        }
        tx.commit().expect("committed");
        let mut tx = engine.transaction();
        for quad in graphs
            .iter()
            .enumerate()
            .filter(|(_, (_, stays))| !stays)
            .map(quad)
        {
            assert!(tx.remove(quad.as_ref()));
        }
        tx.commit().expect("committed");
    }
    if state == State::NoLog {
        engine.checkpoint().expect("a checkpoint");
    }
    drop(engine);
    // What an open removes before it cuts the log, and no refusal does.
    std::fs::write(dir.join("reasoning.state"), "x\n").expect("a marker");
    match state {
        State::Closed => {}
        State::TornTail => {
            let log = std::fs::read_dir(dir.join("wal")).expect("a log");
            let newest = log
                .map(|file| file.expect("an entry").path())
                .max()
                .expect("a file");
            let mut bytes = std::fs::read(&newest).expect("a file");
            bytes.extend_from_slice(&[200, 0, 0, 0, 1]);
            std::fs::write(newest, bytes).expect("written");
        }
        State::Leftovers => {
            std::fs::write(dir.join("checkpoint-00000000000000000009-0.tmp"), "x")
                .expect("written");
            std::fs::write(dir.join("store.role.tmp"), "role").expect("written");
            std::fs::create_dir(dir.join("bulk-spill")).expect("a directory");
            std::fs::write(dir.join("bulk-spill/0"), "x").expect("written");
        }
        State::NoLog => std::fs::remove_dir_all(dir.join("wal")).expect("removed"),
    }
    if let Some(file) = row.file {
        std::fs::write(dir.join(FILE), file).expect("a role");
    }
    if row.settings {
        std::fs::write(dir.join("repository.json"), "{}").expect("settings");
    }
}

/// Everything in `dir` but its lock file.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = match dir.is_dir() {
        true => entries(dir),
        false => BTreeMap::new(),
    };
    found.remove(Path::new("LOCK"));
    found
}

/// Whether `opened` is what `expected` says, its text telling an operator what to do.
fn as_expected(opened: &Result<(), String>, expected: Opens, asked: StoreRole) -> bool {
    match (opened, expected) {
        (Ok(()), Yes) => true,
        (Err(error), Other) => {
            let held = match asked {
                StoreRole::Repository => "holds the system store and",
                StoreRole::System => "holds a repository and",
            };
            error.contains(held) || error.contains("is left out")
        }
        (Err(error), Unknown) => error.contains(FILE),
        _ => false,
    }
}

/// Spec: the module's: which directory opens as what, whatever state it is in and whichever
/// way it is opened. A refusal changes no byte but the lock file's. An open writes the role it opened
/// the directory in, after which only that one opens it. So does the server's question before it
/// opens any, which makes no directory that isn't there.
#[test]
fn a_directory_opens_only_as_what_it_is() {
    let mut wrong = Vec::new();
    for row in &ROWS {
        for state in [
            State::Closed,
            State::TornTail,
            State::Leftovers,
            State::NoLog,
        ] {
            if row.graphs.is_none() && state != State::Closed {
                continue;
            }
            let ways = AS_REPOSITORY
                .iter()
                .map(|way| (way, StoreRole::Repository, row.as_repository))
                .chain(
                    AS_SYSTEM
                        .iter()
                        .map(|way| (way, StoreRole::System, row.as_system)),
                );
            for ((way, open), asked, expected) in ways {
                let case = format!("{}, {state:?}, {way}", row.name);
                let data = tempfile::tempdir().expect("dir");
                let dir = match asked {
                    StoreRole::Repository => data.path().join("repositories").join("r"),
                    StoreRole::System => data.path().join("system"),
                };
                made(row, state, &dir);
                let before = contents(&dir);
                let opened = open(data.path(), &dir);
                if !as_expected(&opened, expected, asked) {
                    wrong.push(format!("{case}: {opened:?}, not {expected:?}"));
                    continue;
                }
                if expected != Yes || !dir.exists() {
                    let after = contents(&dir);
                    if after != before {
                        let names =
                            |of: &BTreeMap<PathBuf, _>| of.keys().cloned().collect::<Vec<_>>();
                        let (before, after) = (names(&before), names(&after));
                        wrong.push(format!("{case}: changed: {before:?}, then {after:?}"));
                    }
                    continue;
                }
                let said = match asked {
                    StoreRole::Repository => REPOSITORY,
                    StoreRole::System => SYSTEM,
                };
                let kept = std::fs::read_to_string(dir.join(FILE)).unwrap_or_default();
                if kept != said {
                    wrong.push(format!("{case}: its file says {kept:?}"));
                }
                if let Err(error) = open(data.path(), &dir) {
                    wrong.push(format!("{case}: again: {error}"));
                }
                if asked == StoreRole::System && as_repository(&dir, |_| {}).is_ok() {
                    wrong.push(format!("{case}: then a repository too"));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cases:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Spec: a checkpoint of a format this version doesn't know is refused before the directory is
/// given a role, whichever it is opened as, and so is a log of one.
#[test]
fn an_unknown_format_is_refused_before_a_role_is_written() {
    for (name, magic) in [
        (format!("checkpoint-{:020}.nck", 9), b"NRESECKZ"),
        (format!("wal/{:020}.wal", 9), b"NRESEWLZ"),
    ] {
        for ways in [&AS_REPOSITORY[..], &AS_SYSTEM[..]] {
            for (way, open) in ways {
                let data = tempfile::tempdir().expect("dir");
                let dir = match ways.len() == AS_SYSTEM.len() {
                    true => data.path().join("system"),
                    false => data.path().join("repositories").join("r"),
                };
                std::fs::create_dir_all(&dir).expect("a directory");
                drop(Engine::open(&dir, EngineConfig::default()).expect("a new store"));
                std::fs::write(dir.join(&name), [&magic[..], &[0; 24]].concat()).expect("written");
                let before = contents(&dir);
                let Err(error) = open(data.path(), &dir) else {
                    panic!("{name}, {way}: opened");
                };
                assert!(contents(&dir) == before, "{name}, {way}: changed");
                assert!(
                    error.contains("unsupported storage format"),
                    "{name}, {way}: {error}"
                );
            }
        }
    }
}

/// Spec (`docs/ops/server-setup.md`, upgrading): every directory the servers of earlier versions
/// left opens, in each way it did, with the statements it holds.
#[test]
fn the_stores_of_earlier_versions_open_in_every_way() {
    let mut opened = 0;
    for fixture in [
        "main-store",
        "hidden-union-v1.5.0",
        "hidden-union-line-58e547384",
    ] {
        let data = tempfile::tempdir().expect("dir");
        earlier(fixture, data.path());
        let mut stores = vec![(PathBuf::new(), &AS_REPOSITORY[..4])];
        let repositories = data.path().join("repositories");
        for entry in std::fs::read_dir(&repositories).into_iter().flatten() {
            let name = entry.expect("an entry").file_name();
            stores.push((Path::new("repositories").join(name), &AS_REPOSITORY[..]));
        }
        stores.push((PathBuf::from("system"), &AS_SYSTEM[..]));
        for (store, ways) in stores {
            for (way, open) in ways {
                let copy = tempfile::tempdir().expect("dir");
                copy_dir(data.path(), copy.path());
                let dir = copy.path().join(&store);
                let count = |dir: &Path| {
                    let engine = Engine::open(dir, EngineConfig::default()).expect("the engine");
                    engine.stats().quads
                };
                // Counted in a copy of its own: the engine writes there.
                let counted = tempfile::tempdir().expect("dir");
                copy_dir(&dir, counted.path());
                let before = count(counted.path());
                let case = format!("{fixture}/{}, {way}", store.display());
                open(copy.path(), &dir).unwrap_or_else(|error| panic!("{case}: {error}"));
                let said = match store == Path::new("system") {
                    true => SYSTEM,
                    false => REPOSITORY,
                };
                let file = std::fs::read_to_string(dir.join(FILE)).expect("a role");
                assert_eq!(file, said, "{case}");
                assert_eq!(count(&dir), before, "{case}");
                opened += 1;
            }
        }
    }
    assert!(opened > 40, "{opened} opens");
}

/// Spec: `store.role` is one line, `role repository` or `role system`, with a final newline, with
/// none or with Windows' own. Anything else says nothing this version knows: the directory opens
/// as neither, and stays as it is.
#[test]
fn the_role_file_is_one_line_and_nothing_else() {
    let utf16: Vec<u8> = "\u{feff}role system\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let files: [(&[u8], bool); 12] = [
        (b"role system\n", true),
        (b"role system", true),
        (b"role system\r\n", true),
        (b"", false),
        (b"system\n", false),
        (b"role  system\n", false),
        (b"role system \n", false),
        (b"role system\n\n", false),
        (b"role system\r", false),
        (b"Role system\n", false),
        (b"\xef\xbb\xbfrole system\n", false),
        (&utf16, false),
    ];
    for (file, known) in files {
        let case = String::from_utf8_lossy(file).into_owned();
        let data = tempfile::tempdir().expect("dir");
        let dir = data.path().join("system");
        std::fs::create_dir(&dir).expect("a directory");
        std::fs::write(dir.join(FILE), file).expect("a role");
        let before = contents(&dir);
        let repository = as_repository(&dir, |_| {}).expect_err("no repository");
        assert_eq!(
            repository.contains("holds the system store and"),
            known,
            "{case:?}: {repository}"
        );
        let system = beside(data.path()).map(drop);
        assert_eq!(system.is_ok(), known, "{case:?}: {system:?}");
        if !known {
            assert!(contents(&dir) == before, "{case:?}: changed");
        }
    }
}

/// Spec (`docs/ops/server-setup.md`): `role.provisional` in a directory says nothing.
#[test]
fn a_file_of_another_name_says_nothing() {
    let data = tempfile::tempdir().expect("dir");
    let dir = data.path().join("r");
    made(&ROWS[2], State::Closed, &dir);
    std::fs::write(dir.join("role.provisional"), "provisional system\n").expect("written");
    as_repository(&dir, |_| {}).expect("a repository");
}

/// The image of a store with one statement, in the graph `graph`.
fn image(graph: &'static str) -> tempfile::TempDir {
    let [source, backup] = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let graph = match graph {
        "" => GraphName::DefaultGraph,
        graph => GraphName::NamedNode(iri(graph)),
    };
    let engine = Engine::open(source.path(), EngineConfig::default()).expect("a new store");
    let mut tx = engine.transaction();
    assert!(tx.insert(Quad::new(iri("urn:s"), iri("urn:p"), iri("urn:o"), graph).as_ref()));
    tx.commit().expect("committed");
    drop(engine);
    std::fs::write(source.path().join(FILE), REPOSITORY).expect("a role");
    let store = StoreService::new(StoreConfig::on_disk(source.path())).expect("the store opens");
    store.backup_image(backup.path()).expect("an image");
    backup
}

/// Every restore: of an image, by itself or as the command does it, and up to a point.
const RESTORES: [Way; 3] = [
    // The first two take a directory with a repository's settings, the last none.
    ("of an image", |backup, dir| {
        nrese_store::image_backup::restore_image(backup, dir)
            .map(drop)
            .map_err(text)
    }),
    ("of an image, by the command", |backup, dir| {
        nrese_store::restore_until(backup, dir, &[], None, None)
            .map(drop)
            .map_err(text)
    }),
    ("up to a point", |backup, dir| {
        nrese_store::restore_until(backup, dir, &[], Some(1), None)
            .map(drop)
            .map_err(text)
    }),
];

/// Spec (`docs/ops/backups.md`): a restore takes a directory that never held anything, one an
/// interrupted first open made included, and the next open judges what it holds. It refuses the
/// directory of the server's own store, one whose role it can't read, and one that keeps
/// something of a store that was removed, which it names; it changes none of them.
#[test]
fn a_restore_takes_only_a_directory_that_holds_nothing() {
    let backup = image("");
    for (way, restore) in RESTORES {
        let refused: [(&str, &str, &str); 6] = [
            (FILE, SYSTEM, "holds the system store and"),
            (FILE, "role other\n", FILE),
            ("reasoning.state", "x", "reasoning.state"),
            ("store.hold", "x", "store.hold"),
            // No directory: a log can't be ruled out, nor be made there.
            ("wal", "x", "holds a store"),
            (
                "quarantine/converted-00000000000000000002-1.jsonl",
                "{}\n",
                "quarantine",
            ),
        ];
        for (name, held, said) in refused {
            let dir = tempfile::tempdir().expect("dir");
            let file = dir.path().join(name);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
            std::fs::write(&file, held).expect("written");
            let before = contents(dir.path());
            let Err(error) = restore(backup.path(), dir.path()) else {
                panic!("{way}, beside {name}: restored");
            };
            assert!(error.contains(said), "{way}, beside {name}: {error}");
            assert!(
                contents(dir.path()) == before,
                "{way}, beside {name}: changed"
            );
        }
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("LOCK"), "").expect("written");
        std::fs::write(dir.path().join(FILE), REPOSITORY).expect("written");
        std::fs::create_dir(dir.path().join("wal")).expect("a directory");
        restore(backup.path(), dir.path()).unwrap_or_else(|error| panic!("{way}: {error}"));
        assert!(
            !dir.path().join(FILE).exists(),
            "{way}: judged by the next open"
        );
        as_repository(dir.path(), |_| {}).expect("a repository");
    }
}

/// Spec (`docs/ops/backups.md`): a restore refuses a directory that holds a store and says so. It
/// never takes that store's reasoning certificate for a removed store's, which is to be removed.
#[test]
fn a_restore_over_a_store_with_reasoning_names_the_store() {
    let backup = image("");
    for (way, restore) in RESTORES {
        let dir = tempfile::tempdir().expect("dir");
        restore(backup.path(), dir.path()).unwrap_or_else(|error| panic!("{way}: {error}"));
        std::fs::write(dir.path().join("reasoning.state"), "x").expect("written");
        let before = contents(dir.path());
        let Err(error) = restore(backup.path(), dir.path()) else {
            panic!("{way}: restored over a store");
        };
        assert!(error.contains("holds a store"), "{way}: {error}");
        assert!(!error.contains("reasoning certificate"), "{way}: {error}");
        assert!(contents(dir.path()) == before, "{way}: changed");
    }
}

/// Spec (`docs/ops/backups.md`): a restore goes into a directory that holds no store. One that
/// can't be listed may hold one: it is refused by its own name, and a checkpoint in it stays.
/// Unix only; as root, where the mode doesn't keep the directory closed, nothing is checked.
#[cfg(unix)]
#[test]
fn a_restore_refuses_a_directory_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt as _;
    let backup = image("");
    let mode = |dir: &Path, bits| {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(bits)).expect("a mode")
    };
    for (way, restore) in RESTORES {
        let dir = tempfile::tempdir().expect("dir");
        restore(backup.path(), dir.path()).unwrap_or_else(|error| panic!("{way}: {error}"));
        let mut held = contents(dir.path()).into_keys();
        let checkpoint = held.find(|name| name.extension().is_some_and(|end| end == "nck"));
        let checkpoint = dir.path().join(checkpoint.expect("a checkpoint"));
        std::fs::remove_file(&checkpoint).expect("removed");
        std::fs::write(&checkpoint, "another store's").expect("written");
        let before = contents(dir.path());
        mode(dir.path(), 0o300);
        let listed = std::fs::read_dir(dir.path()).is_ok();
        let restored = restore(backup.path(), dir.path());
        mode(dir.path(), 0o700);
        if listed {
            eprintln!("not checked (the directory opens: root?)");
            return;
        }
        assert!(
            contents(dir.path()) == before,
            "{way}: changed: {restored:?}"
        );
        let error = restored.expect_err(way);
        let path = format!("{}: ", dir.path().display());
        assert!(
            error.contains(&path) && error.contains("denied"),
            "{way}: {error}"
        );
    }
}

/// Spec (`docs/ops/backups.md`): an image that holds only the server's own graphs is restored,
/// since the restore can't know what the directory will be opened as. It opens as the server's own
/// store; as a repository, once its file says that it is one.
#[test]
fn an_image_of_the_servers_own_graphs_is_restored() {
    let backup = image(STATE_GRAPH);
    for (way, restore) in RESTORES {
        let data = tempfile::tempdir().expect("dir");
        let dir = data.path().join("system");
        restore(backup.path(), &dir).unwrap_or_else(|error| panic!("{way}: {error}"));
        let error = as_repository(&dir, |_| {}).expect_err("not known");
        assert!(
            error.contains("`role repository`") && error.contains(FILE),
            "{way}: {error}"
        );
        beside(data.path()).map(drop).expect("the server's own");
        std::fs::write(dir.join(FILE), REPOSITORY).expect("a role");
        as_repository(&dir, |_| {}).expect("a repository");
    }
}

/// Spec (`docs/ops/server-setup.md`, data directories): a repository's settings that stay in a
/// directory don't make a repository of the server's own graphs restored beside them.
#[test]
fn settings_do_not_speak_for_an_image_of_the_servers_own_graphs() {
    let backup = image(STATE_GRAPH);
    let dir = tempfile::tempdir().expect("dir");
    std::fs::write(dir.path().join("repository.json"), "{}").expect("settings");
    let [(way, restore), ..] = RESTORES;
    restore(backup.path(), dir.path()).unwrap_or_else(|error| panic!("{way}: {error}"));
    let error = as_repository(dir.path(), |_| {}).expect_err("not known");
    assert!(error.contains("`role repository`"), "{error}");
}

/// Spec (`docs/ops/server-setup.md`, data directories): once a store is emptied, any use of one of the
/// three names counts, also one as a term in another graph.
#[test]
fn a_name_once_used_as_a_term_counts_too() {
    let dir = tempfile::tempdir().expect("dir");
    let engine = Engine::open(dir.path(), EngineConfig::default()).expect("a new store");
    let graph = GraphName::DefaultGraph;
    let quad = Quad::new(iri("urn:s"), iri("urn:p"), iri(HISTORY_GRAPH), graph);
    let mut tx = engine.transaction();
    assert!(tx.insert(quad.as_ref()));
    tx.commit().expect("committed");
    let mut tx = engine.transaction();
    assert!(tx.remove(quad.as_ref()));
    tx.commit().expect("committed");
    drop(engine);
    let error = as_repository(dir.path(), |_| {}).expect_err("not known");
    assert!(error.contains("`role repository`"), "{error}");
}

/// Spec: a restore works in a directory nobody else has open, so that no store can begin there
/// meanwhile.
#[test]
fn a_restore_takes_no_directory_that_is_open() {
    let backup = image("");
    for (way, restore) in RESTORES {
        let dir = tempfile::tempdir().expect("dir");
        let lock = nrese_engine::StoreLock::acquire(dir.path()).expect("the lock");
        let Err(error) = restore(backup.path(), dir.path()) else {
            panic!("{way}: restored");
        };
        assert!(error.contains("is locked"), "{way}: {error}");
        assert!(contents(dir.path()).is_empty(), "{way}: changed");
        drop(lock);
        restore(backup.path(), dir.path()).unwrap_or_else(|error| panic!("{way}: {error}"));
    }
}
