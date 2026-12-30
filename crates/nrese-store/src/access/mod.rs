//! Users, workspaces and graph policies, kept by the engine ([ADR-0008]).
//!
//! What a request may read and write is decided here, from who it is (a [`Principal`]:
//! its user name, its roles, whether it administers) and the [`AccessState`]:
//!
//! - **Workspaces** are the unit users see: a named set of graphs (an IRI prefix of its
//!   own, [`AccessState::prefix`], plus graphs an administrator gives it) with members,
//!   each an owner, an editor or a viewer ([`Level`]). Owners manage the members; editors
//!   write the graphs; viewers read them.
//! - **Every user has a personal space**, the workspace `~name`: graphs under its own
//!   prefix that only the user writes (and whoever has a role that covers the prefix: `*`,
//!   `urn:*`), readable by whoever the user shares it with (as viewers). It exists for every
//!   named user, recorded or not.
//! - **Roles** carry organisation-wide rules: graphs (IRIs, or prefixes ending in `*`) a
//!   role reads, writes or is denied, and its right on the default graph; `*` alone reads or
//!   writes every graph. A user's rights are the union of its roles' and its memberships';
//!   what it may write it may read; an explicit deny in any of its roles wins.
//! - **Users** recorded in the state add roles or the administrator's right to whoever
//!   logs in under their name, and hold the password of a local login.
//!
//! The state changes only through [`AccessControl::apply`], each change with its author,
//! time and a required reason, kept as RDF with its history (`control`). Enforcement is
//! on once the state says so ([`Settings::enforced`]); until then everyone may read and
//! write what their credentials allow, as without a policy.
//!
//! [ADR-0008]: ../../../../docs/adr/0008-users-workspaces-policies.md

mod control;
mod login;
mod queries;
mod rdf;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use nrese_rdf::GraphName;
use nrese_sparql::{GraphAccess, GraphPatterns};
use serde::{Deserialize, Serialize};

pub use control::{AccessControl, ChangeRecord, Grant, HISTORY_GRAPH, RightsCheck, STATE_GRAPH};
pub use login::{LoginLimits, SESSION_PREFIX, hash_password, verify_password};
pub use queries::{QUERIES_GRAPH, QueryDraft, SavedQuery};

/// What a role grants a user no rule names, when enforcement is on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Fallback {
    /// A user no rule names and no workspace has may read and write nothing but its
    /// personal space.
    #[default]
    Deny,
    /// A user no rule names and no shared workspace has is unrestricted.
    Allow,
}

/// Whether users who may not read every graph see the inferred statements.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Inferred {
    #[default]
    Hidden,
    /// Visible to everyone who may read the default graph.
    Visible,
    /// Visible to everyone who may read the default graph where one of their derivations
    /// uses graphs the user may read alone (support graph sets; reasoner v2 without
    /// `reasoner.equality = "compact"`, else hidden).
    Supported,
}

/// A role's right on the store's default graph.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum DefaultGraphRight {
    #[default]
    None,
    Read,
    Write,
    /// Neither, whatever other roles grant.
    Deny,
}

/// A role's entry for every graph, the default graph too: in its `read` and `write` only.
pub const EVERY_GRAPH: &str = "*";

/// A role's graphs: entries are IRIs, or IRI prefixes ending in `*`; in `read` and `write`
/// also `*` alone, every graph.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RoleRule {
    pub name: String,
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    /// Graphs the role's users may neither read nor write, whatever other roles grant.
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub default_graph: DefaultGraphRight,
    /// Whether the role's users may call other endpoints with `SERVICE` (a privilege of its
    /// own: it makes the server fetch URLs). Administrators and unrestricted users may.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub service: bool,
}

/// The policy file's form (`auth.access_policy`): role rules and the fallbacks. Imported
/// into the state ([`Change::Import`]) and exported from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessPolicy {
    #[serde(default)]
    pub default: Fallback,
    #[serde(default)]
    pub inferred: Inferred,
    #[serde(default, rename = "role")]
    pub roles: Vec<RoleRule>,
}

