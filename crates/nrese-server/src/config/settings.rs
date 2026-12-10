//! Every setting of the server, once: its key in the configuration file, its environment
//! variable, older file keys that still work, what values it takes, its default and what it
//! does.
//!
//! The file, the environment and the command line (`--set key=value`) are read through
//! this table into one key-value source (keyed by the environment names), from which the
//! typed configuration ([`super::ServerConfig`]) is parsed; precedence: command line,
//! environment, file, defaults. The JSON Schema of the configuration file is generated
//! from it ([`schema`], `nrese-server config-schema`), and tests check that the operator
//! reference documents every setting and that the defaults here, the configuration's and
//! the reference's are the same (`super::defaults_tests`).

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

use super::env_names as names;
use super::source::KeyValueSource;

/// What values a setting takes. The typed configuration parses and checks them; these
/// say what the file may hold and what the schema describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Bool,
    /// A whole number.
    Integer,
    /// A number, or a number with a unit as text.
    Amount(Unit),
    /// A budget: a number (with a unit, if it has one), or `0` or `"unlimited"` for none.
    Limit(Option<Unit>),
    /// Text, or a list of texts (joined with `delimiter` for the environment).
    List {
        delimiter: &'static str,
    },
    /// One of these words (the parser also takes some older spellings).
    Choice(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Bytes: `"4GiB"`, `"512MiB"`, `"2GB"`.
    Bytes,
    /// Bytes or a share of the machine's memory: `"8GiB"`, `"50%"`.
    BytesOrShare,
    /// Milliseconds: `"30s"`, `"2min"`, `"500ms"`.
    Duration,
}

/// What a setting is when nothing sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unset {
    /// The default, as the file writes it: the schema's `default`.
    Text(&'static str),
    Number(u64),
    Flag(bool),
    /// No value: the setting has none until it is set. Why, in words.
    Nothing(&'static str),
    /// A default that no value states (one that depends on the host, where a value set
    /// explicitly is taken as written): the description says what it is, and the schema
    /// has no `default`. The tests list each such setting with its reason.
    Computed,
}

#[derive(Debug, Clone, Copy)]
pub struct Setting {
    /// The key in the configuration file (`store.data_dir`).
    pub key: &'static str,
    /// The environment variable.
    pub env: &'static str,
    /// Older file keys that still work; a setting under two of its keys is an error.
    pub older: &'static [&'static str],
    pub kind: Kind,
    /// Its default.
    pub unset: Unset,
    /// A credential: never printed, write-only in the schema.
    pub secret: bool,
    pub doc: &'static str,
}

const fn setting(
    key: &'static str,
    env: &'static str,
    kind: Kind,
    unset: Unset,
    doc: &'static str,
) -> Setting {
    Setting {
        key,
        env,
        older: &[],
        kind,
        unset,
        secret: false,
        doc,
    }
}

const fn older(mut setting: Setting, keys: &'static [&'static str]) -> Setting {
    setting.older = keys;
    setting
}

const fn secret(mut setting: Setting) -> Setting {
    setting.secret = true;
    setting
}

use Kind::{Amount, Bool, Choice, Integer, Limit, List, Text};
use Unit::{Bytes, BytesOrShare, Duration};

/// Why a credential has no default.
const CREDENTIAL: Unset = Unset::Nothing("a credential: only the operator has it");
/// Why the addresses of an identity provider or a primary have no default.
const ADDRESS: Unset = Unset::Nothing("an address only the operator knows");
/// Why an optional file has no default.
const OPTIONAL_FILE: Unset = Unset::Nothing("an optional file: nothing is read unless it is set");
/// Why a token's optional claim has no default.
const UNCHECKED_CLAIM: Unset = Unset::Nothing("unset, the claim isn't checked");
/// Why a list of who may read has no default.
const NO_READERS: Unset = Unset::Nothing("unset, the list is empty: no one is granted by it");
/// The loopback addresses, the proxies trusted unless others are listed.
const LOOPBACK: Unset = Unset::Text("127.0.0.0/8,::1");

