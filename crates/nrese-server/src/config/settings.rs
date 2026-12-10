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
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use super::env_names as names;
use super::env_values;
use super::source::{ConfigSource, KeyValueSource};
use super::units;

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

/// Inclusive integer bounds of a setting: emitted as JSON Schema `minimum`/`maximum`,
/// checked against `docs/ops/config-reference.md`, and enforced at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

impl Bounds {
    pub const UNBOUNDED: Self = Self {
        min: None,
        max: None,
    };
}

/// Where a setting takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Start,
    Repo,
    Process,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Repo => "repo",
            Self::Process => "process",
        }
    }
}

/// What a setting is when nothing sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unset {
    /// The default, as the file writes it: the schema's `default`.
    Text(&'static str),
    Number(u64),
    Flag(bool),
    /// A byte-size default from its owning crate's constant; formatted canonically for the schema.
    Bytes(u64),
    /// A duration default in milliseconds from its owning crate's constant; formatted canonically.
    DurationMs(u64),
    /// An unlimited budget (`"unlimited"` in the schema, `None` at runtime).
    Unlimited,
    /// Optional: no value until set (`none` in the operator reference). Why, in words.
    Optional(&'static str),
    /// Required in the mode it belongs to (`required` in the operator reference). Why, in words.
    Required(&'static str),
    /// A default that no value states (one that depends on the host, where a value set
    /// explicitly is taken as written): the description says what it is, and the schema
    /// has no `default`. The tests list each such setting with its reason.
    Computed,
}

/// Formats a byte default into the shortest exact binary-unit string (`4GiB`, `256MiB`, `1MiB`).
fn format_bytes_default(bytes: u64) -> String {
    if bytes > 0 && bytes % (1 << 30) == 0 {
        format!("{}GiB", bytes >> 30)
    } else if bytes > 0 && bytes % (1 << 20) == 0 {
        format!("{}MiB", bytes >> 20)
    } else if bytes > 0 && bytes % (1 << 10) == 0 {
        format!("{}KiB", bytes >> 10)
    } else {
        bytes.to_string()
    }
}

/// Formats a millisecond default into the canonical unit string (`500ms`, `30s`, `60s`, `5min`, `1h`).
fn format_duration_default(ms: u64) -> String {
    if ms > 0 && ms % 3_600_000 == 0 {
        format!("{}h", ms / 3_600_000)
    } else if ms >= 120_000 && ms % 60_000 == 0 {
        format!("{}min", ms / 60_000)
    } else if ms >= 1_000 && ms % 1_000 == 0 {
        format!("{}s", ms / 1_000)
    } else {
        format!("{ms}ms")
    }
}

/// Formats choice names as `'a' or 'b'` or `'a', 'b' or 'c'`.
fn format_expected_choices(choices: &[&str]) -> String {
    match choices {
        [] => String::new(),
        [only] => format!("'{only}'"),
        [init @ .., last] => {
            let head = init
                .iter()
                .map(|choice| format!("'{choice}'"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{head} or '{last}'")
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Setting {
    /// The key in the configuration file (`store.data_dir`).
    pub key: &'static str,
    /// The environment variable.
    pub env: &'static str,
    /// Secondary environment variable consulted when `env` is unset (e.g. `GOOGLE_API_KEY`).
    pub fallback_env: Option<&'static str>,
    /// Older file keys that still work; a setting under two of its keys is an error.
    pub older: &'static [&'static str],
    pub kind: Kind,
    /// Inclusive integer bounds (if any).
    pub bounds: Bounds,
    /// Where the setting takes effect (`start`, `repo`, or `process`).
    pub scope: Scope,
    /// Its default or absence semantics.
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
        fallback_env: None,
        older: &[],
        kind,
        bounds: Bounds::UNBOUNDED,
        scope: Scope::Start,
        unset,
        secret: false,
        doc,
    }
}

impl Setting {
    const fn with_older(mut self, keys: &'static [&'static str]) -> Self {
        self.older = keys;
        self
    }

    const fn with_secret(mut self) -> Self {
        self.secret = true;
        self
    }

    const fn min(mut self, min: u64) -> Self {
        self.bounds.min = Some(min);
        self
    }

    const fn max(mut self, max: u64) -> Self {
        self.bounds.max = Some(max);
        self
    }

    const fn scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    const fn fallback_env(mut self, env: &'static str) -> Self {
        self.fallback_env = Some(env);
        self
    }

    /// Raw text from `source`, falling back to `fallback_env` when configured.
    pub(super) fn raw(&self, source: &dyn ConfigSource) -> Option<String> {
        source
            .get(self.env)
            .or_else(|| self.fallback_env.and_then(|fb| source.get(fb)))
    }

    /// Canonical string default (for `Unset::Text`).
    pub(super) fn default_str(&self) -> &'static str {
        match self.unset {
            Unset::Text(text) => text,
            other => panic!("{}: expected text default, found {other:?}", self.key),
        }
    }

    /// Canonical integer default (for `Unset::Number`).
    pub(super) fn default_u64(&self) -> u64 {
        match self.unset {
            Unset::Number(number) => number,
            other => panic!("{}: expected numeric default, found {other:?}", self.key),
        }
    }

    /// Canonical boolean default (for `Unset::Flag`).
    pub(super) fn default_bool(&self) -> bool {
        match self.unset {
            Unset::Flag(flag) => flag,
            other => panic!("{}: expected boolean default, found {other:?}", self.key),
        }
    }

    /// Reads text, falling back to this setting's default.
    pub(super) fn read_text(&self, source: &dyn ConfigSource) -> String {
        self.raw(source)
            .unwrap_or_else(|| self.default_str().to_owned())
    }

    /// Reads trimmed non-empty optional text (`None` when unset or blank).
    pub(super) fn read_optional_trimmed(&self, source: &dyn ConfigSource) -> Option<String> {
        self.raw(source)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// Reads optional raw text (`None` when unset or whitespace-only).
    pub(super) fn read_optional_non_blank(&self, source: &dyn ConfigSource) -> Option<String> {
        self.raw(source).filter(|value| !value.trim().is_empty())
    }

    pub(super) fn read_bool(&self, source: &dyn ConfigSource) -> Result<bool> {
        env_values::parse_bool(source, self.env, self.default_bool())
    }

    pub(super) fn read_u64(&self, source: &dyn ConfigSource) -> Result<u64> {
        env_values::parse_u64(source, self.env, self.default_u64())
    }

    pub(super) fn read_usize(&self, source: &dyn ConfigSource) -> Result<usize> {
        env_values::parse_usize(source, self.env, self.default_u64() as usize)
    }

    /// Reads a trimmed `usize`, using this setting's default when unset.
    pub(super) fn read_usize_trimmed(&self, source: &dyn ConfigSource) -> Result<usize> {
        match self.raw(source) {
            Some(text) => text
                .trim()
                .parse()
                .with_context(|| format!("failed to parse {}", self.env)),
            None => Ok(self.default_u64() as usize),
        }
    }

    /// Reads a `usize` and enforces this setting's `bounds`.
    pub(super) fn read_bounded_usize(&self, source: &dyn ConfigSource) -> Result<usize> {
        let value = self.read_usize(source)?;
        if let Some(min) = self.bounds.min
            && (value as u64) < min
        {
            bail!("{} must be at least {min}", self.env);
        }
        if let Some(max) = self.bounds.max
            && (value as u64) > max
        {
            bail!("{} must be at most {max}", self.env);
        }
        Ok(value)
    }

    /// Reads a `u64` and enforces this setting's `bounds`.
    pub(super) fn read_bounded_u64(&self, source: &dyn ConfigSource) -> Result<u64> {
        let value = self.read_u64(source)?;
        if let Some(min) = self.bounds.min
            && value < min
        {
            bail!("{} must be at least {min}", self.env);
        }
        if let Some(max) = self.bounds.max
            && value > max
        {
            bail!("{} must be at most {max}", self.env);
        }
        Ok(value)
    }

    /// Reads a byte size (`Amount(Bytes)`), using this setting's default when unset.
    pub(super) fn read_bytes(&self, source: &dyn ConfigSource) -> Result<usize> {
        let default = match self.unset {
            Unset::Bytes(bytes) => bytes as usize,
            Unset::Text(text) => units::parse_size(text)? as usize,
            other => panic!("{}: invalid bytes default {other:?}", self.key),
        };
        env_values::parse_bytes(source, self.env, default)
    }

    /// Reads a `u64` byte size (`Amount(Bytes)`), using this setting's default when unset.
    pub(super) fn read_bytes_u64(&self, source: &dyn ConfigSource) -> Result<u64> {
        match self.raw(source) {
            Some(text) => {
                units::parse_size(&text).with_context(|| format!("failed to parse {}", self.env))
            }
            None => match self.unset {
                Unset::Bytes(bytes) => Ok(bytes),
                Unset::Text(text) => units::parse_size(text),
                other => panic!("{}: invalid bytes default {other:?}", self.key),
            },
        }
    }

    /// Reads a duration in milliseconds (`Amount(Duration)`), using this setting's default.
    pub(super) fn read_duration_ms(&self, source: &dyn ConfigSource) -> Result<u64> {
        let default = match self.unset {
            Unset::DurationMs(ms) => ms,
            Unset::Text(text) => units::parse_duration_ms(text)?,
            other => panic!("{}: invalid duration default {other:?}", self.key),
        };
        env_values::parse_millis(source, self.env, default)
    }

    /// Reads a duration budget (`Limit(Some(Duration))`), where `0` or `unlimited` is `None`.
    pub(super) fn read_duration_limit(
        &self,
        source: &dyn ConfigSource,
    ) -> Result<Option<Duration>> {
        let default_ms = match self.unset {
            Unset::Unlimited => None,
            Unset::DurationMs(0) => None,
            Unset::DurationMs(ms) => Some(ms),
            Unset::Number(0) => None,
            Unset::Number(ms) => Some(ms),
            other => panic!("{}: invalid duration limit default {other:?}", self.key),
        };
        Ok(
            env_values::parse_limit(source, self.env, default_ms, units::parse_duration_ms)?
                .map(Duration::from_millis),
        )
    }

    /// Reads a byte budget (`Limit(Some(Bytes))`), where `0` or `unlimited` is `None`.
    pub(super) fn read_bytes_limit(&self, source: &dyn ConfigSource) -> Result<Option<usize>> {
        let default = match self.unset {
            Unset::Unlimited => None,
            Unset::Bytes(0) => None,
            Unset::Bytes(n) => Some(n as usize),
            Unset::Number(0) => None,
            Unset::Number(n) => Some(n as usize),
            other => panic!("{}: invalid bytes limit default {other:?}", self.key),
        };
        env_values::parse_limit(source, self.env, default, |text| {
            units::parse_size(text).map(|b| b as usize)
        })
    }

    /// Reads a count budget (`Limit(None)`), where `0` or `unlimited` is `None`.
    pub(super) fn read_usize_limit(&self, source: &dyn ConfigSource) -> Result<Option<usize>> {
        let default = match self.unset {
            Unset::Unlimited => None,
            Unset::Number(0) => None,
            Unset::Number(n) => Some(n as usize),
            other => panic!("{}: invalid count limit default {other:?}", self.key),
        };
        env_values::parse_limit(source, self.env, default, |text| Ok(text.parse()?))
    }

    /// Reads a `u64` count budget (`Limit(None)`), where `0` or `unlimited` is `None`.
    pub(super) fn read_u64_limit(&self, source: &dyn ConfigSource) -> Result<Option<u64>> {
        let default = match self.unset {
            Unset::Unlimited => None,
            Unset::Number(0) => None,
            Unset::Number(n) => Some(n),
            other => panic!("{}: invalid u64 count limit default {other:?}", self.key),
        };
        env_values::parse_limit(source, self.env, default, |text| Ok(text.parse()?))
    }

    /// Reads a memory size or share (`Amount(BytesOrShare)`), using this setting's default.
    pub(super) fn read_memory_limit(
        &self,
        source: &dyn ConfigSource,
        machine: nrese_store::memory::Reading,
    ) -> Result<u64> {
        match self.raw(source) {
            Some(text) => units::parse_memory_limit(&text, machine, self.env),
            None => match self.unset {
                Unset::Bytes(bytes) => Ok(bytes),
                Unset::Text(text) => units::parse_memory_limit(text, machine, self.env),
                other => panic!("{}: invalid memory limit default {other:?}", self.key),
            },
        }
    }

    /// Reads a memory limit (`Limit(Some(BytesOrShare))`), where `0` or `unlimited` is `None`.
    pub(super) fn read_memory_limit_opt(
        &self,
        source: &dyn ConfigSource,
        machine: nrese_store::memory::Reading,
    ) -> Result<Option<u64>> {
        let default = match self.unset {
            Unset::Unlimited => None,
            Unset::Bytes(0) => None,
            Unset::Bytes(bytes) => Some(bytes),
            Unset::Text(text) => Some(units::parse_memory_limit(text, machine, self.env)?),
            other => panic!("{}: invalid memory limit default {other:?}", self.key),
        };
        env_values::parse_limit(source, self.env, default, |text| {
            units::parse_memory_limit(text, machine, self.env)
        })
    }

    /// Formats the uniform error for an unsupported choice value (already trimmed and lower-cased).
    pub(super) fn unsupported_choice(&self, value: &str) -> anyhow::Error {
        let Choice(choices) = self.kind else {
            panic!("{}: unsupported_choice called on non-choice kind", self.key);
        };
        anyhow::anyhow!(
            "unsupported value '{value}' in {} (expected {})",
            self.env,
            format_expected_choices(choices)
        )
    }

    /// Reads a trimmed, case-insensitive choice matching this setting's `Kind::Choice` slice 1-to-1.
    pub(super) fn read_choice<T: Copy>(
        &self,
        source: &dyn ConfigSource,
        variants: &[T],
    ) -> Result<T> {
        self.read_choice_with_aliases(source, variants, &[])
    }

    /// Reads a trimmed, case-insensitive choice matching `Kind::Choice` or accepted legacy aliases.
    pub(super) fn read_choice_with_aliases<T: Copy>(
        &self,
        source: &dyn ConfigSource,
        variants: &[T],
        aliases: &[(&str, T)],
    ) -> Result<T> {
        let Choice(choices) = self.kind else {
            panic!("{}: read_choice called on non-choice kind", self.key);
        };
        assert_eq!(
            choices.len(),
            variants.len(),
            "{}: choice variant count mismatch",
            self.key
        );
        let value = match self.raw(source) {
            Some(raw) => raw.trim().to_ascii_lowercase(),
            None => self.default_str().to_ascii_lowercase(),
        };
        if let Some(index) = choices.iter().position(|choice| *choice == value) {
            return Ok(variants[index]);
        }
        if let Some(&(_, mapped)) = aliases.iter().find(|&&(alias, _)| alias == value) {
            return Ok(mapped);
        }
        Err(self.unsupported_choice(&value))
    }

    /// Reads a delimited list (`Kind::List`), trimming entries and dropping blanks.
    pub(super) fn read_list(&self, source: &dyn ConfigSource) -> Vec<String> {
        let List { delimiter } = self.kind else {
            panic!("{}: read_list called on non-list kind", self.key);
        };
        self.raw(source)
            .map(|list| {
                list.split(delimiter)
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }
}

use Kind::{Amount, Bool, Choice, Integer, Limit, List, Text};
use Unit::{Bytes, BytesOrShare, Duration as DurationUnit};

/// Why an optional credential has no default.
const OPTIONAL_CREDENTIAL: Unset = Unset::Optional("a credential: only the operator has it");
/// Why a mode-required credential has no default.
const REQUIRED_CREDENTIAL: Unset = Unset::Required("a credential: only the operator has it");
/// Why a mode-required address (an identity provider or a primary) has no default.
const REQUIRED_ADDRESS: Unset = Unset::Required("an address only the operator knows");
/// Why an optional file has no default.
const OPTIONAL_FILE: Unset = Unset::Optional("an optional file: nothing is read unless it is set");
/// Why a token's optional claim has no default.
const UNCHECKED_CLAIM: Unset = Unset::Optional("unset, the claim isn't checked");
/// Why a list of who may read has no default.
const NO_READERS: Unset = Unset::Optional("unset, the list is empty: no one is granted by it");
/// The loopback addresses, the proxies trusted unless others are listed.
const LOOPBACK: Unset = Unset::Text("127.0.0.0/8,::1");

// Group 1: [server], [replication], [federation] — defined once as named Settings.

pub(super) const BIND_ADDR: Setting = setting(
    "server.bind_address",
    "NRESE_BIND_ADDR",
    Text,
    Unset::Text("127.0.0.1:8080"),
    "The address and port the server listens on.",
)
.with_older(&["server.bind_addr"]);

pub(super) const DEPLOYMENT_POSTURE: Setting = setting(
    "server.deployment_posture",
    "NRESE_DEPLOYMENT_POSTURE",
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
);

pub(super) const PUBLIC_URL: Setting = setting(
    "server.public_url",
    "NRESE_PUBLIC_URL",
    Text,
    Unset::Optional("unset, use the request host and forwarded headers"),
    "Externally reachable server URL, including a reverse proxy path prefix.",
);

pub(super) const FEDERATION_ALLOW: Setting = setting(
    "federation.allow",
    "NRESE_FEDERATION_ALLOW",
    List { delimiter: "," },
    Unset::Optional("unset, the list is empty: SERVICE calls no endpoint"),
    "The endpoints SERVICE may call (IRIs or prefixes, * for any).",
);

pub(super) const REPLICATION_MODE: Setting = setting(
    "replication.mode",
    "NRESE_REPLICATION_MODE",
    Choice(&["off", "primary", "replica"]),
    Unset::Text("off"),
    "Read replicas (docs/ops/replication.md): a primary ships its log to replicas, \
     which apply it and answer queries. Both need an on-disk store.",
);

pub(super) const REPLICATION_PRIMARY: Setting = setting(
    "replication.primary",
    "NRESE_REPLICATION_PRIMARY",
    Text,
    REQUIRED_ADDRESS,
    "A replica's primary: its base URL (https://primary.example:8080).",
);

pub(super) const REPLICATION_TOKEN: Setting = setting(
    "replication.token",
    "NRESE_REPLICATION_TOKEN",
    Text,
    OPTIONAL_CREDENTIAL,
    "The bearer token a replica presents to its primary (an administrator's).",
)
.with_secret();

pub(super) const REPLICATION_POLL_MS: Setting = setting(
    "replication.poll",
    "NRESE_REPLICATION_POLL_MS",
    Amount(DurationUnit),
    Unset::DurationMs(crate::replication::DEFAULT_POLL_MS),
    "How long a replica waits before asking again once caught up.",
);

pub(super) const REPLICATION_BATCH_BYTES: Setting = setting(
    "replication.batch_bytes",
    "NRESE_REPLICATION_BATCH_BYTES",
    Amount(Bytes),
    Unset::Bytes(crate::replication::DEFAULT_BATCH_BYTES as u64),
    "About how much log a replica asks for at once.",
);

pub(super) const REPLICATION_ROUND_TIMEOUT_MS: Setting = setting(
    "replication.round_timeout",
    "NRESE_REPLICATION_ROUND_TIMEOUT_MS",
    Limit(Some(DurationUnit)),
    Unset::DurationMs(crate::replication::DEFAULT_ROUND_TIMEOUT_SECS * 1_000),
    "The longest one round of following the primary's log may take, its answer whole \
     (0 or unlimited: no total limit, the 30 s limits between pieces stay).",
);

pub(super) const REPLICATION_IMAGE_TIMEOUT_MS: Setting = setting(
    "replication.image_timeout",
    "NRESE_REPLICATION_IMAGE_TIMEOUT_MS",
    Limit(Some(DurationUnit)),
    Unset::DurationMs(crate::replication::DEFAULT_IMAGE_TIMEOUT_SECS * 1_000),
    "The longest a replica waits for its primary to prepare an image, until the answer \
     begins (0 or unlimited: no limit); the image then streams as long as its pieces \
     come.",
);

pub(super) const FEDERATION_TIMEOUT_MS: Setting = setting(
    "federation.timeout",
    "NRESE_FEDERATION_TIMEOUT_MS",
    Amount(DurationUnit),
    Unset::DurationMs(nrese_store::config::DEFAULT_FEDERATION_TIMEOUT_MS),
    "Per request to an endpoint.",
);

pub(super) const FEDERATION_MAX_ROWS: Setting = setting(
    "federation.max_rows",
    "NRESE_FEDERATION_MAX_ROWS",
    Integer,
    Unset::Number(nrese_store::config::DEFAULT_FEDERATION_MAX_ROWS as u64),
    "Rows one request may return.",
);

// Group 2: [store], [rdf], [gates], [shacl], [reasoner], [dl] — defined once as named Settings.

pub(super) const STORE_MODE: Setting = setting(
    "store.mode",
    "NRESE_STORE_MODE",
    Choice(&["in-memory", "on-disk"]),
    Unset::Text("in-memory"),
    "Where the store keeps its data.",
);

pub(super) const DATA_DIR: Setting = setting(
    "store.data_dir",
    "NRESE_DATA_DIR",
    Text,
    Unset::Text(nrese_store::config::DEFAULT_DATA_DIR),
    "The data directory of an on-disk store.",
);

pub(super) const DEFAULT_GRAPH: Setting = setting(
    "store.default_graph",
    "NRESE_DEFAULT_GRAPH",
    Choice(&["default", "union"]),
    Unset::Text("default"),
    "What a query that names no dataset reads: the default graph, or the union of all \
     graphs.",
);

pub(super) const GEOSPARQL_RELATIONS: Setting = setting(
    "store.geosparql_relations",
    "NRESE_GEOSPARQL_RELATIONS",
    Choice(&["computed", "stated"]),
    Unset::Text("computed"),
    "What GeoSPARQL relations in triple patterns match: those stated and those computed \
     from the geometries (the query-rewrite extension), or the stated ones only.",
);

pub(super) const SEARCH_SCOPE: Setting = setting(
    "store.search_scope",
    "NRESE_SEARCH_SCOPE",
    Choice(&["global", "reader"]),
    Unset::Text("global"),
    "What full-text relevance, IRI search and vector selection are computed over: the \
     dictionary's whole indexes (global, the fastest), or what the reader's snapshot and \
     graphs show alone (reader).",
)
.scope(Scope::Repo);

pub(super) const READER_CORPUS_BYTES: Setting = setting(
    "store.reader_corpus_bytes",
    "NRESE_READER_CORPUS_BYTES",
    Amount(Bytes),
    Unset::Bytes(nrese_store::DEFAULT_READER_CORPUS_BYTES as u64),
    "What the corpora a reader search scope keeps, and their lineage, may take within the \
     queries' memory; the least recently used go first (a 1M-document corpus takes about \
     250KB). A repository may set its own.",
)
.scope(Scope::Repo);

pub(super) const READER_WALK_SLICE: Setting = setting(
    "store.reader_walk_slice",
    "NRESE_READER_WALK_SLICE",
    Integer,
    Unset::Number(nrese_store::CorpusTuning::DEFAULT.walk_slice_words as u64),
    "Words of bits (64 terms each) one slice of a reader corpus walk covers at most; each \
     slice also holds 16 bytes a term.",
)
.min(nrese_store::CorpusTuning::MIN_WALK_SLICE_WORDS as u64);

pub(super) const READER_DOCUMENTS_PER_PROBE: Setting = setting(
    "store.reader_documents_per_probe",
    "NRESE_READER_DOCUMENTS_PER_PROBE",
    Integer,
    Unset::Number(nrese_store::CorpusTuning::DEFAULT.documents_per_probe),
    "Documents a reader corpus walk visits for the work of one probe: after commits, a \
     kept corpus is derived while the terms touched since are at most its documents over \
     this, else walked again (measured in work; at least 1). A latency-first store with \
     one tenant may raise it.",
)
.min(nrese_store::CorpusTuning::MIN_DOCUMENTS_PER_PROBE);

pub(super) const IMPORT_DIR: Setting = setting(
    "store.import_directory",
    "NRESE_IMPORT_DIR",
    Text,
    Unset::Optional("a directory only the operator chooses: unset, no server-side imports"),
    "The directory administrators import files from by name; without it there are no \
     server-side imports.",
);

pub(super) const VERIFY_ON_OPEN: Setting = setting(
    "store.verify_on_open",
    "NRESE_VERIFY_ON_OPEN",
    Bool,
    Unset::Flag(false),
    "Check the whole newest checkpoint when opening.",
);

pub(super) const MAP_CHECKPOINTS: Setting = setting(
    "store.map_checkpoints",
    "NRESE_MAP_CHECKPOINTS",
    Bool,
    Unset::Flag(true),
    "Serve checkpointed data from the mapped file and free its copies in memory.",
);

pub(super) const CHECKPOINT_AFTER_WAL_BYTES: Setting = setting(
    "store.checkpoint_after_wal",
    "NRESE_CHECKPOINT_AFTER_WAL_BYTES",
    Amount(Bytes),
    Unset::Bytes(nrese_store::config::DEFAULT_CHECKPOINT_AFTER_WAL_BYTES),
    "Write a checkpoint in the background once the write-ahead log has grown by this \
     much since the last.",
);

pub(super) const WAL_ARCHIVE: Setting = setting(
    "store.wal_archive",
    "NRESE_WAL_ARCHIVE",
    Bool,
    Unset::Flag(false),
    "Keep the WAL segments checkpoints cover, for point-in-time restores.",
);

pub(super) const WAL_DAMAGE: Setting = setting(
    "store.wal_damage",
    "NRESE_WAL_DAMAGE",
    Choice(&["refuse", "keep-prefix"]),
    Unset::Text("refuse"),
    "Damage in the newest WAL segment that a crash mid-append doesn't leave: refuse to \
     open, or open with the log up to it, the rest copied to wal-cut/.",
);

pub(super) const INDEX_ENCODING: Setting = setting(
    "store.index_encoding",
    "NRESE_INDEX_ENCODING",
    Choice(&["fast", "compact"]),
    Unset::Text("fast"),
    "How index blocks are encoded when they are built.",
)
.scope(Scope::Process);

pub(super) const VOCABULARY: Setting = setting(
    "store.vocabulary",
    "NRESE_VOCABULARY",
    Choice(&["plain", "fsst"]),
    Unset::Text("plain"),
    "How checkpoints store the dictionary's keys.",
)
.scope(Scope::Process);

pub(super) const INVALID_STATEMENTS: Setting = setting(
    "store.invalid_statements",
    "NRESE_INVALID_STATEMENTS",
    Choice(&["quarantine", "strict"]),
    Unset::Text("quarantine"),
    "What a bulk load does with a statement it can't read: quarantine it and load the \
     rest, or stop.",
);

pub(super) const ONTOLOGY_PATH: Setting = setting(
    "store.ontology_path",
    "NRESE_ONTOLOGY_PATH",
    Text,
    OPTIONAL_FILE,
    "A file loaded at startup; a missing file is a startup error.",
);

pub(super) const GATES_UNDECIDED: Setting = setting(
    "gates.undecided",
    "NRESE_GATES_UNDECIDED",
    Choice(&["mark", "refuse"]),
    Unset::Text("mark"),
    "What to do when the store's consistency cannot be decided.",
);

pub(super) const SHACL_SHAPES_GRAPH: Setting = setting(
    "shacl.shapes_graph",
    "NRESE_SHACL_SHAPES_GRAPH",
    Text,
    Unset::Text(nrese_store::DEFAULT_SHAPES_GRAPH),
    "The graph of the shapes validation uses (an IRI).",
);

pub(super) const SHACL_GATE: Setting = setting(
    "shacl.gate",
    "NRESE_SHACL_GATE",
    Choice(&["off", "report", "enforce"]),
    Unset::Text("off"),
    "SHACL as a commit gate: report what commits introduce, or reject them.",
);

pub(super) const SHACL_GATE_SEVERITY: Setting = setting(
    "shacl.gate_severity",
    "NRESE_SHACL_GATE_SEVERITY",
    Choice(&["violation", "warning", "info"]),
    Unset::Text("violation"),
    "The least severity an enforcing gate rejects.",
);

pub(super) const SHACL_REJECT_RESULTS: Setting = setting(
    "shacl.reject_results",
    "NRESE_SHACL_REJECT_RESULTS",
    Limit(None),
    Unset::Number(nrese_store::config::DEFAULT_SHACL_REJECT_RESULTS as u64),
    "The count limit for each list in a SHACL refusal (0 or unlimited: no count limit). The write's memory budget also applies.",
);

pub(super) const REASONING_MODE: Setting = setting(
    "reasoner.mode",
    "NRESE_REASONING_MODE",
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
)
.scope(Scope::Repo);

pub(super) const REASONING_RULES: Setting = setting(
    "reasoner.rules",
    "NRESE_REASONING_RULES",
    Text,
    OPTIONAL_FILE,
    "A Notation3 (.n3) or GraphDB (.pie) file of user rules: the whole program in the \
     custom mode, added to the ruleset otherwise.",
)
.scope(Scope::Repo);

pub(super) const REASONING_EQUALITY: Setting = setting(
    "reasoner.equality",
    "NRESE_REASONING_EQUALITY",
    Choice(&["representatives", "compact", "replicate"]),
    Unset::Text("representatives"),
    "How owl:sameAs is reasoned with and stored.",
);

pub(super) const REASONING_EQUALITY_ANSWERS: Setting = setting(
    "reasoner.equality_answers",
    "NRESE_REASONING_EQUALITY_ANSWERS",
    Choice(&["strict", "canonical"]),
    Unset::Text("strict"),
    "With equality = compact: answer with every identity of an owl:sameAs class \
     (strict), or with its representative only (canonical, for analytics).",
);

pub(super) const REASONING_EQUALITY_EXPANSION: Setting = setting(
    "reasoner.equality_expansion",
    "NRESE_REASONING_EQUALITY_EXPANSION",
    Choice(&["late", "early"]),
    Unset::Text("late"),
    "With equality = compact: expand owl:sameAs classes after the joins where the \
     answer can't tell (late) or at every read (early). The same answers.",
);

pub(super) const REASONING_UNNAMED_CLASSES: Setting = setting(
    "reasoner.unnamed_classes",
    "NRESE_REASONING_UNNAMED_CLASSES",
    Choice(&["derive", "skip"]),
    Unset::Text("derive"),
    "Whether memberships in unnamed union classes that nothing consumes are derived.",
);

pub(super) const REASONING_QL_REWRITING: Setting = setting(
    "reasoner.ql_rewriting",
    "NRESE_REASONING_QL_REWRITING",
    Choice(&["auto", "on", "off"]),
    Unset::Text("auto"),
    "OWL 2 QL answers through existentials by tree-witness rewriting of queries: auto \
     under owl2-ql, on under owl2-ql and owl2-rl, or off.",
)
.scope(Scope::Repo);

pub(super) const QL_CONSISTENCY: Setting = setting(
    "reasoner.ql_consistency",
    "NRESE_QL_CONSISTENCY",
    Choice(&["off", "on"]),
    Unset::Text("off"),
    "Run the OWL 2 QL consistency assessment on a primary. Fixed at open.",
);

pub(super) const MAX_TRIPLE_TERM_DEPTH: Setting = setting(
    "rdf.max_triple_term_depth",
    "NRESE_MAX_TRIPLE_TERM_DEPTH",
    Integer,
    Unset::Number(nrese_rdf::MAX_TRIPLE_TERM_DEPTH as u64),
    "How deep triple terms may nest in what the store is asked to write; deeper is refused. \
     It may only lower the ceiling, 128.",
)
.max(nrese_rdf::MAX_TRIPLE_TERM_DEPTH as u64);

pub(super) const QL_HUB_DEGREE: Setting = setting(
    "reasoner.ql_hub_degree",
    "NRESE_QL_HUB_DEGREE",
    Integer,
    Unset::Number(nrese_store::config::DEFAULT_QL_HUB_DEGREE as u64),
    "Incident statements above which OWL 2 QL keeps a source record (at least 2).",
)
.min(nrese_store::config::MIN_QL_HUB_DEGREE as u64);

pub(super) const REASONING_SUPPORT_SETS: Setting = setting(
    "reasoner.support_sets",
    "NRESE_REASONING_SUPPORT_SETS",
    Integer,
    Unset::Number(nrese_store::config::DEFAULT_SUPPORT_SETS as u64),
    "Support graph sets kept per inferred statement for inferred = \"supported\" in the \
     access policy (at least 1): a bound on memory and work; a reader past it is decided \
     by the closure of its graphs, with the same answers.",
)
.min(nrese_store::config::MIN_SUPPORT_SETS as u64);

pub(super) const DL_ANSWERS: Setting = setting(
    "dl.answers",
    "NRESE_DL_ANSWERS",
    Choice(&["certain-where-complete", "sound", "exact"]),
    Unset::Text("certain-where-complete"),
    "Under owl2-dl, which answers a query returns: the certain ones where they can be \
     proven complete and the sound ones otherwise, the sound lower bound alone, or \
     certain answers or an error.",
);

pub(super) const DL_CONSISTENCY: Setting = setting(
    "dl.consistency",
    "NRESE_DL_CONSISTENCY",
    Choice(&["inline", "off"]),
    Unset::Text("inline"),
    "Under owl2-dl, whether each commit is checked for consistency and rejected if it \
     makes the data inconsistent (inline) or not checked (off).",
);

pub(super) const DL_OUTSIDE_PROFILE: Setting = setting(
    "dl.outside_profile",
    "NRESE_DL_OUTSIDE_PROFILE",
    Choice(&["proven", "dl-part"]),
    Unset::Text("proven"),
    "Under owl2-dl, what a classification answers on an input outside OWL 2 DL: where a \
     procedure proven sound for the input applies, its answer, marked as outside the \
     profile (proven, the default); or the DL engines' answer on the part they read, \
     marked incomplete (dl-part). A repository's outside_profile overrides it.",
)
.scope(Scope::Repo);

pub(super) const DL_TIMEOUT_MS: Setting = setting(
    "dl.timeout",
    "NRESE_DL_TIMEOUT_MS",
    Limit(Some(DurationUnit)),
    Unset::DurationMs(nrese_store::dl::config::DEFAULT_DL_TIMEOUT_SECS * 1_000),
    "Under owl2-dl, the time one DL task may take: a commit's consistency check, a \
     query's exact services, a classification (0 or unlimited: none).",
);

pub(super) const DL_MEMORY: Setting = setting(
    "dl.memory",
    "NRESE_DL_MEMORY",
    Limit(Some(Bytes)),
    Unset::Unlimited,
    "Under owl2-dl, what one engine run may hold of its own, checked at work \
     boundaries (0 or unlimited: none, and a request's runs draw from its memory \
     envelope, budgets.query_memory).",
);

pub(super) const DL_MAX_CANDIDATES: Setting = setting(
    "dl.max_candidates",
    "NRESE_DL_MAX_CANDIDATES",
    Limit(None),
    Unset::Number(nrese_store::dl::config::DEFAULT_DL_MAX_CANDIDATES as u64),
    "Under owl2-dl, the candidate answers a query checks with the exact services at \
     most; the rest are reported unresolved (0 or unlimited: none).",
);

pub(super) const DL_MODEL_LABELS: Setting = setting(
    "dl.model_labels",
    "NRESE_DL_MODEL_LABELS",
    Bool,
    Unset::Flag(nrese_store::dl::config::DEFAULT_DL_MODEL_LABELS),
    "Under owl2-dl, an exact read first refutes its candidates by one model of the \
     premise, before the candidate limit; off, each candidate goes to its own test.",
);

pub(super) const DL_THREADS: Setting = setting(
    "dl.threads",
    "NRESE_DL_THREADS",
    Integer,
    Unset::Number(nrese_store::dl::config::DEFAULT_DL_THREADS as u64),
    "Under owl2-dl, the workers of a classification (0: every core).",
);

pub(super) const DL_MAX_NODES: Setting = setting(
    "dl.max_nodes",
    "NRESE_DL_MAX_NODES",
    Limit(None),
    Unset::Unlimited,
    "Under owl2-dl, the most nodes one hypertableau run may hold: a deterministic \
     budget for reproducible runs.",
);

pub(super) const DL_MAX_BRANCH_POINTS: Setting = setting(
    "dl.max_branch_points",
    "NRESE_DL_MAX_BRANCH_POINTS",
    Limit(None),
    Unset::Unlimited,
    "Under owl2-dl, the most branch points one hypertableau run may open: a \
     deterministic budget; past it the run decides nothing.",
);

pub(super) const DL_MAX_MERGES: Setting = setting(
    "dl.max_merges",
    "NRESE_DL_MAX_MERGES",
    Limit(None),
    Unset::Unlimited,
    "Under owl2-dl, the most merges one hypertableau run may make: a deterministic \
     budget.",
);

pub(super) const DL_EXPLANATION_TESTS: Setting = setting(
    "dl.explanation_tests",
    "NRESE_DL_EXPLANATION_TESTS",
    Limit(None),
    Unset::Unlimited,
    "Under owl2-dl, the entailment tests one explanation or rejection evidence runs; \
     past them the justification isn't minimal.",
);

pub(super) const DL_LOWER_BOUND_TIMEOUT_MS: Setting = setting(
    "dl.lower_bound_timeout",
    "NRESE_DL_LOWER_BOUND_TIMEOUT_MS",
    Limit(Some(DurationUnit)),
    // Matches `nrese_dl::classify::Options::default().lower_bound_timeout` (pinned by `defaults_tests`).
    Unset::DurationMs(60_000),
    "Under owl2-dl, the time a classification's Horn lower bound may take, at most \
     half of what is left: a route threshold, past it the hypertableau decides \
     (0 or unlimited: only the half).",
);

pub(super) const DL_MAX_JOIN: Setting = setting(
    "dl.max_join",
    "NRESE_DL_MAX_JOIN",
    Limit(None),
    Unset::Number(nrese_store::dl::config::DEFAULT_DL_MAX_JOIN as u64),
    "Under owl2-dl, the most conclusions one join of the context core may produce: a \
     route threshold, past it the hypertableau decides.",
);

pub(super) const DL_MAX_JOIN_STEPS: Setting = setting(
    "dl.max_join_steps",
    "NRESE_DL_MAX_JOIN_STEPS",
    Limit(None),
    Unset::Number(nrese_store::dl::config::DEFAULT_DL_MAX_JOIN_STEPS as u64),
    "Under owl2-dl, the most steps one Pred join of the context core may take: a \
     route threshold, past it the hypertableau decides.",
);

// Group 3: [budgets], [policy], [auth], [ai] — defined once as named Settings.

pub(super) const MAX_QUERY_MEMORY_BYTES: Setting = setting(
    "budgets.query_memory",
    "NRESE_MAX_QUERY_MEMORY_BYTES",
    Amount(BytesOrShare),
    Unset::Bytes(crate::policy::DEFAULT_QUERY_MEMORY_BYTES as u64),
    "One query's memory envelope: its intermediate and retained results and, under \
     owl2-dl, its DL work; 0 is unlimited.",
)
.with_older(&["policy.limits.max_query_memory_bytes"]);

pub(super) const MAX_TOTAL_QUERY_MEMORY_BYTES: Setting = setting(
    "budgets.total_query_memory",
    "NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES",
    Amount(BytesOrShare),
    Unset::Text("50%"),
    "Every running request's envelope across the catalog: queries, updates, DL \
     entailment checks and explanations; 0 is unlimited.",
);

pub(super) const PROCESS_MEMORY_BYTES: Setting = setting(
    "budgets.process_memory",
    "NRESE_PROCESS_MEMORY_BYTES",
    Amount(BytesOrShare),
    Unset::Text("75%"),
    "The memory the server may hold before a materialisation or a commit's reasoning \
     stops with an error instead of taking the machine; 0 is unlimited.",
);

pub(super) const HUGE_PAGES: Setting = setting(
    "budgets.huge_pages",
    "NRESE_HUGE_PAGES",
    Choice(&["off", "on", "bulk"]),
    Unset::Text("on"),
    "Transparent huge pages for the server's memory (Linux): on is faster over large \
     heaps, off holds less memory while serving, bulk has them only while a bulk load \
     or a materialisation runs.",
)
.scope(Scope::Process);

pub(super) const REASONING_RELEASE: Setting = setting(
    "budgets.reasoning_release",
    "NRESE_REASONING_RELEASE",
    Choice(&["off", "on"]),
    Unset::Text("off"),
    "Memory given back between a materialisation's rounds: on lowers and steadies its \
     peak (LUBM 100 by 14 %) for more reasoning time (5.6 %).",
)
.scope(Scope::Process);

pub(super) const BULK_LOAD_MEMORY: Setting = setting(
    "budgets.bulk_load_memory",
    "NRESE_BULK_LOAD_MEMORY",
    Amount(BytesOrShare),
    Unset::Text("25%"),
    "The quads of a bulk load before they are sorted in chunks and spilled; 0 is \
     unlimited.",
);

pub(super) const COMPACTION_MEMORY: Setting = setting(
    "budgets.compaction_memory",
    "NRESE_COMPACTION_MEMORY",
    Limit(Some(BytesOrShare)),
    Unset::Unlimited,
    "What a merge of index runs may hold beside the run it builds, by a conservative \
     planning bound; below its floor a merge builds one order at a time (0 or \
     unlimited: none).",
);

pub(super) const QUERY_TIMEOUT_MS: Setting = setting(
    "budgets.query_timeout",
    "NRESE_QUERY_TIMEOUT_MS",
    Amount(DurationUnit),
    Unset::DurationMs(crate::policy::DEFAULT_QUERY_TIMEOUT_MS),
    "A query, until its last result is sent.",
)
.with_older(&["policy.timeouts.query_ms"])
.scope(Scope::Repo);

pub(super) const UPDATE_TIMEOUT_MS: Setting = setting(
    "budgets.update_timeout",
    "NRESE_UPDATE_TIMEOUT_MS",
    Amount(DurationUnit),
    Unset::DurationMs(crate::policy::DEFAULT_UPDATE_TIMEOUT_MS),
    "A SPARQL update, reasoning included.",
)
.with_older(&["policy.timeouts.update_ms"]);

pub(super) const GRAPH_READ_TIMEOUT_MS: Setting = setting(
    "budgets.graph_read_timeout",
    "NRESE_GRAPH_READ_TIMEOUT_MS",
    Amount(DurationUnit),
    Unset::DurationMs(crate::policy::DEFAULT_GRAPH_READ_TIMEOUT_MS),
    "A Graph Store or statements read.",
)
.with_older(&["policy.timeouts.graph_read_ms"]);

pub(super) const GRAPH_WRITE_TIMEOUT_MS: Setting = setting(
    "budgets.graph_write_timeout",
    "NRESE_GRAPH_WRITE_TIMEOUT_MS",
    Amount(DurationUnit),
    Unset::DurationMs(crate::policy::DEFAULT_GRAPH_WRITE_TIMEOUT_MS),
    "A Graph Store write.",
)
.with_older(&["policy.timeouts.graph_write_ms"]);

pub(super) const MAX_QUERY_BYTES: Setting = setting(
    "budgets.query_text",
    "NRESE_MAX_QUERY_BYTES",
    Amount(Bytes),
    Unset::Bytes(crate::policy::DEFAULT_MAX_QUERY_BYTES as u64),
    "The text of a query.",
)
.with_older(&["policy.limits.max_query_bytes"]);

pub(super) const MAX_UPDATE_BYTES: Setting = setting(
    "budgets.update_size",
    "NRESE_MAX_UPDATE_BYTES",
    Amount(Bytes),
    Unset::Bytes(crate::policy::DEFAULT_MAX_UPDATE_BYTES as u64),
    "A SPARQL update request.",
)
.with_older(&["policy.limits.max_update_bytes"]);

pub(super) const MAX_RDF_UPLOAD_BYTES: Setting = setting(
    "budgets.upload_size",
    "NRESE_MAX_RDF_UPLOAD_BYTES",
    Amount(Bytes),
    Unset::Bytes(crate::policy::DEFAULT_MAX_RDF_UPLOAD_BYTES as u64),
    "An RDF payload.",
)
.with_older(&["policy.limits.max_rdf_upload_bytes"]);

pub(super) const QUERY_CACHE_BYTES: Setting = setting(
    "budgets.result_cache",
    "NRESE_QUERY_CACHE_BYTES",
    Amount(BytesOrShare),
    Unset::Computed,
    "Results of query parts (id columns) kept for repeated queries and shared \
     sub-patterns; 0 switches the cache off. Unset: 2% of the process's memory, kept \
     between 64MiB and 8GiB (64MiB where the memory can't be read); a share set \
     explicitly is taken as written, without those bounds.",
)
.with_older(&["store.query_cache_bytes"]);

pub(super) const PINNED_QUERIES: Setting = setting(
    "budgets.result_cache_pins",
    "NRESE_PINNED_QUERIES",
    List { delimiter: ";" },
    Unset::Optional("unset, the list is empty: no query is pinned"),
    "SPARQL query files whose results are pinned in the result cache at startup, each \
     under its file name without the extension.",
);

pub(super) const RATE_LIMIT_WINDOW_SECS: Setting = setting(
    "policy.rate_limits.window_secs",
    "NRESE_RATE_LIMIT_WINDOW_SECS",
    Integer,
    Unset::Number(crate::policy::DEFAULT_RATE_LIMIT_WINDOW_SECS),
    "The rate limits' window in seconds.",
);

pub(super) const READ_REQUESTS_PER_WINDOW: Setting = setting(
    "policy.rate_limits.read_requests_per_window",
    "NRESE_READ_REQUESTS_PER_WINDOW",
    Integer,
    Unset::Number(crate::policy::DEFAULT_RATE_LIMIT_REQUESTS as u64),
    "Read requests per client and window.",
);

pub(super) const WRITE_REQUESTS_PER_WINDOW: Setting = setting(
    "policy.rate_limits.write_requests_per_window",
    "NRESE_WRITE_REQUESTS_PER_WINDOW",
    Integer,
    Unset::Number(crate::policy::DEFAULT_RATE_LIMIT_REQUESTS as u64),
    "Write requests per client and window.",
);

pub(super) const ADMIN_REQUESTS_PER_WINDOW: Setting = setting(
    "policy.rate_limits.admin_requests_per_window",
    "NRESE_ADMIN_REQUESTS_PER_WINDOW",
    Integer,
    Unset::Number(crate::policy::DEFAULT_RATE_LIMIT_REQUESTS as u64),
    "Administrative requests per client and window.",
);

pub(super) const SPARQL_PARSE_ERROR_PROFILE: Setting = setting(
    "policy.sparql_parse_error_profile",
    "NRESE_SPARQL_PARSE_ERROR_PROFILE",
    Choice(&["problem-json", "plain-text", "fuseki-plain-text"]),
    Unset::Text("problem-json"),
    "How SPARQL syntax errors are answered.",
);

pub(super) const ENABLE_OPERATOR_UI: Setting = setting(
    "policy.exposure.operator_ui",
    "NRESE_ENABLE_OPERATOR_UI",
    Bool,
    Unset::Flag(crate::policy::DEFAULT_EXPOSE_OPERATOR_UI),
    "Whether the operator console is served.",
);

pub(super) const ENABLE_METRICS: Setting = setting(
    "policy.exposure.metrics",
    "NRESE_ENABLE_METRICS",
    Bool,
    Unset::Flag(crate::policy::DEFAULT_EXPOSE_METRICS),
    "Whether the Prometheus metrics are served.",
);

pub(super) const AUTH_MODE: Setting = setting(
    "auth.mode",
    "NRESE_AUTH_MODE",
    Choice(&[
        "none",
        "bearer-static",
        "bearer-jwt",
        "mtls",
        "oidc-introspection",
    ]),
    Unset::Text("none"),
    "How requests are authenticated.",
);

pub(super) const ACCESS_POLICY: Setting = setting(
    "auth.access_policy",
    "NRESE_ACCESS_POLICY",
    Text,
    OPTIONAL_FILE,
    "An access policy file, imported into the access state at the first start.",
);

pub(super) const WORKSPACE_BASE: Setting = setting(
    "auth.workspace_base",
    "NRESE_WORKSPACE_BASE",
    Text,
    Unset::Text(crate::policy::DEFAULT_WORKSPACE_BASE),
    "What personal space and workspace graph prefixes start with.",
);

pub(super) const LOCAL_LOGINS: Setting = setting(
    "auth.local_logins",
    "NRESE_AUTH_LOCAL_LOGINS",
    Bool,
    Unset::Flag(crate::policy::DEFAULT_LOCAL_LOGINS),
    "Whether users of the access state log in with passwords.",
);

pub(super) const AUTH_TRUSTED_PROXIES: Setting = setting(
    "auth.trusted_proxies",
    "NRESE_AUTH_TRUSTED_PROXIES",
    List { delimiter: "," },
    LOOPBACK,
    "The proxies (addresses or ranges) whose X-Forwarded-For names the client, for login throttling.",
);

pub(super) const AUTH_READ_TOKEN: Setting = setting(
    "auth.bearer_static.read_token",
    "NRESE_AUTH_READ_TOKEN",
    Text,
    OPTIONAL_CREDENTIAL,
    "The static bearer token that may read.",
)
.with_secret();

pub(super) const AUTH_ADMIN_TOKEN: Setting = setting(
    "auth.bearer_static.admin_token",
    "NRESE_AUTH_ADMIN_TOKEN",
    Text,
    REQUIRED_CREDENTIAL,
    "The static bearer token that may administer.",
)
.with_secret();

pub(super) const AUTH_JWT_SECRET: Setting = setting(
    "auth.bearer_jwt.shared_secret",
    "NRESE_AUTH_JWT_SECRET",
    Text,
    REQUIRED_CREDENTIAL,
    "The HMAC secret JWTs are signed with.",
)
.with_secret();

pub(super) const AUTH_JWT_ISSUER: Setting = setting(
    "auth.bearer_jwt.issuer",
    "NRESE_AUTH_JWT_ISSUER",
    Text,
    UNCHECKED_CLAIM,
    "The issuer JWTs must name.",
);

pub(super) const AUTH_JWT_AUDIENCE: Setting = setting(
    "auth.bearer_jwt.audience",
    "NRESE_AUTH_JWT_AUDIENCE",
    Text,
    UNCHECKED_CLAIM,
    "The audience JWTs must name.",
);

pub(super) const AUTH_JWT_READ_ROLE: Setting = setting(
    "auth.bearer_jwt.read_role",
    "NRESE_AUTH_JWT_READ_ROLE",
    Text,
    Unset::Text(crate::auth::bearer_jwt::DEFAULT_READ_ROLE),
    "The role that may read.",
);

pub(super) const AUTH_JWT_ADMIN_ROLE: Setting = setting(
    "auth.bearer_jwt.admin_role",
    "NRESE_AUTH_JWT_ADMIN_ROLE",
    Text,
    Unset::Text(crate::auth::bearer_jwt::DEFAULT_ADMIN_ROLE),
    "The role that may administer.",
);

pub(super) const AUTH_JWT_LEEWAY_SECS: Setting = setting(
    "auth.bearer_jwt.leeway_seconds",
    "NRESE_AUTH_JWT_LEEWAY_SECS",
    Integer,
    Unset::Number(crate::auth::bearer_jwt::DEFAULT_LEEWAY_SECONDS),
    "Clock leeway for expiry checks, in seconds.",
);

pub(super) const AUTH_MTLS_SUBJECT_HEADER: Setting = setting(
    "auth.mtls.subject_header",
    "NRESE_AUTH_MTLS_SUBJECT_HEADER",
    Text,
    Unset::Text(crate::auth::mtls::DEFAULT_SUBJECT_HEADER),
    "The header the TLS-terminating proxy passes the client certificate's subject in.",
);

pub(super) const AUTH_MTLS_READ_SUBJECTS: Setting = setting(
    "auth.mtls.read_subjects",
    "NRESE_AUTH_MTLS_READ_SUBJECTS",
    List { delimiter: ";" },
    NO_READERS,
    "The subjects that may read.",
);

pub(super) const AUTH_MTLS_ADMIN_SUBJECTS: Setting = setting(
    "auth.mtls.admin_subjects",
    "NRESE_AUTH_MTLS_ADMIN_SUBJECTS",
    List { delimiter: ";" },
    Unset::Required("the mtls mode needs it: only the operator knows its administrators"),
    "The subjects that may administer.",
);

pub(super) const AUTH_MTLS_TRUSTED_PROXIES: Setting = setting(
    "auth.mtls.trusted_proxies",
    "NRESE_AUTH_MTLS_TRUSTED_PROXIES",
    List { delimiter: "," },
    LOOPBACK,
    "The peers (addresses or ranges) that may send the subject header.",
);

pub(super) const AUTH_OIDC_INTROSPECTION_URL: Setting = setting(
    "auth.oidc_introspection.introspection_url",
    "NRESE_AUTH_OIDC_INTROSPECTION_URL",
    Text,
    REQUIRED_ADDRESS,
    "The OAuth 2.0 token introspection endpoint.",
);

pub(super) const AUTH_OIDC_CLIENT_ID: Setting = setting(
    "auth.oidc_introspection.client_id",
    "NRESE_AUTH_OIDC_CLIENT_ID",
    Text,
    Unset::Optional("the identity provider names it; unset, the server introspects without one"),
    "The client id the server introspects as.",
);

pub(super) const AUTH_OIDC_CLIENT_SECRET: Setting = setting(
    "auth.oidc_introspection.client_secret",
    "NRESE_AUTH_OIDC_CLIENT_SECRET",
    Text,
    OPTIONAL_CREDENTIAL,
    "The client secret the server introspects with.",
)
.with_secret();

pub(super) const AUTH_OIDC_READ_ROLE: Setting = setting(
    "auth.oidc_introspection.read_role",
    "NRESE_AUTH_OIDC_READ_ROLE",
    Text,
    Unset::Text(crate::auth::oidc_introspection::DEFAULT_READ_ROLE),
    "The role that may read.",
);

pub(super) const AUTH_OIDC_ADMIN_ROLE: Setting = setting(
    "auth.oidc_introspection.admin_role",
    "NRESE_AUTH_OIDC_ADMIN_ROLE",
    Text,
    Unset::Text(crate::auth::oidc_introspection::DEFAULT_ADMIN_ROLE),
    "The role that may administer.",
);

pub(super) const AUTH_OIDC_TIMEOUT_MS: Setting = setting(
    "auth.oidc_introspection.timeout_ms",
    "NRESE_AUTH_OIDC_TIMEOUT_MS",
    Integer,
    Unset::Number(crate::auth::oidc_introspection::DEFAULT_TIMEOUT_MILLIS),
    "Per introspection request, in milliseconds.",
);

pub(super) const AI_ENABLED: Setting = setting(
    "ai.enabled",
    "NRESE_AI_ENABLED",
    Bool,
    Unset::Flag(crate::ai::config::DEFAULT_ENABLED),
    "Whether AI query suggestions are offered.",
);

pub(super) const AI_PROVIDER: Setting = setting(
    "ai.provider",
    "NRESE_AI_PROVIDER",
    Choice(&["disabled", "gemini", "openrouter"]),
    Unset::Text("disabled"),
    "Who makes the suggestions.",
);

pub(super) const AI_MODEL: Setting = setting(
    "ai.model",
    "NRESE_AI_MODEL",
    Text,
    Unset::Text(crate::ai::config::DEFAULT_MODEL),
    "The provider's model.",
);

pub(super) const AI_TIMEOUT_MS: Setting = setting(
    "ai.timeout_ms",
    "NRESE_AI_TIMEOUT_MS",
    Integer,
    Unset::Number(crate::ai::config::DEFAULT_TIMEOUT_MS),
    "Per suggestion request, in milliseconds.",
);

pub(super) const AI_MAX_SUGGESTIONS: Setting = setting(
    "ai.max_suggestions",
    "NRESE_AI_MAX_SUGGESTIONS",
    Integer,
    Unset::Number(crate::ai::config::DEFAULT_MAX_SUGGESTIONS as u64),
    "Suggestions per request.",
);

pub(super) const AI_SYSTEM_PROMPT: Setting = setting(
    "ai.system_prompt",
    "NRESE_AI_SYSTEM_PROMPT",
    Text,
    Unset::Text(crate::ai::DEFAULT_SYSTEM_PROMPT),
    "The system prompt of suggestion requests.",
);

pub(super) const AI_GOOGLE_API_KEY: Setting = setting(
    "ai.gemini.api_key",
    "NRESE_AI_GOOGLE_API_KEY",
    Text,
    Unset::Required("a credential: unset, the environment's GOOGLE_API_KEY is used"),
    "The Gemini API key.",
)
.with_secret()
.fallback_env("GOOGLE_API_KEY");

pub(super) const AI_GOOGLE_API_BASE: Setting = setting(
    "ai.gemini.api_base",
    "NRESE_AI_GOOGLE_API_BASE",
    Text,
    Unset::Text(crate::ai::config::DEFAULT_GEMINI_API_BASE),
    "The Gemini API's base URL.",
);

pub(super) const AI_OPENROUTER_API_KEY: Setting = setting(
    "ai.openrouter.api_key",
    "NRESE_AI_OPENROUTER_API_KEY",
    Text,
    REQUIRED_CREDENTIAL,
    "The OpenRouter API key.",
)
.with_secret();

pub(super) const AI_OPENROUTER_API_BASE: Setting = setting(
    "ai.openrouter.api_base",
    "NRESE_AI_OPENROUTER_API_BASE",
    Text,
    Unset::Text(crate::ai::config::DEFAULT_OPENROUTER_API_BASE),
    "The OpenRouter API's base URL.",
);

pub(super) const AI_OPENROUTER_SITE_URL: Setting = setting(
    "ai.openrouter.site_url",
    "NRESE_AI_OPENROUTER_SITE_URL",
    Text,
    Unset::Optional("optional: unset, no site URL is sent"),
    "The site URL sent to OpenRouter.",
);

pub(super) const AI_OPENROUTER_APP_NAME: Setting = setting(
    "ai.openrouter.app_name",
    "NRESE_AI_OPENROUTER_APP_NAME",
    Text,
    Unset::Optional("optional: unset, no application name is sent"),
    "The application name sent to OpenRouter.",
);

/// Every setting, in the order of the operator reference.
pub const SETTINGS: &[Setting] = &[
    // [server]
    BIND_ADDR,
    DEPLOYMENT_POSTURE,
    PUBLIC_URL,
    // [store]
    STORE_MODE,
    DATA_DIR,
    DEFAULT_GRAPH,
    GEOSPARQL_RELATIONS,
    SEARCH_SCOPE,
    READER_CORPUS_BYTES,
    READER_WALK_SLICE,
    READER_DOCUMENTS_PER_PROBE,
    IMPORT_DIR,
    VERIFY_ON_OPEN,
    MAP_CHECKPOINTS,
    CHECKPOINT_AFTER_WAL_BYTES,
    WAL_ARCHIVE,
    WAL_DAMAGE,
    INDEX_ENCODING,
    VOCABULARY,
    INVALID_STATEMENTS,
    ONTOLOGY_PATH,
    // [gates]
    GATES_UNDECIDED,
    // [shacl]
    SHACL_SHAPES_GRAPH,
    SHACL_GATE,
    SHACL_GATE_SEVERITY,
    SHACL_REJECT_RESULTS,
    // [reasoner]
    REASONING_MODE,
    REASONING_RULES,
    REASONING_EQUALITY,
    REASONING_EQUALITY_ANSWERS,
    REASONING_EQUALITY_EXPANSION,
    REASONING_UNNAMED_CLASSES,
    REASONING_QL_REWRITING,
    QL_CONSISTENCY,
    MAX_TRIPLE_TERM_DEPTH,
    QL_HUB_DEGREE,
    REASONING_SUPPORT_SETS,
    // [dl]
    DL_ANSWERS,
    DL_CONSISTENCY,
    DL_OUTSIDE_PROFILE,
    DL_TIMEOUT_MS,
    DL_MEMORY,
    DL_MAX_CANDIDATES,
    DL_MODEL_LABELS,
    DL_THREADS,
    DL_MAX_NODES,
    DL_MAX_BRANCH_POINTS,
    DL_MAX_MERGES,
    DL_EXPLANATION_TESTS,
    DL_LOWER_BOUND_TIMEOUT_MS,
    DL_MAX_JOIN,
    DL_MAX_JOIN_STEPS,
    // [federation]
    FEDERATION_ALLOW,
    // [replication]
    REPLICATION_MODE,
    REPLICATION_PRIMARY,
    REPLICATION_TOKEN,
    REPLICATION_POLL_MS,
    REPLICATION_BATCH_BYTES,
    REPLICATION_ROUND_TIMEOUT_MS,
    REPLICATION_IMAGE_TIMEOUT_MS,
    FEDERATION_TIMEOUT_MS,
    FEDERATION_MAX_ROWS,
    // [budgets]
    MAX_QUERY_MEMORY_BYTES,
    MAX_TOTAL_QUERY_MEMORY_BYTES,
    PROCESS_MEMORY_BYTES,
    HUGE_PAGES,
    REASONING_RELEASE,
    BULK_LOAD_MEMORY,
    COMPACTION_MEMORY,
    QUERY_TIMEOUT_MS,
    UPDATE_TIMEOUT_MS,
    GRAPH_READ_TIMEOUT_MS,
    GRAPH_WRITE_TIMEOUT_MS,
    MAX_QUERY_BYTES,
    MAX_UPDATE_BYTES,
    MAX_RDF_UPLOAD_BYTES,
    QUERY_CACHE_BYTES,
    PINNED_QUERIES,
    // [policy]
    RATE_LIMIT_WINDOW_SECS,
    READ_REQUESTS_PER_WINDOW,
    WRITE_REQUESTS_PER_WINDOW,
    ADMIN_REQUESTS_PER_WINDOW,
    SPARQL_PARSE_ERROR_PROFILE,
    ENABLE_OPERATOR_UI,
    ENABLE_METRICS,
    // [auth]
    AUTH_MODE,
    ACCESS_POLICY,
    WORKSPACE_BASE,
    LOCAL_LOGINS,
    AUTH_TRUSTED_PROXIES,
    AUTH_READ_TOKEN,
    AUTH_ADMIN_TOKEN,
    AUTH_JWT_SECRET,
    AUTH_JWT_ISSUER,
    AUTH_JWT_AUDIENCE,
    AUTH_JWT_READ_ROLE,
    AUTH_JWT_ADMIN_ROLE,
    AUTH_JWT_LEEWAY_SECS,
    AUTH_MTLS_SUBJECT_HEADER,
    AUTH_MTLS_READ_SUBJECTS,
    AUTH_MTLS_ADMIN_SUBJECTS,
    AUTH_MTLS_TRUSTED_PROXIES,
    AUTH_OIDC_INTROSPECTION_URL,
    AUTH_OIDC_CLIENT_ID,
    AUTH_OIDC_CLIENT_SECRET,
    AUTH_OIDC_READ_ROLE,
    AUTH_OIDC_ADMIN_ROLE,
    AUTH_OIDC_TIMEOUT_MS,
    // [ai]
    AI_ENABLED,
    AI_PROVIDER,
    AI_MODEL,
    AI_TIMEOUT_MS,
    AI_MAX_SUGGESTIONS,
    AI_SYSTEM_PROMPT,
    AI_GOOGLE_API_KEY,
    AI_GOOGLE_API_BASE,
    AI_OPENROUTER_API_KEY,
    AI_OPENROUTER_API_BASE,
    AI_OPENROUTER_SITE_URL,
    AI_OPENROUTER_APP_NAME,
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
    let min = setting.bounds.min.unwrap_or(0);
    let mut property = match setting.kind {
        Text => json!({ "type": "string" }),
        Bool => json!({ "type": "boolean" }),
        Integer => json!({ "type": "integer", "minimum": min }),
        Amount(unit) => json!({
            "type": ["integer", "string"],
            "minimum": min,
            "x-unit": match unit {
                Bytes => "bytes",
                BytesOrShare => "bytes-or-share",
                DurationUnit => "milliseconds",
            },
        }),
        Limit(unit) => json!({
            "type": ["integer", "string"],
            "minimum": min,
            "x-unit": match unit {
                Some(Bytes) => "bytes",
                Some(BytesOrShare) => "bytes-or-share",
                Some(DurationUnit) => "milliseconds",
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
    if let Some(max) = setting.bounds.max {
        object.insert("maximum".to_owned(), json!(max));
    }
    object.insert("description".to_owned(), json!(setting.doc));
    let default = match setting.unset {
        Unset::Text(text) => Some(json!(text)),
        Unset::Number(number) => Some(json!(number)),
        Unset::Flag(flag) => Some(json!(flag)),
        Unset::Bytes(bytes) => Some(json!(format_bytes_default(bytes))),
        Unset::DurationMs(ms) => Some(json!(format_duration_default(ms))),
        Unset::Unlimited => Some(json!("unlimited")),
        Unset::Optional(_) | Unset::Required(_) | Unset::Computed => None,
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

        if let Some(fb) = setting.fallback_env
            && !row.default_cell.contains(fb)
            && !row.meaning_cell.contains(fb)
        {
            wrong.push(format!(
                "docs/ops/config-reference.md:{rline}: fallback env `{fb}` of {} not documented",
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
        } else {
            match setting.unset {
                Unset::Required(_) if !row.default_cell.starts_with("required") => {
                    wrong.push(format!(
                        "{}: required in its mode, docs/ops/config-reference.md:{rline} Default cell is {:?} (expected 'required')",
                        setting.key, row.default_cell
                    ));
                }
                Unset::Optional(_) if !row.default_cell.starts_with("none") => {
                    wrong.push(format!(
                        "{}: optional without a default, docs/ops/config-reference.md:{rline} Default cell is {:?} (expected 'none')",
                        setting.key, row.default_cell
                    ));
                }
                _ => {}
            }
        }
        let doc_scope = row
            .scope_cell
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if doc_scope != setting.scope.as_str() {
            wrong.push(format!(
                "{}: settings.rs scope is {:?}, docs/ops/config-reference.md:{rline} has {:?}",
                setting.key,
                setting.scope.as_str(),
                row.scope_cell
            ));
        }
    }

    // Process-wide scope check against ProcessSettings' four settings and SETTINGS.
    let expected_process = [
        "budgets.huge_pages",
        "budgets.reasoning_release",
        "store.index_encoding",
        "store.vocabulary",
    ];
    let mut reg_process: Vec<&str> = SETTINGS
        .iter()
        .filter(|s| s.scope == Scope::Process)
        .map(|s| s.key)
        .collect();
    reg_process.sort_unstable();
    if reg_process != expected_process {
        wrong.push(format!(
            "settings.rs: process-scoped settings {reg_process:?} != {expected_process:?}"
        ));
    }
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
        // Every setting's environment name lives in settings.rs; env_names.rs keeps only CONFIG_PATH.
        let source = include_str!("env_names.rs");
        for line in source.lines().filter(|line| line.starts_with("pub const ")) {
            let env = line.split('"').nth(1).expect("a quoted name");
            assert_eq!(
                env,
                names::CONFIG_PATH,
                "{env} belongs in settings.rs, not env_names.rs"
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
                        source.insert(REASONING_RULES.env, rules.display().to_string());
                        super::super::ServerConfig::from_source(&source)
                            .unwrap_or_else(|error| panic!("{}={value}: {error:#}", setting.key));
                        continue;
                    }
                    ("server.deployment_posture", "internal-authenticated") => {
                        source.insert(AUTH_MODE.env, "bearer-static");
                        source.insert(AUTH_READ_TOKEN.env, "r");
                        source.insert(AUTH_ADMIN_TOKEN.env, "a");
                    }
                    ("server.deployment_posture", "replacement-grade") => {
                        source.insert(AUTH_MODE.env, "bearer-static");
                        source.insert(AUTH_READ_TOKEN.env, "r");
                        source.insert(AUTH_ADMIN_TOKEN.env, "a");
                        source.insert(STORE_MODE.env, "on-disk");
                    }
                    ("auth.mode", "bearer-static") => {
                        source.insert(AUTH_READ_TOKEN.env, "r");
                        source.insert(AUTH_ADMIN_TOKEN.env, "a");
                    }
                    ("auth.mode", "bearer-jwt") => {
                        source.insert(AUTH_JWT_SECRET.env, "s");
                    }
                    ("auth.mode", "mtls") => {
                        source.insert(AUTH_MTLS_ADMIN_SUBJECTS.env, "CN=a");
                    }
                    ("auth.mode", "oidc-introspection") => {
                        source.insert(AUTH_OIDC_INTROSPECTION_URL.env, "https://idp/introspect");
                        source.insert(AUTH_OIDC_CLIENT_ID.env, "c");
                        source.insert(AUTH_OIDC_CLIENT_SECRET.env, "s");
                    }
                    ("replication.mode", "primary") => {
                        source.insert(STORE_MODE.env, "on-disk");
                    }
                    ("replication.mode", "replica") => {
                        source.insert(STORE_MODE.env, "on-disk");
                        source.insert(REPLICATION_PRIMARY.env, "https://primary:8080");
                    }
                    ("ai.provider", "gemini") => {
                        source.insert(AI_GOOGLE_API_KEY.env, "k");
                    }
                    ("ai.provider", "openrouter") => {
                        source.insert(AI_OPENROUTER_API_KEY.env, "k");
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
        assert_eq!(budgets["query_timeout"]["x-env"], QUERY_TIMEOUT_MS.env);
        assert_eq!(
            budgets["query_timeout"]["x-older-keys"][0],
            "policy.timeouts.query_ms"
        );
        let jwt = &schema["properties"]["auth"]["properties"]["bearer_jwt"]["properties"];
        assert_eq!(jwt["shared_secret"]["writeOnly"], true);
        let timeouts = &schema["properties"]["policy"]["properties"]["timeouts"]["properties"];
        assert_eq!(timeouts["query_ms"]["deprecated"], true);
        assert_eq!(timeouts["query_ms"]["x-env"], QUERY_TIMEOUT_MS.env);
        assert_eq!(
            schema["properties"]["store"]["properties"]["mode"]["enum"][1],
            "on-disk"
        );
    }
}