/// A member's level in a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum Level {
    Viewer,
    Editor,
    Owner,
}

impl Level {
    pub fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Editor => "editor",
            Self::Owner => "owner",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Viewer, Self::Editor, Self::Owner]
            .into_iter()
            .find(|level| level.name() == name)
    }
}

/// The state's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Settings {
    /// Whether access is restricted at all; off, everyone reads and writes what its
    /// credentials allow.
    pub enforced: bool,
    pub fallback: Fallback,
    pub inferred: Inferred,
    /// Whether users who aren't administrators may create workspaces (they own them).
    pub users_create_workspaces: bool,
    /// The shortest password a local login takes.
    pub min_password_length: u32,
    /// How long a local login's session lasts, in hours.
    pub session_hours: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enforced: false,
            fallback: Fallback::Deny,
            inferred: Inferred::Hidden,
            users_create_workspaces: true,
            min_password_length: 10,
            session_hours: 12,
        }
    }
}

/// A change of some settings: the fields given; the others stay as they are when the
/// change applies (not as a requester read them: two changes at once keep each other).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsPatch {
    pub enforced: Option<bool>,
    pub fallback: Option<Fallback>,
    pub inferred: Option<Inferred>,
    pub users_create_workspaces: Option<bool>,
    pub min_password_length: Option<u32>,
    pub session_hours: Option<u32>,
}

impl SettingsPatch {
    /// `settings` with this patch's fields.
    fn applied_to(&self, settings: &Settings) -> Settings {
        Settings {
            enforced: self.enforced.unwrap_or(settings.enforced),
            fallback: self.fallback.unwrap_or(settings.fallback),
            inferred: self.inferred.unwrap_or(settings.inferred),
            users_create_workspaces: self
                .users_create_workspaces
                .unwrap_or(settings.users_create_workspaces),
            min_password_length: self
                .min_password_length
                .unwrap_or(settings.min_password_length),
            session_hours: self.session_hours.unwrap_or(settings.session_hours),
        }
    }
}

/// A user the state records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct User {
    pub admin: bool,
    /// Roles besides those its credentials carry.
    pub roles: BTreeSet<String>,
    /// The PHC string of its local login's password, if it has one.
    pub password_hash: Option<String>,
    /// The change that created this record; `None` for one from before ids, a continuing
    /// identity. A record isn't evidence of a person by its password:
    /// this tells a new record from a continuing one.
    pub created: Option<u64>,
    /// The change that created this record, if a new person could be starting then: it was
    /// created with a local login, or its name had one before (the access history). Its
    /// personal space's prefix carries it ([`AccessState::prefix`]); nothing later changes
    /// it. `None` for a user from before ids, or a name its credentials give (a token's
    /// subject), which keeps its space.
    pub id: Option<u64>,
}

/// A workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspace {
    /// The change that created it: its prefix carries it, so a workspace removed and
    /// created again under its name starts empty ([`AccessState::prefix`]). `None` for one
    /// from before ids, which keeps its prefix.
    pub id: Option<u64>,
    pub title: Option<String>,
    /// The repository it is in; `None`: every repository.
    pub repository: Option<String>,
    /// Graphs it takes in besides its own prefix (IRIs, or prefixes ending in `*`).
    pub graphs: Vec<String>,
    pub members: BTreeMap<String, Level>,
}

/// Who a request is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Principal {
    /// Its user name, if its credentials name one.
    pub user: Option<String>,
    pub roles: BTreeSet<String>,
    /// Administrators are unrestricted and manage the state.
    pub admin: bool,
}

impl Principal {
    /// How the history names it.
    pub fn display(&self) -> String {
        match &self.user {
            Some(user) => user.clone(),
            None if self.admin => "administrator".to_owned(),
            None => format!(
                "roles: {}",
                self.roles.iter().cloned().collect::<Vec<_>>().join(", ")
            ),
        }
    }
}