/// Every setting, in the order of the operator reference.
pub const SETTINGS: &[Setting] = &[
    // [server]
    older(
        setting(
            "server.bind_address",
            names::BIND_ADDR,
            Text,
            Unset::Text("127.0.0.1:8080"),
            "The address and port the server listens on.",
        ),
        &["server.bind_addr"],
    ),
    setting(
        "server.deployment_posture",
        names::DEPLOYMENT_POSTURE,
        Choice(&[
            "open-workbench",
            "read-only-demo",
            "internal-authenticated",
            "replacement-grade",
        ]),
        Unset::Text("open-workbench"),
        "What the deployment is for; read-only-demo disables writes, internal-authenticated \
         needs authentication, replacement-grade also on-disk storage and problem+json parse \
         errors.",
    ),
    setting(
        "server.public_url",
        names::PUBLIC_URL,
        Text,
        Unset::Nothing("unset, use the request host and forwarded headers"),
        "Externally reachable server URL, including a reverse proxy path prefix.",
    ),
    // [store]
    setting(
        "store.mode",
        names::STORE_MODE,
        Choice(&["in-memory", "on-disk"]),
        Unset::Text("in-memory"),
        "Where the store keeps its data.",
    ),
    setting(
        "store.data_dir",
        names::DATA_DIR,
        Text,
        Unset::Text("./data"),
        "The data directory of an on-disk store.",
    ),
    setting(
        "store.default_graph",
        names::DEFAULT_GRAPH,
        Choice(&["default", "union"]),
        Unset::Text("default"),
        "What a query that names no dataset reads: the default graph, or the union of all \
         graphs.",
    ),
    setting(
        "store.geosparql_relations",
        names::GEOSPARQL_RELATIONS,
        Choice(&["computed", "stated"]),
        Unset::Text("computed"),
        "What GeoSPARQL relations in triple patterns match: those stated and those computed \
         from the geometries (the query-rewrite extension), or the stated ones only.",
    ),
    setting(
        "store.search_scope",
        names::SEARCH_SCOPE,
        Choice(&["global", "reader"]),
        Unset::Text("global"),
        "What full-text relevance, IRI search and vector selection are computed over: the \
         dictionary's whole indexes (global, the fastest), or what the reader's snapshot and \
         graphs show alone (reader).",
    ),
    setting(
        "store.reader_corpus_bytes",
        names::READER_CORPUS_BYTES,
        Amount(Bytes),
        Unset::Text("256MiB"),
        "What the corpora a reader search scope keeps, and their lineage, may take within the \
         queries' memory; the least recently used go first (a 1M-document corpus takes about \
         250KB). A repository may set its own.",
    ),
    setting(
        "store.reader_walk_slice",
        names::READER_WALK_SLICE,
        Integer,
        Unset::Number(1024),
        "Words of bits (64 terms each) one slice of a reader corpus walk covers at most; each \
         slice also holds 16 bytes a term.",
    ),
    setting(
        "store.reader_documents_per_probe",
        names::READER_DOCUMENTS_PER_PROBE,
        Integer,
        Unset::Number(10),
        "Documents a reader corpus walk visits for the work of one probe: after commits, a \
         kept corpus is derived while the terms touched since are at most its documents over \
         this, else walked again (measured in work; at least 1). A latency-first store with \
         one tenant may raise it.",
    ),
    setting(
        "store.import_directory",
        names::IMPORT_DIR,
        Text,
        Unset::Nothing("a directory only the operator chooses: unset, no server-side imports"),
        "The directory administrators import files from by name; without it there are no \
         server-side imports.",
    ),
    setting(
        "store.verify_on_open",
        names::VERIFY_ON_OPEN,
        Bool,
        Unset::Flag(false),
        "Check the whole newest checkpoint when opening.",
    ),
    setting(
        "store.map_checkpoints",
        names::MAP_CHECKPOINTS,
        Bool,
        Unset::Flag(true),
        "Serve checkpointed data from the mapped file and free its copies in memory.",
    ),
    setting(
        "store.checkpoint_after_wal",
        names::CHECKPOINT_AFTER_WAL_BYTES,
        Amount(Bytes),
        Unset::Text("256MiB"),
        "Write a checkpoint in the background once the write-ahead log has grown by this \
         much since the last.",
    ),
    setting(
        "store.wal_archive",
        names::WAL_ARCHIVE,
        Bool,
        Unset::Flag(false),
        "Keep the WAL segments checkpoints cover, for point-in-time restores.",
    ),
    setting(
        "store.wal_damage",
        names::WAL_DAMAGE,
        Choice(&["refuse", "keep-prefix"]),
        Unset::Text("refuse"),
        "Damage in the newest WAL segment that a crash mid-append doesn't leave: refuse to \
         open, or open with the log up to it, the rest copied to wal-cut/.",
    ),
    setting(
        "store.index_encoding",
        names::INDEX_ENCODING,
        Choice(&["fast", "compact"]),
        Unset::Text("fast"),
        "How index blocks are encoded when they are built.",
    ),
    setting(
        "store.vocabulary",
        names::VOCABULARY,
        Choice(&["plain", "fsst"]),
        Unset::Text("plain"),
        "How checkpoints store the dictionary's keys.",
    ),
    setting(
        "store.invalid_statements",
        names::INVALID_STATEMENTS,
        Choice(&["quarantine", "strict"]),
        Unset::Text("quarantine"),
        "What a bulk load does with a statement it can't read: quarantine it and load the \
         rest, or stop.",
    ),
    setting(
        "store.ontology_path",
        names::ONTOLOGY_PATH,
        Text,
        OPTIONAL_FILE,
        "A file loaded at startup; a missing file is a startup error.",
    ),
    // [gates]
    setting(
        "gates.undecided",
        names::GATES_UNDECIDED,
        Choice(&["mark", "refuse"]),
        Unset::Text("mark"),
        "What to do when the store's consistency cannot be decided.",
    ),
    // [shacl]
    setting(
        "shacl.shapes_graph",
        names::SHACL_SHAPES_GRAPH,
        Text,
        Unset::Text("http://rdf4j.org/schema/rdf4j#SHACLShapeGraph"),
        "The graph of the shapes validation uses (an IRI).",
    ),
    setting(
        "shacl.gate",
        names::SHACL_GATE,
        Choice(&["off", "report", "enforce"]),
        Unset::Text("off"),
        "SHACL as a commit gate: report what commits introduce, or reject them.",
    ),
    setting(
        "shacl.gate_severity",
        names::SHACL_GATE_SEVERITY,
        Choice(&["violation", "warning", "info"]),
        Unset::Text("violation"),
        "The least severity an enforcing gate rejects.",
    ),
    setting(
        "shacl.reject_results",
        names::SHACL_REJECT_RESULTS,
        Limit(None),
        Unset::Number(10),
        "The count limit for each list in a SHACL refusal (0 or unlimited: no count limit). The write's memory budget also applies.",
    ),
    // [reasoner]
    setting(
        "reasoner.mode",
        names::REASONING_MODE,
        Choice(&[
            "disabled",
            "rdfs",
            "rdfs-full",
            "rdfs-plus",
            "owl-horst",
            "owl2-ql",
            "owl2-rl",
            "owl2-dl",
            "custom",
        ]),
        Unset::Text("disabled"),
        "The ruleset materialised into the inferred stack; owl2-dl materialises OWL 2 RL and \
         adds the OWL 2 DL engines (the dl settings).",
    ),
    setting(
        "reasoner.rules",
        names::REASONING_RULES,
        Text,
        OPTIONAL_FILE,
        "A Notation3 (.n3) or GraphDB (.pie) file of user rules: the whole program in the \
         custom mode, added to the ruleset otherwise.",
    ),
    setting(
        "reasoner.equality",
        names::REASONING_EQUALITY,
        Choice(&["representatives", "compact", "replicate"]),
        Unset::Text("representatives"),
        "How owl:sameAs is reasoned with and stored.",
    ),
    setting(
        "reasoner.equality_answers",
        names::REASONING_EQUALITY_ANSWERS,
        Choice(&["strict", "canonical"]),
        Unset::Text("strict"),
        "With equality = compact: answer with every identity of an owl:sameAs class \
         (strict), or with its representative only (canonical, for analytics).",
    ),
    setting(
        "reasoner.equality_expansion",
        names::REASONING_EQUALITY_EXPANSION,
        Choice(&["late", "early"]),
        Unset::Text("late"),
        "With equality = compact: expand owl:sameAs classes after the joins where the \
         answer can't tell (late) or at every read (early). The same answers.",
    ),
    setting(
        "reasoner.unnamed_classes",
        names::REASONING_UNNAMED_CLASSES,
        Choice(&["derive", "skip"]),
        Unset::Text("derive"),
        "Whether memberships in unnamed union classes that nothing consumes are derived.",
    ),
    setting(
        "reasoner.ql_rewriting",
        names::REASONING_QL_REWRITING,
        Choice(&["auto", "on", "off"]),
        Unset::Text("auto"),
        "OWL 2 QL answers through existentials by tree-witness rewriting of queries: auto \
         under owl2-ql, on under owl2-ql and owl2-rl, or off.",
    ),
    setting(
        "reasoner.ql_consistency",
        names::QL_CONSISTENCY,
        Choice(&["off", "on"]),
        Unset::Text("off"),
        "Run the OWL 2 QL consistency assessment on a primary. Fixed at open.",
    ),
    setting(
        "rdf.max_triple_term_depth",
        names::MAX_TRIPLE_TERM_DEPTH,
        Integer,
        Unset::Number(nrese_rdf::MAX_TRIPLE_TERM_DEPTH as u64),
        "How deep triple terms may nest in what the store is asked to write; deeper is refused. \
         It may only lower the ceiling, 128.",
    ),
    setting(
        "reasoner.ql_hub_degree",
        names::QL_HUB_DEGREE,
        Integer,
        Unset::Number(nrese_store::config::DEFAULT_QL_HUB_DEGREE as u64),
        "Incident statements above which OWL 2 QL keeps a source record (at least 2).",
    ),
    setting(
        "reasoner.support_sets",
        names::REASONING_SUPPORT_SETS,
        Integer,
        Unset::Number(16),
        "Support graph sets kept per inferred statement for inferred = \"supported\" in the \
         access policy (at least 1): a bound on memory and work; a reader past it is decided \
         by the closure of its graphs, with the same answers.",
    ),
    // [dl]
    setting(
        "dl.answers",
        names::DL_ANSWERS,
        Choice(&["certain-where-complete", "sound", "exact"]),
        Unset::Text("certain-where-complete"),
        "Under owl2-dl, which answers a query returns: the certain ones where they can be \
         proven complete and the sound ones otherwise, the sound lower bound alone, or \
         certain answers or an error.",
    ),
    setting(
        "dl.consistency",
        names::DL_CONSISTENCY,
        Choice(&["inline", "off"]),
        Unset::Text("inline"),
        "Under owl2-dl, whether each commit is checked for consistency and rejected if it \
         makes the data inconsistent (inline) or not checked (off).",
    ),
    setting(
        "dl.outside_profile",
        names::DL_OUTSIDE_PROFILE,
        Choice(&["proven", "dl-part"]),
        Unset::Text("proven"),
        "Under owl2-dl, what a classification answers on an input outside OWL 2 DL: where a \
         procedure proven sound for the input applies, its answer, marked as outside the \
         profile (proven, the default); or the DL engines' answer on the part they read, \
         marked incomplete (dl-part). A repository's outside_profile overrides it.",
    ),
    setting(
        "dl.timeout",
        names::DL_TIMEOUT_MS,
        Limit(Some(Duration)),
        Unset::Text("30min"),
        "Under owl2-dl, the time one DL task may take: a commit's consistency check, a \
         query's exact services, a classification (0 or unlimited: none).",
    ),
    setting(
        "dl.memory",
        names::DL_MEMORY,
        Limit(Some(Bytes)),
        Unset::Text("unlimited"),
        "Under owl2-dl, what one engine run may hold of its own, checked at work \
         boundaries (0 or unlimited: none, and a request's runs draw from its memory \
         envelope, budgets.query_memory).",
    ),
    setting(
        "dl.max_candidates",
        names::DL_MAX_CANDIDATES,
        Limit(None),
        Unset::Number(1000),
        "Under owl2-dl, the candidate answers a query checks with the exact services at \
         most; the rest are reported unresolved (0 or unlimited: none).",
    ),
    setting(
        "dl.model_labels",
        names::DL_MODEL_LABELS,
        Bool,
        Unset::Flag(false),
        "Under owl2-dl, an exact read first refutes its candidates by one model of the \
         premise, before the candidate limit; off, each candidate goes to its own test.",
    ),
    setting(
        "dl.threads",
        names::DL_THREADS,
        Integer,
        Unset::Number(0),
        "Under owl2-dl, the workers of a classification (0: every core).",
    ),
    setting(
        "dl.max_nodes",
        names::DL_MAX_NODES,
        Limit(None),
        Unset::Text("unlimited"),
        "Under owl2-dl, the most nodes one hypertableau run may hold: a deterministic \
         budget for reproducible runs.",
    ),
    setting(
        "dl.max_branch_points",
        names::DL_MAX_BRANCH_POINTS,
        Limit(None),
        Unset::Text("unlimited"),
        "Under owl2-dl, the most branch points one hypertableau run may open: a \
         deterministic budget; past it the run decides nothing.",
    ),
    setting(
        "dl.max_merges",
        names::DL_MAX_MERGES,
        Limit(None),
        Unset::Text("unlimited"),
        "Under owl2-dl, the most merges one hypertableau run may make: a deterministic \
         budget.",
    ),
    setting(
        "dl.explanation_tests",
        names::DL_EXPLANATION_TESTS,
        Limit(None),
        Unset::Text("unlimited"),
        "Under owl2-dl, the entailment tests one explanation or rejection evidence runs; \
         past them the justification isn't minimal.",
    ),
    setting(
        "dl.lower_bound_timeout",
        names::DL_LOWER_BOUND_TIMEOUT_MS,
        Limit(Some(Duration)),
        Unset::Text("60s"),
        "Under owl2-dl, the time a classification's Horn lower bound may take, at most \
         half of what is left: a route threshold, past it the hypertableau decides \
         (0 or unlimited: only the half).",
    ),
    setting(
        "dl.max_join",
        names::DL_MAX_JOIN,
        Limit(None),
        Unset::Number(1_048_576),
        "Under owl2-dl, the most conclusions one join of the context core may produce: a \
         route threshold, past it the hypertableau decides.",
    ),
    setting(
        "dl.max_join_steps",
        names::DL_MAX_JOIN_STEPS,
        Limit(None),
        Unset::Number(65_536),
        "Under owl2-dl, the most steps one Pred join of the context core may take: a \
         route threshold, past it the hypertableau decides.",
    ),
    // [federation]
    setting(
        "federation.allow",
        names::FEDERATION_ALLOW,
        List { delimiter: "," },
        Unset::Nothing("unset, the list is empty: SERVICE calls no endpoint"),
        "The endpoints SERVICE may call (IRIs or prefixes, * for any).",
    ),
    // [replication]
    setting(
        "replication.mode",
        names::REPLICATION_MODE,
        Choice(&["off", "primary", "replica"]),
        Unset::Text("off"),
        "Read replicas (docs/ops/replication.md): a primary ships its log to replicas, \
         which apply it and answer queries. Both need an on-disk store.",
    ),
    setting(
        "replication.primary",
        names::REPLICATION_PRIMARY,
        Text,
        ADDRESS,
        "A replica's primary: its base URL (https://primary.example:8080).",
    ),
    secret(setting(
        "replication.token",
        names::REPLICATION_TOKEN,
        Text,
        CREDENTIAL,
        "The bearer token a replica presents to its primary (an administrator's).",
    )),
    setting(
        "replication.poll",
        names::REPLICATION_POLL_MS,
        Amount(Duration),
        Unset::Text("500ms"),
        "How long a replica waits before asking again once caught up.",
    ),
    setting(
        "replication.batch_bytes",
        names::REPLICATION_BATCH_BYTES,
        Amount(Bytes),
        Unset::Text("8MiB"),
        "About how much log a replica asks for at once.",
    ),
    setting(
        "replication.round_timeout",
        names::REPLICATION_ROUND_TIMEOUT_MS,
        Limit(Some(Duration)),
        Unset::Text("5min"),
        "The longest one round of following the primary's log may take, its answer whole \
         (0 or unlimited: no total limit, the 30 s limits between pieces stay).",
    ),
    setting(
        "replication.image_timeout",
        names::REPLICATION_IMAGE_TIMEOUT_MS,
        Limit(Some(Duration)),
        Unset::Text("1h"),
        "The longest a replica waits for its primary to prepare an image, until the answer \
         begins (0 or unlimited: no limit); the image then streams as long as its pieces \
         come.",
    ),
    setting(
        "federation.timeout",
        names::FEDERATION_TIMEOUT_MS,
        Amount(Duration),
        Unset::Text("30s"),
        "Per request to an endpoint.",
    ),
    setting(
        "federation.max_rows",
        names::FEDERATION_MAX_ROWS,
        Integer,
        Unset::Number(1_000_000),
        "Rows one request may return.",
    ),
    // [budgets]
    older(
        setting(
            "budgets.query_memory",
            names::MAX_QUERY_MEMORY_BYTES,
            Amount(BytesOrShare),
            Unset::Text("4GiB"),
            "One query's memory envelope: its intermediate and retained results and, under \
             owl2-dl, its DL work; 0 is unlimited.",
        ),
        &["policy.limits.max_query_memory_bytes"],
    ),
    setting(
        "budgets.total_query_memory",
        names::MAX_TOTAL_QUERY_MEMORY_BYTES,
        Amount(BytesOrShare),
        Unset::Text("50%"),
        "Every running request's envelope across the catalog: queries, updates, DL \
         entailment checks and explanations; 0 is unlimited.",
    ),
    setting(
        "budgets.process_memory",
        names::PROCESS_MEMORY_BYTES,
        Amount(BytesOrShare),
        Unset::Text("75%"),
        "The memory the server may hold before a materialisation or a commit's reasoning \
         stops with an error instead of taking the machine; 0 is unlimited.",
    ),
    setting(
        "budgets.huge_pages",
        names::HUGE_PAGES,
        Choice(&["off", "on", "bulk"]),
        Unset::Text("on"),
        "Transparent huge pages for the server's memory (Linux): on is faster over large \
         heaps, off holds less memory while serving, bulk has them only while a bulk load \
         or a materialisation runs.",
    ),
    setting(
        "budgets.reasoning_release",
        names::REASONING_RELEASE,
        Choice(&["off", "on"]),
        Unset::Text("off"),
        "Memory given back between a materialisation's rounds: on lowers and steadies its \
         peak (LUBM 100 by 14 %) for more reasoning time (5.6 %).",
    ),
    setting(
        "budgets.bulk_load_memory",
        names::BULK_LOAD_MEMORY,
        Amount(BytesOrShare),
        Unset::Text("25%"),
        "The quads of a bulk load before they are sorted in chunks and spilled; 0 is \
         unlimited.",
    ),
    setting(
        "budgets.compaction_memory",
        names::COMPACTION_MEMORY,
        Limit(Some(BytesOrShare)),
        Unset::Text("unlimited"),
        "What a merge of index runs may hold beside the run it builds, by a conservative \
         planning bound; below its floor a merge builds one order at a time (0 or \
         unlimited: none).",
    ),
    older(
        setting(
            "budgets.query_timeout",
            names::QUERY_TIMEOUT_MS,
            Amount(Duration),
            Unset::Text("30s"),
            "A query, until its last result is sent.",
        ),
        &["policy.timeouts.query_ms"],
    ),
    older(
        setting(
            "budgets.update_timeout",
            names::UPDATE_TIMEOUT_MS,
            Amount(Duration),
            Unset::Text("60s"),
            "A SPARQL update, reasoning included.",
        ),
        &["policy.timeouts.update_ms"],
    ),
    older(
        setting(
            "budgets.graph_read_timeout",
            names::GRAPH_READ_TIMEOUT_MS,
            Amount(Duration),
            Unset::Text("30s"),
            "A Graph Store or statements read.",
        ),
        &["policy.timeouts.graph_read_ms"],
    ),
    older(
        setting(
            "budgets.graph_write_timeout",
            names::GRAPH_WRITE_TIMEOUT_MS,
            Amount(Duration),
            Unset::Text("60s"),
            "A Graph Store write.",
        ),
        &["policy.timeouts.graph_write_ms"],
    ),
    older(
        setting(
            "budgets.query_text",
            names::MAX_QUERY_BYTES,
            Amount(Bytes),
            Unset::Text("1MiB"),
            "The text of a query.",
        ),
        &["policy.limits.max_query_bytes"],
    ),
    older(
        setting(
            "budgets.update_size",
            names::MAX_UPDATE_BYTES,
            Amount(Bytes),
            Unset::Text("16MiB"),
            "A SPARQL update request.",
        ),
        &["policy.limits.max_update_bytes"],
    ),
    older(
        setting(
            "budgets.upload_size",
            names::MAX_RDF_UPLOAD_BYTES,
            Amount(Bytes),
            Unset::Text("128MiB"),
            "An RDF payload.",
        ),
        &["policy.limits.max_rdf_upload_bytes"],
    ),
    older(
        setting(
            "budgets.result_cache",
            names::QUERY_CACHE_BYTES,
            Amount(BytesOrShare),
            Unset::Computed,
            "Results of query parts (id columns) kept for repeated queries and shared \
             sub-patterns; 0 switches the cache off. Unset: 2% of the process's memory, kept \
             between 64MiB and 8GiB (64MiB where the memory can't be read); a share set \
             explicitly is taken as written, without those bounds.",
        ),
        &["store.query_cache_bytes"],
    ),
    setting(
        "budgets.result_cache_pins",
        names::PINNED_QUERIES,
        List { delimiter: ";" },
        Unset::Nothing("unset, the list is empty: no query is pinned"),
        "SPARQL query files whose results are pinned in the result cache at startup, each \
         under its file name without the extension.",
    ),
    // [policy]
    setting(
        "policy.rate_limits.window_secs",
        names::RATE_LIMIT_WINDOW_SECS,
        Integer,
        Unset::Number(60),
        "The rate limits' window in seconds.",
    ),
    setting(
        "policy.rate_limits.read_requests_per_window",
        names::READ_REQUESTS_PER_WINDOW,
        Integer,
        Unset::Number(0),
        "Read requests per client and window.",
    ),
    setting(
        "policy.rate_limits.write_requests_per_window",
        names::WRITE_REQUESTS_PER_WINDOW,
        Integer,
        Unset::Number(0),
        "Write requests per client and window.",
    ),
    setting(
        "policy.rate_limits.admin_requests_per_window",
        names::ADMIN_REQUESTS_PER_WINDOW,
        Integer,
        Unset::Number(0),
        "Administrative requests per client and window.",
    ),
    setting(
        "policy.sparql_parse_error_profile",
        names::SPARQL_PARSE_ERROR_PROFILE,
        Choice(&["problem-json", "plain-text", "fuseki-plain-text"]),
        Unset::Text("problem-json"),
        "How SPARQL syntax errors are answered.",
    ),
    setting(
        "policy.exposure.operator_ui",
        names::ENABLE_OPERATOR_UI,
        Bool,
        Unset::Flag(true),
        "Whether the operator console is served.",
    ),
    setting(
        "policy.exposure.metrics",
        names::ENABLE_METRICS,
        Bool,
        Unset::Flag(true),
        "Whether the Prometheus metrics are served.",
    ),
    // [auth]
    setting(
        "auth.mode",
        names::AUTH_MODE,
        Choice(&[
            "none",
            "bearer-static",
            "bearer-jwt",
            "mtls",
            "oidc-introspection",
        ]),
        Unset::Text("none"),
        "How requests are authenticated.",
    ),
    setting(
        "auth.access_policy",
        names::ACCESS_POLICY,
        Text,
        OPTIONAL_FILE,
        "An access policy file, imported into the access state at the first start.",
    ),
    setting(
        "auth.workspace_base",
        names::WORKSPACE_BASE,
        Text,
        Unset::Text("urn:nrese:"),
        "What personal space and workspace graph prefixes start with.",
    ),
    setting(
        "auth.local_logins",
        names::LOCAL_LOGINS,
        Bool,
        Unset::Flag(true),
        "Whether users of the access state log in with passwords.",
    ),
    setting(
        "auth.trusted_proxies",
        names::AUTH_TRUSTED_PROXIES,
        List { delimiter: "," },
        LOOPBACK,
        "The proxies (addresses or ranges) whose X-Forwarded-For names the client, for login throttling.",
    ),
    secret(setting(
        "auth.bearer_static.read_token",
        names::AUTH_READ_TOKEN,
        Text,
        CREDENTIAL,
        "The static bearer token that may read.",
    )),
    secret(setting(
        "auth.bearer_static.admin_token",
        names::AUTH_ADMIN_TOKEN,
        Text,
        CREDENTIAL,
        "The static bearer token that may administer.",
    )),
    secret(setting(
        "auth.bearer_jwt.shared_secret",
        names::AUTH_JWT_SECRET,
        Text,
        CREDENTIAL,
        "The HMAC secret JWTs are signed with.",
    )),
    setting(
        "auth.bearer_jwt.issuer",
        names::AUTH_JWT_ISSUER,
        Text,
        UNCHECKED_CLAIM,
        "The issuer JWTs must name.",
    ),
    setting(
        "auth.bearer_jwt.audience",
        names::AUTH_JWT_AUDIENCE,
        Text,
        UNCHECKED_CLAIM,
        "The audience JWTs must name.",
    ),
    setting(
        "auth.bearer_jwt.read_role",
        names::AUTH_JWT_READ_ROLE,
        Text,
        Unset::Text("nrese.read"),
        "The role that may read.",
    ),
    setting(
        "auth.bearer_jwt.admin_role",
        names::AUTH_JWT_ADMIN_ROLE,
        Text,
        Unset::Text("nrese.admin"),
        "The role that may administer.",
    ),
    setting(
        "auth.bearer_jwt.leeway_seconds",
        names::AUTH_JWT_LEEWAY_SECS,
        Integer,
        Unset::Number(30),
        "Clock leeway for expiry checks, in seconds.",
    ),
    setting(
        "auth.mtls.subject_header",
        names::AUTH_MTLS_SUBJECT_HEADER,
        Text,
        Unset::Text("x-client-cert-subject"),
        "The header the TLS-terminating proxy passes the client certificate's subject in.",
    ),
    setting(
        "auth.mtls.read_subjects",
        names::AUTH_MTLS_READ_SUBJECTS,
        List { delimiter: ";" },
        NO_READERS,
        "The subjects that may read.",
    ),
    setting(
        "auth.mtls.admin_subjects",
        names::AUTH_MTLS_ADMIN_SUBJECTS,
        List { delimiter: ";" },
        Unset::Nothing("the mtls mode needs it: only the operator knows its administrators"),
        "The subjects that may administer.",
    ),
    setting(
        "auth.mtls.trusted_proxies",
        names::AUTH_MTLS_TRUSTED_PROXIES,
        List { delimiter: "," },
        LOOPBACK,
        "The peers (addresses or ranges) that may send the subject header.",
    ),
    setting(
        "auth.oidc_introspection.introspection_url",
        names::AUTH_OIDC_INTROSPECTION_URL,
        Text,
        ADDRESS,
        "The OAuth 2.0 token introspection endpoint.",
    ),
    setting(
        "auth.oidc_introspection.client_id",
        names::AUTH_OIDC_CLIENT_ID,
        Text,
        Unset::Nothing("the identity provider names it; unset, the server introspects without one"),
        "The client id the server introspects as.",
    ),
    secret(setting(
        "auth.oidc_introspection.client_secret",
        names::AUTH_OIDC_CLIENT_SECRET,
        Text,
        CREDENTIAL,
        "The client secret the server introspects with.",
    )),
    setting(
        "auth.oidc_introspection.read_role",
        names::AUTH_OIDC_READ_ROLE,
        Text,
        Unset::Text("nrese.read"),
        "The role that may read.",
    ),
    setting(
        "auth.oidc_introspection.admin_role",
        names::AUTH_OIDC_ADMIN_ROLE,
        Text,
        Unset::Text("nrese.admin"),
        "The role that may administer.",
    ),
    setting(
        "auth.oidc_introspection.timeout_ms",
        names::AUTH_OIDC_TIMEOUT_MS,
        Integer,
        Unset::Number(5000),
        "Per introspection request, in milliseconds.",
    ),
    // [ai]
    setting(
        "ai.enabled",
        names::AI_ENABLED,
        Bool,
        Unset::Flag(false),
        "Whether AI query suggestions are offered.",
    ),
    setting(
        "ai.provider",
        names::AI_PROVIDER,
        Choice(&["disabled", "gemini", "openrouter"]),
        Unset::Text("disabled"),
        "Who makes the suggestions.",
    ),
    setting(
        "ai.model",
        names::AI_MODEL,
        Text,
        Unset::Text("gemini-2.5-flash"),
        "The provider's model.",
    ),
    setting(
        "ai.timeout_ms",
        names::AI_TIMEOUT_MS,
        Integer,
        Unset::Number(20_000),
        "Per suggestion request, in milliseconds.",
    ),
    setting(
        "ai.max_suggestions",
        names::AI_MAX_SUGGESTIONS,
        Integer,
        Unset::Number(4),
        "Suggestions per request.",
    ),
    setting(
        "ai.system_prompt",
        names::AI_SYSTEM_PROMPT,
        Text,
        Unset::Text(crate::ai::DEFAULT_SYSTEM_PROMPT),
        "The system prompt of suggestion requests.",
    ),
    secret(setting(
        "ai.gemini.api_key",
        names::AI_GOOGLE_API_KEY,
        Text,
        Unset::Nothing("a credential: unset, the environment's GOOGLE_API_KEY is used"),
        "The Gemini API key.",
    )),
    setting(
        "ai.gemini.api_base",
        names::AI_GOOGLE_API_BASE,
        Text,
        Unset::Text("https://generativelanguage.googleapis.com"),
        "The Gemini API's base URL.",
    ),
    secret(setting(
        "ai.openrouter.api_key",
        names::AI_OPENROUTER_API_KEY,
        Text,
        CREDENTIAL,
        "The OpenRouter API key.",
    )),
    setting(
        "ai.openrouter.api_base",
        names::AI_OPENROUTER_API_BASE,
        Text,
        Unset::Text("https://openrouter.ai/api/v1"),
        "The OpenRouter API's base URL.",
    ),
    setting(
        "ai.openrouter.site_url",
        names::AI_OPENROUTER_SITE_URL,
        Text,
        Unset::Nothing("optional: unset, no site URL is sent"),
        "The site URL sent to OpenRouter.",
    ),
    setting(
        "ai.openrouter.app_name",
        names::AI_OPENROUTER_APP_NAME,
        Text,
        Unset::Nothing("optional: unset, no application name is sent"),
        "The application name sent to OpenRouter.",
    ),
];

/// The setting with file key `key` (or an older one), and whether `key` is an older one.
pub fn by_key(key: &str) -> Option<&'static Setting> {
    SETTINGS
        .iter()
        .find(|setting| setting.key == key || setting.older.contains(&key))
}

/// Whether `key` is a table of the file (a prefix of setting keys).
fn is_table(key: &str) -> bool {
    SETTINGS.iter().any(|setting| {
        std::iter::once(setting.key)
            .chain(setting.older.iter().copied())
            .any(|name| {
                name.strip_prefix(key)
                    .is_some_and(|rest| rest.starts_with('.'))
            })
    })
}

/// The settings of a parsed configuration file, by environment name. Unknown keys, values
/// of the wrong kind, and a setting under two of its keys are errors that name the key.
pub(super) fn from_file(document: &toml::Table) -> Result<KeyValueSource> {
    let mut values: BTreeMap<&'static str, (String, String)> = BTreeMap::new();
    walk(document, "", &mut values)?;
    let mut source = KeyValueSource::default();
    for (env, (_, value)) in values {
        source.insert(env, value);
    }
    Ok(source)
}

fn walk(
    table: &toml::Table,
    prefix: &str,
    values: &mut BTreeMap<&'static str, (String, String)>,
) -> Result<()> {
    for (name, value) in table {
        let key = match prefix {
            "" => name.clone(),
            prefix => format!("{prefix}.{name}"),
        };
        if let (toml::Value::Table(inner), true) = (value, is_table(&key)) {
            walk(inner, &key, values)?;
            continue;
        }
        let Some(setting) = by_key(&key) else {
            bail!("unknown key '{key}'");
        };
        let text = file_value(setting, &key, value)?;
        if let Some((first, _)) = values.get(setting.env) {
            bail!("{} is set twice: as '{first}' and as '{key}'", setting.key);
        }
        values.insert(setting.env, (key, text));
    }
    Ok(())
}