/// What one request may read and write: `None` is unrestricted.
#[derive(Debug, Clone, Default)]
pub struct AccessView {
    pub read: Option<Arc<GraphAccess>>,
    pub write: Option<Arc<GraphAccess>>,
    /// Who the view is for (a user name, else roles), for logs and running queries.
    pub origin: Option<String>,
    /// What checks its rights again where a write publishes, if anything does.
    pub rights: Option<RightsCheck>,
}

impl AccessView {
    pub fn unrestricted() -> Self {
        Self::default()
    }

    /// Whether `graph` may be read.
    pub fn can_read(&self, graph: &GraphName) -> bool {
        self.read
            .as_ref()
            .is_none_or(|set| set.patterns.allows_graph(graph))
    }

    /// Whether `graph` may be written.
    pub fn can_write(&self, graph: &GraphName) -> bool {
        self.write
            .as_ref()
            .is_none_or(|set| set.patterns.allows_graph(graph))
    }

    /// Whether the requester sees the inferred statements.
    pub fn sees_inferred(&self) -> bool {
        self.read.as_ref().is_none_or(|set| set.inferred)
    }

    /// Whether the user may read every graph (and the inferred statements).
    pub fn reads_everything(&self) -> bool {
        self.read.is_none()
    }

    /// The scope of the user's reads, for the store's read methods.
    pub fn read_scope(&self) -> crate::ReadScope {
        crate::ReadScope::of(self.read.clone())
    }

    /// The user as a requester of writes, for the store's write methods.
    pub fn requester(&self) -> crate::Requester {
        crate::Requester::new(self.read_scope(), crate::WriteScope::of(self.write.clone()))
    }
}

/// A change of the state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Changes the settings the patch gives, in the state it applies to.
    Settings(SettingsPatch),
    PutRole(RoleRule),
    RemoveRole(String),
    /// Creates or updates a user; fields left `None` keep their value. `password_hash`:
    /// `Some(None)` removes the password.
    PutUser {
        name: String,
        admin: Option<bool>,
        roles: Option<BTreeSet<String>>,
        password_hash: Option<Option<String>>,
    },
    RemoveUser(String),
    /// Creates or updates a workspace; fields left `None` keep their value. Whoever
    /// creates one owns it.
    PutWorkspace {
        name: String,
        title: Option<Option<String>>,
        repository: Option<Option<String>>,
        graphs: Option<Vec<String>>,
    },
    RemoveWorkspace(String),
    /// Sets (or with `None` removes) a member's level.
    SetMember {
        workspace: String,
        user: String,
        level: Option<Level>,
    },
    /// Replaces the role rules and fallbacks with a policy file's, and turns enforcement
    /// on.
    Import(AccessPolicy),
}

/// Why a change is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    Forbidden(String),
    Invalid(String),
    NotFound(String),
    Conflict(String),
    /// Too many failed logins.
    Throttled(String),
    /// Too many password checks at once: try again shortly.
    Busy(String),
    Store(String),
    /// Whether the change is stored is unknown until the server starts again; it isn't served.
    Unsettled(String),
    /// The request's memory has no room for it: the request's refusal, as a query's is.
    MemoryLimit(nrese_exec::BudgetExceeded),
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden(m)
            | Self::Invalid(m)
            | Self::NotFound(m)
            | Self::Conflict(m)
            | Self::Throttled(m)
            | Self::Busy(m)
            | Self::Store(m)
            | Self::Unsettled(m) => f.write_str(m),
            Self::MemoryLimit(exceeded) => exceeded.fmt(f),
        }
    }
}

impl std::error::Error for AccessError {}

/// What a write of the system store met.
impl From<crate::StoreError> for AccessError {
    fn from(error: crate::StoreError) -> Self {
        match error.is_unsettled() {
            true => Self::Unsettled(error.to_string()),
            false => Self::Store(error.to_string()),
        }
    }
}

/// The personal space's workspace name of `user`.
pub fn personal_space(user: &str) -> String {
    format!("~{user}")
}

/// What names one incarnation of a space, in its graph prefix and its saved queries'
/// IRIs: `name`, and `~{id}` after it when it has an id (SYN-64).
fn space_key(name: &str, id: Option<u64>) -> String {
    match id {
        Some(id) => format!("{name}~{id}"),
        None => name.to_owned(),
    }
}