/// A file value as the environment would hold it.
fn file_value(setting: &Setting, key: &str, value: &toml::Value) -> Result<String> {
    use toml::Value as V;
    let wrong = |expected: &str| anyhow::anyhow!("'{key}' must be {expected}");
    Ok(match (setting.kind, value) {
        (Text | Choice(_), V::String(text)) => text.clone(),
        (Text | Choice(_), _) => return Err(wrong("text")),
        (Bool, V::Boolean(flag)) => flag.to_string(),
        (Bool, _) => return Err(wrong("true or false")),
        (Integer, V::Integer(number)) if *number >= 0 => number.to_string(),
        (Integer, _) => return Err(wrong("a whole number, 0 or more")),
        (Amount(_), V::Integer(number)) if *number >= 0 => number.to_string(),
        (Amount(_), V::String(text)) => text.clone(),
        (Amount(_), _) => return Err(wrong("a number or a number with a unit")),
        (Limit(_), V::Integer(number)) if *number >= 0 => number.to_string(),
        (Limit(_), V::String(text)) => text.clone(),
        (Limit(_), _) => return Err(wrong("a number, 0 or \"unlimited\"")),
        (List { .. }, V::String(text)) => text.clone(),
        (List { delimiter }, V::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| wrong("text or a list of texts"))
            })
            .collect::<Result<Vec<_>>>()?
            .join(delimiter),
        (List { .. }, _) => return Err(wrong("text or a list of texts")),
    })
}

/// Command-line overrides (`--set key=value`) by environment name. Secrets are refused:
/// a command line is visible to every user of the machine (the process list).
pub(super) fn from_overrides(overrides: &[(String, String)]) -> Result<KeyValueSource> {
    let mut source = KeyValueSource::default();
    for (key, value) in overrides {
        let Some(setting) = by_key(key) else {
            bail!("--set: unknown key '{key}'");
        };
        if setting.secret {
            bail!(
                "--set: '{key}' is a secret, and a command line is visible in the process list; set it in the configuration file or as {}",
                setting.env
            );
        }
        source.insert(setting.env, value.clone());
    }
    Ok(source)
}

/// The JSON Schema (2020-12) of the configuration file.
pub fn schema() -> Value {
    let mut root = Map::new();
    // Each setting under its key, and under its older keys, deprecated (they still work).
    let entries = SETTINGS.iter().flat_map(|setting| {
        std::iter::once((setting.key, property(setting))).chain(setting.older.iter().map(|older| {
            let mut property = property(setting);
            property["deprecated"] = json!(true);
            property["description"] = json!(format!("Older name of `{}`.", setting.key));
            (*older, property)
        }))
    });
    for (key, property) in entries {
        let mut node = &mut root;
        let mut parts = key.split('.').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.insert(part.to_owned(), property);
                break;
            }
            let table = node.entry(part.to_owned()).or_insert_with(
                || json!({ "type": "object", "additionalProperties": false, "properties": {} }),
            );
            node = table["properties"]
                .as_object_mut()
                .expect("a table's properties are an object");
        }
    }
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://nrese.dev/schema/config.json",
        "title": "NRESE server configuration (config.toml)",
        "type": "object",
        "additionalProperties": false,
        "properties": root,
    })
}