/// Whether `name` can name a user: letters, digits and `. _ @ + | : -`, at most 128.
pub fn valid_user_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '+' | '|' | ':' | '-')
        })
}

/// Whether `name` can name a workspace other than a personal space.
fn valid_workspace_name(name: &str) -> bool {
    !name.starts_with('~') && valid_user_name(name)
}

/// Whether `name` can name a role (token claims name them freely): no control
/// characters, at most 256.
fn valid_role_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

/// Checks a role's entries: IRIs and prefixes ([`GraphPatterns::check`]), and [`EVERY_GRAPH`]
/// in `read` and `write`. A `deny` refuses a bare `*`, as before.
fn check_role(rule: &RoleRule) -> Result<(), AccessError> {
    let granted = rule.read.iter().chain(&rule.write);
    for entry in granted
        .filter(|entry| *entry != EVERY_GRAPH)
        .chain(&rule.deny)
    {
        GraphPatterns::check(entry).map_err(AccessError::Invalid)?;
    }
    Ok(())
}

/// Graph entries sorted, each once (as their statements are a set).
fn normalise(entries: &mut Vec<String>) {
    entries.sort();
    entries.dedup();
}

/// `text` with every byte outside the unreserved characters percent-encoded (for names in
/// IRIs).
pub(crate) fn encode_name(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The users, workspaces, roles and settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessState {
    pub settings: Settings,
    pub roles: BTreeMap<String, RoleRule>,
    pub users: BTreeMap<String, User>,
    pub workspaces: BTreeMap<String, Workspace>,
    /// What workspace prefixes start with (configuration, not state).
    pub base: String,
}

impl Default for AccessState {
    fn default() -> Self {
        Self::new("urn:nrese:")
    }
}

impl AccessState {
    pub fn new(base: &str) -> Self {
        Self {
            settings: Settings::default(),
            roles: BTreeMap::new(),
            users: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            base: base.to_owned(),
        }
    }

    /// The graph IRI prefix of workspace `name`: `{base}space/{user}/` for a personal
    /// space, `{base}workspace/{name}/` for the others; with `~{id}` after the name for a
    /// space with an id ([`Self::space_id`]), so that no two incarnations of a name share
    /// graphs (SYN-64). Names hold no `~`: the prefixes of incarnations are disjoint.
    pub fn prefix(&self, name: &str) -> String {
        let (kind, bare) = match name.strip_prefix('~') {
            Some(user) => ("space", user),
            None => ("workspace", name),
        };
        format!(
            "{}{kind}/{}/",
            self.base,
            space_key(&encode_name(bare), self.space_id(name))
        )
    }

    /// The id of space `name`'s current incarnation: its workspace's, or for a personal
    /// space its user's. `None` for one from before ids, or without a record.
    pub fn space_id(&self, name: &str) -> Option<u64> {
        match name.strip_prefix('~') {
            Some(user) => self.users.get(user).and_then(|user| user.id),
            None => self.workspaces.get(name).and_then(|workspace| workspace.id),
        }
    }

    /// Names what the change numbered `number` (which made this state from `before`; one
    /// change creates one record at most) creates: each workspace this state has and `before`
    /// hadn't gets the id `number`; each user it has and `before` hadn't gets `created`, and
    /// the id `number` too if a new person can be starting: it is created with a local login,
    /// or its name is in `local_past` (it had one before). Nothing else ever sets or
    /// changes an id, so a password added or removed later moves no one's space.
    fn identify_new(&mut self, before: &AccessState, number: u64, local_past: &BTreeSet<String>) {
        // A personal space's record (its sharing) takes its user's id.
        for (name, workspace) in &mut self.workspaces {
            if !name.starts_with('~') && !before.workspaces.contains_key(name) {
                workspace.id = Some(number);
            }
        }
        for (name, user) in &mut self.users {
            if !before.users.contains_key(name) {
                user.created = Some(number);
                if user.password_hash.is_some() || local_past.contains(name) {
                    user.id = Some(number);
                }
            }
        }
    }

    /// Whether `principal` administers (by its credentials or its user record).
    pub fn is_admin(&self, principal: &Principal) -> bool {
        principal.admin
            || principal
                .user
                .as_ref()
                .and_then(|user| self.users.get(user))
                .is_some_and(|user| user.admin)
    }

    /// Whether `by` may create or change user `name` with these fields: its own password
    /// only (no `admin`, no `roles`), or anything as an administrator. Decided before a
    /// password is hashed, and again when the change applies.
    pub fn may_put_user(
        &self,
        by: &Principal,
        name: &str,
        admin: Option<bool>,
        roles: Option<&BTreeSet<String>>,
    ) -> Result<(), AccessError> {
        let own_password = by.user.as_deref() == Some(name) && admin.is_none() && roles.is_none();
        if !own_password && !self.is_admin(by) {
            return Err(AccessError::Forbidden(
                "only administrators change users other than their own password".to_owned(),
            ));
        }
        if !valid_user_name(name) {
            return Err(AccessError::Invalid(format!(
                "'{name}' can't name a user (letters, digits, '. _ @ + | : -')"
            )));
        }
        if let Some(roles) = roles
            && let Some(bad) = roles.iter().find(|role| !valid_role_name(role))
        {
            return Err(AccessError::Invalid(format!("'{bad}' can't name a role")));
        }
        Ok(())
    }

    /// `principal`'s roles: its credentials' and its user record's.
    pub fn roles_of(&self, principal: &Principal) -> BTreeSet<String> {
        let mut roles = principal.roles.clone();
        if let Some(user) = principal.user.as_ref().and_then(|u| self.users.get(u)) {
            roles.extend(user.roles.iter().cloned());
        }
        roles
    }

    /// The workspaces `user` is a member of in `repository` (every repository with
    /// `None`), with its level: its personal space first, as owner.
    pub fn memberships(&self, user: &str, repository: Option<&str>) -> Vec<(String, Level)> {
        let personal = personal_space(user);
        let mut found = vec![(personal.clone(), Level::Owner)];
        for (name, workspace) in &self.workspaces {
            if *name == personal {
                continue;
            }
            let here = match (&workspace.repository, repository) {
                (Some(own), Some(asked)) => own == asked,
                _ => true,
            };
            if let Some(&level) = workspace.members.get(user)
                && here
            {
                found.push((name.clone(), level));
            }
        }
        found
    }

    fn rules_for(&self, roles: &BTreeSet<String>) -> Vec<&RoleRule> {
        self.roles
            .values()
            .filter(|rule| roles.contains(&rule.name))
            .collect()
    }

    /// What `principal` may read and write in `repository`.
    pub fn view(&self, principal: &Principal, repository: &str) -> AccessView {
        if !self.settings.enforced || self.is_admin(principal) {
            return AccessView::unrestricted();
        }
        let roles = self.roles_of(principal);
        let rules = self.rules_for(&roles);
        let memberships = principal
            .user
            .as_deref()
            .map(|user| self.memberships(user, Some(repository)))
            .unwrap_or_default();
        let shared = memberships.len() > 1;
        if rules.is_empty() && !shared && self.settings.fallback == Fallback::Allow {
            return AccessView::unrestricted();
        }
        // `*` (every graph), where none of the rules denies anything: that side unrestricted,
        // each side judged apart. Where one does, `*` is the empty prefix: every named graph.
        let denies = rules
            .iter()
            .any(|rule| !rule.deny.is_empty() || rule.default_graph == DefaultGraphRight::Deny);
        let every = |entries: &[String]| entries.iter().any(|entry| entry == EVERY_GRAPH);
        let writes_every = !denies && rules.iter().any(|rule| every(&rule.write));
        let reads_every = !denies && rules.iter().any(|rule| every(&rule.read));
        if writes_every {
            return AccessView::unrestricted();
        }
        let (mut read, mut write) = (GraphAccess::default(), GraphAccess::default());
        for rule in &rules {
            for entry in rule.read.iter().chain(&rule.write) {
                read.patterns.include(entry);
            }
            for entry in &rule.write {
                write.patterns.include(entry);
            }
            for entry in &rule.deny {
                read.patterns.exclude(entry);
                write.patterns.exclude(entry);
            }
            match rule.default_graph {
                DefaultGraphRight::None | DefaultGraphRight::Deny => {}
                DefaultGraphRight::Read => read.patterns.default_graph = true,
                DefaultGraphRight::Write => {
                    read.patterns.default_graph = true;
                    write.patterns.default_graph = true;
                }
            }
        }
        for (name, level) in &memberships {
            let prefix = format!("{}*", self.prefix(name));
            let taken_in = self
                .workspaces
                .get(name)
                .map(|workspace| workspace.graphs.as_slice())
                .unwrap_or_default();
            for entry in std::iter::once(&prefix).chain(taken_in) {
                read.patterns.include(entry);
                if *level >= Level::Editor {
                    write.patterns.include(entry);
                }
            }
        }
        if rules
            .iter()
            .any(|rule| rule.default_graph == DefaultGraphRight::Deny)
        {
            read.patterns.default_graph = false;
            write.patterns.default_graph = false;
        }
        read.inferred = read.patterns.default_graph && self.settings.inferred != Inferred::Hidden;
        read.inferred_by_support = self.settings.inferred == Inferred::Supported;
        read.service = rules.iter().any(|rule| rule.service);
        AccessView {
            read: (!reads_every).then(|| Arc::new(read)),
            write: Some(Arc::new(write)),
            origin: None,
            rights: None,
        }
    }

    /// Whether the state lets `principal` read beyond its credentials' grants: with a rule
    /// for one of its roles, or a user name (its personal space at least).
    pub fn grants_read(&self, principal: &Principal) -> bool {
        self.settings.enforced
            && (self.is_admin(principal)
                || principal.user.is_some()
                || !self.rules_for(&self.roles_of(principal)).is_empty())
    }

    /// Whether the state lets `principal` write data beyond its credentials' grants: with
    /// a rule that writes, or a user name (its personal space).
    pub fn grants_write(&self, principal: &Principal) -> bool {
        self.settings.enforced
            && (self.is_admin(principal)
                || principal.user.is_some()
                || self
                    .rules_for(&self.roles_of(principal))
                    .iter()
                    .any(|rule| {
                        !rule.write.is_empty() || rule.default_graph == DefaultGraphRight::Write
                    }))
    }

    /// The policy-file form of the role rules and fallbacks.
    pub fn export(&self) -> AccessPolicy {
        AccessPolicy {
            default: self.settings.fallback,
            inferred: self.settings.inferred,
            roles: self.roles.values().cloned().collect(),
        }
    }

    /// Applies `change` by `by`, if `by` may make it; returns what it did, for the
    /// history.
    pub fn apply(&mut self, by: &Principal, change: Change) -> Result<String, AccessError> {
        let admin = self.is_admin(by);
        let only_admins = |what: &str| -> Result<(), AccessError> {
            match admin {
                true => Ok(()),
                false => Err(AccessError::Forbidden(format!(
                    "only administrators {what}"
                ))),
            }
        };
        match change {
            Change::Settings(patch) => {
                only_admins("change the access settings")?;
                let settings = patch.applied_to(&self.settings);
                if settings.session_hours == 0 {
                    return Err(AccessError::Invalid(
                        "sessions must last an hour at least".to_owned(),
                    ));
                }
                let summary = format!(
                    "settings: enforced {}, fallback {:?}, inferred {:?}, users create workspaces {}, \
                     passwords of {} characters at least, sessions of {} hours",
                    settings.enforced,
                    settings.fallback,
                    settings.inferred,
                    settings.users_create_workspaces,
                    settings.min_password_length,
                    settings.session_hours
                );
                self.settings = settings;
                Ok(summary)
            }
            Change::PutRole(mut rule) => {
                only_admins("change roles")?;
                normalise(&mut rule.read);
                normalise(&mut rule.write);
                normalise(&mut rule.deny);
                if !valid_role_name(&rule.name) {
                    return Err(AccessError::Invalid(format!(
                        "'{}' can't name a role",
                        rule.name
                    )));
                }
                check_role(&rule)?;
                let summary = format!("role {} set", rule.name);
                self.roles.insert(rule.name.clone(), rule);
                Ok(summary)
            }
            Change::RemoveRole(name) => {
                only_admins("change roles")?;
                match self.roles.remove(&name) {
                    Some(_) => Ok(format!("role {name} removed")),
                    None => Err(AccessError::NotFound(format!("no role '{name}'"))),
                }
            }
            Change::PutUser {
                name,
                admin: make_admin,
                roles,
                password_hash,
            } => {
                self.may_put_user(by, &name, make_admin, roles.as_ref())?;
                let created = !self.users.contains_key(&name);
                let user = self.users.entry(name.clone()).or_default();
                let mut parts = Vec::new();
                if let Some(make_admin) = make_admin {
                    user.admin = make_admin;
                    parts.push(format!("admin {make_admin}"));
                }
                if let Some(roles) = roles {
                    parts.push(format!(
                        "roles [{}]",
                        roles.iter().cloned().collect::<Vec<_>>().join(", ")
                    ));
                    user.roles = roles;
                }
                if let Some(hash) = password_hash {
                    parts.push(
                        match hash.is_some() {
                            true => "password set",
                            false => "password removed",
                        }
                        .to_owned(),
                    );
                    user.password_hash = hash;
                }
                Ok(format!(
                    "user {name} {}{}",
                    if created { "created" } else { "changed" },
                    match parts.is_empty() {
                        true => String::new(),
                        false => format!(": {}", parts.join(", ")),
                    }
                ))
            }
            Change::RemoveUser(name) => {
                only_admins("remove users")?;
                if self.users.remove(&name).is_none() {
                    return Err(AccessError::NotFound(format!("no user '{name}'")));
                }
                // Its memberships go with it; its personal space's sharing too.
                self.workspaces.remove(&personal_space(&name));
                for workspace in self.workspaces.values_mut() {
                    workspace.members.remove(&name);
                }
                Ok(format!("user {name} removed"))
            }
            Change::PutWorkspace {
                name,
                title,
                repository,
                graphs,
            } => {
                let personal = name.strip_prefix('~');
                match personal {
                    Some(user) if !valid_user_name(user) => {
                        return Err(AccessError::Invalid(format!(
                            "'{name}' can't name a personal space"
                        )));
                    }
                    None if !valid_workspace_name(&name) => {
                        return Err(AccessError::Invalid(format!(
                            "'{name}' can't name a workspace (letters, digits, '. _ @ + | : -')"
                        )));
                    }
                    _ => {}
                }
                if graphs.is_some() {
                    only_admins("give workspaces graphs outside their own prefix")?;
                }
                for entry in graphs.iter().flatten() {
                    GraphPatterns::check(entry).map_err(AccessError::Invalid)?;
                }
                let exists = self.workspaces.contains_key(&name);
                let owns = match personal {
                    Some(user) => by.user.as_deref() == Some(user),
                    None => by.user.as_deref().is_some_and(|user| {
                        self.workspaces.get(&name).and_then(|w| w.members.get(user))
                            == Some(&Level::Owner)
                    }),
                };
                if !(admin || owns) {
                    if exists || personal.is_some() {
                        return Err(AccessError::Forbidden(format!(
                            "only the owners of '{name}' and administrators change it"
                        )));
                    }
                    if by.user.is_none() || !self.settings.users_create_workspaces {
                        return Err(AccessError::Forbidden(
                            "only administrators create workspaces here".to_owned(),
                        ));
                    }
                }
                let workspace = self.workspaces.entry(name.clone()).or_default();
                if !exists
                    && personal.is_none()
                    && let Some(user) = &by.user
                {
                    workspace.members.insert(user.clone(), Level::Owner);
                }
                if let Some(title) = title {
                    workspace.title = title;
                }
                if let Some(repository) = repository {
                    workspace.repository = repository;
                }
                if let Some(mut graphs) = graphs {
                    normalise(&mut graphs);
                    workspace.graphs = graphs;
                }
                Ok(format!(
                    "workspace {name} {}",
                    if exists { "changed" } else { "created" }
                ))
            }
            Change::RemoveWorkspace(name) => {
                let owns = match name.strip_prefix('~') {
                    Some(user) => by.user.as_deref() == Some(user),
                    None => by.user.as_deref().is_some_and(|user| {
                        self.workspaces.get(&name).and_then(|w| w.members.get(user))
                            == Some(&Level::Owner)
                    }),
                };
                if !(admin || owns) {
                    return Err(AccessError::Forbidden(format!(
                        "only the owners of '{name}' and administrators remove it"
                    )));
                }
                match self.workspaces.remove(&name) {
                    Some(_) => Ok(format!("workspace {name} removed")),
                    None => Err(AccessError::NotFound(format!("no workspace '{name}'"))),
                }
            }
            Change::SetMember {
                workspace: name,
                user,
                level,
            } => {
                if !valid_user_name(&user) {
                    return Err(AccessError::Invalid(format!("'{user}' can't name a user")));
                }
                let personal = name.strip_prefix('~');
                let owns = match personal {
                    Some(owner) => by.user.as_deref() == Some(owner),
                    None => by.user.as_deref().is_some_and(|me| {
                        self.workspaces.get(&name).and_then(|w| w.members.get(me))
                            == Some(&Level::Owner)
                    }),
                };
                if !(admin || owns) {
                    return Err(AccessError::Forbidden(format!(
                        "only the owners of '{name}' and administrators change its members"
                    )));
                }
                if let Some(owner) = personal {
                    if owner == user {
                        return Err(AccessError::Invalid(
                            "a personal space's owner is its user".to_owned(),
                        ));
                    }
                    if level.is_some_and(|level| level != Level::Viewer) {
                        return Err(AccessError::Invalid(
                            "a personal space is shared with viewers only: only its user writes it"
                                .to_owned(),
                        ));
                    }
                } else if !self.workspaces.contains_key(&name) {
                    return Err(AccessError::NotFound(format!("no workspace '{name}'")));
                }
                let workspace = self.workspaces.entry(name.clone()).or_default();
                let before = workspace.members.get(&user).copied();
                match level {
                    Some(level) => {
                        workspace.members.insert(user.clone(), level);
                    }
                    None => {
                        workspace.members.remove(&user);
                    }
                }
                if personal.is_none()
                    && before == Some(Level::Owner)
                    && !workspace.members.values().any(|&l| l == Level::Owner)
                {
                    workspace.members.insert(user.clone(), Level::Owner);
                    return Err(AccessError::Conflict(format!(
                        "'{name}' would have no owner left"
                    )));
                }
                Ok(match level {
                    Some(level) => format!("{user} is {} of {name}", level.name()),
                    None => format!("{user} left {name}"),
                })
            }
            Change::Import(policy) => {
                only_admins("import policies")?;
                let mut names = BTreeSet::new();
                for rule in &policy.roles {
                    if !valid_role_name(&rule.name) || !names.insert(rule.name.as_str()) {
                        return Err(AccessError::Invalid(format!(
                            "role names must be present and unique ('{}')",
                            rule.name
                        )));
                    }
                    check_role(rule)?;
                }
                let summary = format!(
                    "policy imported: {} roles, fallback {:?}, inferred {:?}",
                    policy.roles.len(),
                    policy.default,
                    policy.inferred
                );
                self.settings.enforced = true;
                self.settings.fallback = policy.default;
                self.settings.inferred = policy.inferred;
                self.roles = policy
                    .roles
                    .into_iter()
                    .map(|mut rule| {
                        normalise(&mut rule.read);
                        normalise(&mut rule.write);
                        normalise(&mut rule.deny);
                        (rule.name.clone(), rule)
                    })
                    .collect();
                Ok(summary)
            }
        }
    }
}

#[cfg(test)]
mod tests;