fn property(setting: &Setting) -> Value {
    let mut property = match setting.kind {
        Text => json!({ "type": "string" }),
        Bool => json!({ "type": "boolean" }),
        Integer => json!({ "type": "integer", "minimum": 0 }),
        Amount(unit) => json!({
            "type": ["integer", "string"],
            "minimum": 0,
            "x-unit": match unit {
                Bytes => "bytes",
                BytesOrShare => "bytes-or-share",
                Duration => "milliseconds",
            },
        }),
        Limit(unit) => json!({
            "type": ["integer", "string"],
            "minimum": 0,
            "x-unit": match unit {
                Some(Bytes) => "bytes",
                Some(BytesOrShare) => "bytes-or-share",
                Some(Duration) => "milliseconds",
                None => "count",
            },
            "x-unlimited": ["0", "unlimited"],
        }),
        List { .. } => json!({
            "anyOf": [
                { "type": "string" },
                { "type": "array", "items": { "type": "string" } },
            ],
        }),
        Choice(values) => json!({ "type": "string", "enum": values }),
    };
    let object = property.as_object_mut().expect("an object");
    object.insert("description".to_owned(), json!(setting.doc));
    let default = match setting.unset {
        Unset::Text(text) => Some(json!(text)),
        Unset::Number(number) => Some(json!(number)),
        Unset::Flag(flag) => Some(json!(flag)),
        Unset::Nothing(_) | Unset::Computed => None,
    };
    if let Some(default) = default {
        object.insert("default".to_owned(), default);
    }
    object.insert("x-env".to_owned(), json!(setting.env));
    if setting.secret {
        object.insert("writeOnly".to_owned(), json!(true));
    }
    if !setting.older.is_empty() {
        object.insert("x-older-keys".to_owned(), json!(setting.older));
    }
    property
}

/// Non-setting `NRESE_*` variables explicitly documented in `docs/ops/config-reference.md`.
const REFERENCE_NON_SETTINGS: &[&str] = &[names::CONFIG_PATH, "NRESE_CLASSIFY_TRACE"];

struct ReferenceRow<'a> {
    line: usize,
    in_dl_limits_table: bool,
    key_cell: &'a str,
    env_cell: &'a str,
    type_cell: &'a str,
    default_cell: &'a str,
    scope_cell: &'a str,
    meaning_cell: &'a str,
}

fn parse_table_cells(row: &str) -> Vec<&str> {
    row.trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect()
}

fn extract_anchor_id(line: &str) -> Option<&str> {
    let rest = line.split("<a id=\"").nth(1)?;
    rest.split("\"></a>").next()
}

fn extract_bound_number(text: &str, phrase: &str) -> Option<u64> {
    let rest = text.split(phrase).nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn scan_nrese_env_tokens(text: &str) -> BTreeMap<&str, ()> {
    let mut found = BTreeMap::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 6 <= bytes.len() {
        if &bytes[i..i + 6] == b"NRESE_" {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if prev_ok {
                let mut end = i + 6;
                while end < bytes.len()
                    && (bytes[end].is_ascii_uppercase()
                        || bytes[end].is_ascii_digit()
                        || bytes[end] == b'_')
                {
                    end += 1;
                }
                if end > i + 6 {
                    found.insert(&text[i..end], ());
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    found
}

/// Checks `docs/ops/config-reference.md` bidirectionally against [`SETTINGS`] and [`schema`].
/// Every setting in code must have an anchored row matching its key, env var, kind, choices,
/// bounds, secret flag, default/requiredness and scope, and no row or `NRESE_*` variable may
/// appear in the reference unless backed by [`SETTINGS`] or [`REFERENCE_NON_SETTINGS`].
pub fn check_reference_consistency(reference: &str) -> std::result::Result<(), Vec<String>> {
    let mut wrong = Vec::new();
    let mut rows: BTreeMap<&str, ReferenceRow<'_>> = BTreeMap::new();
    let mut headers: Vec<&str> = Vec::new();
    let mut in_dl_limits_table = false;

    for (idx, line) in reference.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.contains("of type limit") {
            in_dl_limits_table = true;
        } else if trimmed.starts_with("## ") {
            in_dl_limits_table = false;
        }
        if trimmed.contains("owl2-dl") && trimmed.contains("all scope start") {
            wrong.push(format!(
                "docs/ops/config-reference.md:{line_no}: says 'all scope start' though dl.outside_profile is scope repo"
            ));
        }
        if !trimmed.starts_with('|') {
            headers.clear();
            continue;
        }
        if trimmed.starts_with("|---") || trimmed.starts_with("| ---") {
            continue;
        }
        let cells = parse_table_cells(trimmed);
        if headers.is_empty() {
            headers = cells;
            continue;
        }
        if headers == ["Type", "What the value is"] || headers == ["Scope", "When it takes effect"]
        {
            continue;
        }
        let Some(anchor) = extract_anchor_id(trimmed) else {
            wrong.push(format!(
                "docs/ops/config-reference.md:{line_no}: setting row lacks <a id=\"...\"> anchor"
            ));
            continue;
        };
        let parsed = match cells.as_slice() {
            [k, e, t, d, s, m] => ReferenceRow {
                line: line_no,
                in_dl_limits_table: false,
                key_cell: k,
                env_cell: e,
                type_cell: t,
                default_cell: d,
                scope_cell: s,
                meaning_cell: m,
            },
            [k, e, t, d, m] => ReferenceRow {
                line: line_no,
                in_dl_limits_table: false,
                key_cell: k,
                env_cell: e,
                type_cell: t,
                default_cell: d,
                scope_cell: "start",
                meaning_cell: m,
            },
            [c0, d, m] => {
                let env_cell = c0
                    .split("(`")
                    .nth(1)
                    .and_then(|rest| rest.split("`)").next())
                    .unwrap_or("");
                let type_cell = c0.split("),").nth(1).map(str::trim).unwrap_or("");
                let scope_cell = if m.contains("Scope repo") {
                    "repo"
                } else {
                    "start"
                };
                ReferenceRow {
                    line: line_no,
                    in_dl_limits_table,
                    key_cell: c0,
                    env_cell,
                    type_cell,
                    default_cell: d,
                    scope_cell,
                    meaning_cell: m,
                }
            }
            _ => {
                wrong.push(format!(
                    "docs/ops/config-reference.md:{line_no}: unexpected table column count {}",
                    cells.len()
                ));
                continue;
            }
        };
        if rows.insert(anchor, parsed).is_some() {
            wrong.push(format!(
                "docs/ops/config-reference.md:{line_no}: duplicate anchor '{anchor}'"
            ));
        }
    }

    // Reverse check: no documented row absent from SETTINGS.
    for (&anchor, row) in &rows {
        if !SETTINGS.iter().any(|s| s.key == anchor) {
            wrong.push(format!(
                "docs/ops/config-reference.md:{}: documented setting '{anchor}' is not in SETTINGS",
                row.line
            ));
        }
    }

    // Reverse check: no NRESE_* env name absent from SETTINGS (except explicit non-settings).
    for env_tok in scan_nrese_env_tokens(reference).into_keys() {
        let known =
            SETTINGS.iter().any(|s| s.env == env_tok) || REFERENCE_NON_SETTINGS.contains(&env_tok);
        if !known {
            wrong.push(format!(
                "docs/ops/config-reference.md: unknown env variable '{env_tok}' is not in SETTINGS"
            ));
        }
    }

    // Forward & per-row checks against SETTINGS and generated schema().
    let schema = schema();
    for setting in SETTINGS {
        let Some(row) = rows.get(setting.key) else {
            wrong.push(format!(
                "{} ({}): missing anchored row in docs/ops/config-reference.md",
                setting.key, setting.env
            ));
            continue;
        };
        let rline = row.line;
        let t_low = row.type_cell.to_ascii_lowercase();
        let backtick_key = format!("`{}`", setting.key);
        if !row.key_cell.contains(&backtick_key) {
            wrong.push(format!(
                "docs/ops/config-reference.md:{rline}: key cell does not name `{}`",
                setting.key
            ));
        }
        if !row.env_cell.contains(setting.env) {
            wrong.push(format!(
                "docs/ops/config-reference.md:{rline}: env cell {:?} does not name `{}`",
                row.env_cell, setting.env
            ));
        }
        for older_key in setting.older {
            let suffix = older_key.rsplit('.').next().unwrap_or(older_key);
            if !reference.contains(&format!("`{older_key}`"))
                && !reference.contains(&format!("`{suffix}`"))
            {
                wrong.push(format!(
                    "{}: older key `{older_key}` is not documented in docs/ops/config-reference.md",
                    setting.key
                ));
            }
        }
        if setting.secret && !t_low.contains("secret") {
            wrong.push(format!(
                "docs/ops/config-reference.md:{rline}: secret setting {} omits 'secret' in type",
                setting.key
            ));
        }
        if !setting.secret && t_low.contains("secret") {
            wrong.push(format!(
                "docs/ops/config-reference.md:{rline}: non-secret setting {} is marked 'secret'",
                setting.key
            ));
        }
        match setting.kind {
            Bool => {
                if !t_low.contains("bool") {
                    wrong.push(format!(
                        "docs/ops/config-reference.md:{rline}: Bool {} has type {:?}",
                        setting.key, row.type_cell
                    ));
                }
                if row.in_dl_limits_table {
                    wrong.push(format!(
                        "docs/ops/config-reference.md:{rline}: Bool {} is placed inside the dl.* 'of type limit' table",
                        setting.key
                    ));
                }
            }
            Integer => {
                if !t_low.contains("integer") {
                    wrong.push(format!(
                        "docs/ops/config-reference.md:{rline}: Integer {} has type {:?}",
                        setting.key, row.type_cell
                    ));
                }
            }
            Choice(values) => {
                for value in values {
                    let quoted = format!("`{value}`");
                    if !row.type_cell.contains(&quoted) && !row.meaning_cell.contains(&quoted) {
                        wrong.push(format!(
                            "docs/ops/config-reference.md:{rline}: choice `{value}` of {} missing from doc",
                            setting.key
                        ));
                    }
                }
            }
            Limit(_) => {
                if !row.in_dl_limits_table && !t_low.contains("limit") {
                    wrong.push(format!(
                        "docs/ops/config-reference.md:{rline}: Limit {} has type {:?} without 'limit'",
                        setting.key, row.type_cell
                    ));
                }
            }
            List { delimiter } => {
                if !row.type_cell.contains(delimiter) {
                    wrong.push(format!(
                        "docs/ops/config-reference.md:{rline}: List {} omits delimiter {:?} in type",
                        setting.key, delimiter
                    ));
                }
            }
            Text | Amount(_) => {}
        }

        // Look up the generated schema node for bounds and default checks.
        let mut node = &schema["properties"];
        let mut parts = setting.key.split('.').peekable();
        while let Some(part) = parts.next() {
            node = match parts.peek() {
                Some(_) => &node[part]["properties"],
                None => &node[part],
            };
        }
        let doc_min = extract_bound_number(&t_low, "at least ");
        let doc_max = extract_bound_number(&t_low, "at most ");
        let schema_min = node.get("minimum").and_then(Value::as_u64);
        let schema_max = node.get("maximum").and_then(Value::as_u64);
        if let Some(min) = doc_min
            && schema_min != Some(min)
        {
            wrong.push(format!(
                "{}: docs/ops/config-reference.md:{rline} says 'at least {min}', but schema has minimum={schema_min:?}",
                setting.key
            ));
        }
        if let Some(min) = schema_min
            && min > 0
            && doc_min != Some(min)
        {
            wrong.push(format!(
                "{}: schema has minimum={min}, but docs/ops/config-reference.md:{rline} omits 'at least {min}'",
                setting.key
            ));
        }
        if let Some(max) = doc_max
            && schema_max != Some(max)
        {
            wrong.push(format!(
                "{}: docs/ops/config-reference.md:{rline} says 'at most {max}', but schema has maximum={schema_max:?}",
                setting.key
            ));
        }
        if let Some(max) = schema_max
            && doc_max != Some(max)
        {
            wrong.push(format!(
                "{}: schema has maximum={max}, but docs/ops/config-reference.md:{rline} omits 'at most {max}'",
                setting.key
            ));
        }

        if let Some(default) = node.get("default") {
            let stated = match default {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let code = row
                .default_cell
                .strip_prefix('`')
                .and_then(|rest| rest.split('`').next());
            if code != Some(stated.as_str()) {
                wrong.push(format!(
                    "{}: schema default is `{stated}`, docs/ops/config-reference.md:{rline} Default cell is {:?}",
                    setting.key, row.default_cell
                ));
            }
        }
    }

    // Process-wide scope check against ProcessSettings' four settings.
    let expected_process = [
        "budgets.huge_pages",
        "budgets.reasoning_release",
        "store.index_encoding",
        "store.vocabulary",
    ];
    let mut doc_process: Vec<&str> = rows
        .iter()
        .filter(|(_, r)| r.scope_cell.to_ascii_lowercase().starts_with("process"))
        .map(|(&k, _)| k)
        .collect();
    doc_process.sort_unstable();
    if doc_process != expected_process {
        wrong.push(format!(
            "docs/ops/config-reference.md: process-scoped rows {doc_process:?} != {expected_process:?}"
        ));
    }

    if wrong.is_empty() { Ok(()) } else { Err(wrong) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn secrets_are_refused_on_the_command_line() {
        let set = |key: &str| super::from_overrides(&[(key.to_owned(), "x".to_owned())]);
        let error = set("auth.bearer_jwt.shared_secret")
            .unwrap_err()
            .to_string();
        assert!(error.contains("secret"), "{error}");
        assert!(set("auth.bearer_jwt.issuer").is_ok());
    }

    use super::*;

    #[test]
    fn every_environment_name_is_one_setting() {
        let mut envs: Vec<&str> = SETTINGS.iter().map(|setting| setting.env).collect();
        let count = envs.len();
        envs.sort_unstable();
        envs.dedup();
        assert_eq!(envs.len(), count, "an environment name twice");
        let mut keys: Vec<&str> = SETTINGS
            .iter()
            .flat_map(|setting| std::iter::once(setting.key).chain(setting.older.iter().copied()))
            .collect();
        let count = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), count, "a file key twice");
        // Every name the configuration reads is a setting (but the config file's path).
        let source = include_str!("env_names.rs");
        for line in source.lines().filter(|line| line.starts_with("pub const ")) {
            let env = line.split('"').nth(1).expect("a quoted name");
            assert!(
                env == names::CONFIG_PATH || SETTINGS.iter().any(|setting| setting.env == env),
                "{env} is no setting"
            );
        }
    }

    /// The operator reference and the setting registry agree bidirectionally: every
    /// setting is documented with matching env, type, choices, bounds, default and scope,
    /// and nothing undocumented or unread appears in either place.
    #[test]
    fn the_reference_documents_every_setting() {
        let reference = include_str!("../../../../docs/ops/config-reference.md");
        if let Err(wrong) = check_reference_consistency(reference) {
            panic!("docs/ops/config-reference.md drift:\n{}", wrong.join("\n"));
        }
    }

    /// Every listed choice is a value the configuration takes.
    #[test]
    fn every_choice_is_accepted() {
        for setting in SETTINGS {
            let Choice(values) = setting.kind else {
                continue;
            };
            for value in values {
                let mut source = KeyValueSource::default();
                source.insert(setting.env, *value);
                // What some choices need besides.
                match (setting.key, *value) {
                    ("reasoner.mode", "custom") => {
                        let dir = tempfile::tempdir().expect("temp dir");
                        let rules = dir.path().join("rules.n3");
                        std::fs::write(&rules, "{ ?x <urn:p> ?y } => { ?y <urn:p> ?x } .")
                            .expect("rules");
                        source.insert(names::REASONING_RULES, rules.display().to_string());
                        super::super::ServerConfig::from_source(&source)
                            .unwrap_or_else(|error| panic!("{}={value}: {error:#}", setting.key));
                        continue;
                    }
                    ("server.deployment_posture", "internal-authenticated") => {
                        source.insert(names::AUTH_MODE, "bearer-static");
                        source.insert(names::AUTH_READ_TOKEN, "r");
                        source.insert(names::AUTH_ADMIN_TOKEN, "a");
                    }
                    ("server.deployment_posture", "replacement-grade") => {
                        source.insert(names::AUTH_MODE, "bearer-static");
                        source.insert(names::AUTH_READ_TOKEN, "r");
                        source.insert(names::AUTH_ADMIN_TOKEN, "a");
                        source.insert(names::STORE_MODE, "on-disk");
                    }
                    ("auth.mode", "bearer-static") => {
                        source.insert(names::AUTH_READ_TOKEN, "r");
                        source.insert(names::AUTH_ADMIN_TOKEN, "a");
                    }
                    ("auth.mode", "bearer-jwt") => {
                        source.insert(names::AUTH_JWT_SECRET, "s");
                    }
                    ("auth.mode", "mtls") => {
                        source.insert(names::AUTH_MTLS_ADMIN_SUBJECTS, "CN=a");
                    }
                    ("auth.mode", "oidc-introspection") => {
                        source.insert(names::AUTH_OIDC_INTROSPECTION_URL, "https://idp/introspect");
                        source.insert(names::AUTH_OIDC_CLIENT_ID, "c");
                        source.insert(names::AUTH_OIDC_CLIENT_SECRET, "s");
                    }
                    ("replication.mode", "primary") => {
                        source.insert(names::STORE_MODE, "on-disk");
                    }
                    ("replication.mode", "replica") => {
                        source.insert(names::STORE_MODE, "on-disk");
                        source.insert(names::REPLICATION_PRIMARY, "https://primary:8080");
                    }
                    ("ai.provider", "gemini") => {
                        source.insert(names::AI_GOOGLE_API_KEY, "k");
                    }
                    ("ai.provider", "openrouter") => {
                        source.insert(names::AI_OPENROUTER_API_KEY, "k");
                    }
                    _ => {}
                }
                super::super::ServerConfig::from_source(&source)
                    .unwrap_or_else(|error| panic!("{}={value}: {error:#}", setting.key));
            }
        }
    }

    #[test]
    fn the_schema_nests_the_tables_and_marks_secrets() {
        let schema = schema();
        let budgets = &schema["properties"]["budgets"]["properties"];
        assert_eq!(budgets["query_timeout"]["x-env"], names::QUERY_TIMEOUT_MS);
        assert_eq!(
            budgets["query_timeout"]["x-older-keys"][0],
            "policy.timeouts.query_ms"
        );
        let jwt = &schema["properties"]["auth"]["properties"]["bearer_jwt"]["properties"];
        assert_eq!(jwt["shared_secret"]["writeOnly"], true);
        let timeouts = &schema["properties"]["policy"]["properties"]["timeouts"]["properties"];
        assert_eq!(timeouts["query_ms"]["deprecated"], true);
        assert_eq!(timeouts["query_ms"]["x-env"], names::QUERY_TIMEOUT_MS);
        assert_eq!(
            schema["properties"]["store"]["properties"]["mode"]["enum"][1],
            "on-disk"
        );
    }
}
