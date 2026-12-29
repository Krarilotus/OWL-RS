//! The server's log at `ERROR` over its whole router: a 500 under the id its answer carries,
//! and nothing for the answers a server in quarantine gives. The quarantine itself is told
//! once, by the rebuild that finds it or at the start of a repository that is in it; the
//! rebuild names its first contradiction. A start that derives says so first, at `INFO`.

use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::catalog::RepositorySettings;
use nrese_store::{MutationPipeline, QlConsistency, StoreConfig, StoreService, UndecidedPolicy};
use tower::util::ServiceExt;

use crate::support::{body_text, test_state_with_store_config};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const IMPORT: &str = "/api/v1/repositories/nrese/import";
/// An upload with a statement that can't be read: the import keeps it aside.
const MIXED_UPLOAD: &str = "<urn:a> <urn:p> \"one\" .\nthis is not a statement\n";
/// A member of two disjoint classes.
const CLASH: &str = "INSERT DATA { <urn:A> <http://www.w3.org/2002/07/owl#disjointWith> <urn:B> .
    <urn:x> a <urn:A> , <urn:B> }";
/// Outside OWL 2 QL, with no clash of the rules; the disjoint classes leave its consistency
/// undecided.
const UNDECIDED: &str = "PREFIX : <urn:ex:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
    INSERT DATA {
        :Student a owl:Class ; owl:equivalentClass [ owl:intersectionOf ( :Person
            [ a owl:Restriction ; owl:onProperty :takes ; owl:someValuesFrom :Course ] ) ] .
        :Person a owl:Class . :Course a owl:Class . :takes a owl:ObjectProperty .
        :partOf a owl:TransitiveProperty .
        :A a owl:Class ; owl:disjointWith :B . :B a owl:Class .
        :alice a :Student . :bob a :Person ; :takes :c . :c a :Course }";

/// What this thread logs at `ERROR`, on which the test's runtime runs every task.
#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("the log").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    /// What writes the threads' lines to this log whose default it is.
    pub(crate) fn dispatch(&self) -> tracing::Dispatch {
        self.dispatch_at(tracing::Level::ERROR)
    }

    fn dispatch_at(&self, level: tracing::Level) -> tracing::Dispatch {
        /// Kept beside every log: where `tracing` knows one log alone, a line first met on a
        /// thread without a log, another test's, is written to no log from then on.
        static SECOND: OnceLock<tracing::Dispatch> = OnceLock::new();
        SECOND.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()));
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::Dispatch::new(subscriber)
    }

    fn start() -> (Self, tracing::dispatcher::DefaultGuard) {
        Self::start_at(tracing::Level::ERROR)
    }

    fn start_at(level: tracing::Level) -> (Self, tracing::dispatcher::DefaultGuard) {
        let log = Self::default();
        let guard = tracing::dispatcher::set_default(&log.dispatch_at(level));
        (log, guard)
    }

    /// The lines since the last call.
    pub(crate) fn lines(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().expect("the log"));
        let text = String::from_utf8(bytes).expect("the log is text");
        text.lines().map(str::to_owned).collect()
    }
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).expect("a request")
}

/// An import whose upload the store fails to commit, a fault of the server's.
fn failing_import(id: Option<HeaderValue>) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(IMPORT)
        .header("content-type", "application/n-triples")
        .body(Body::from(MIXED_UPLOAD))
        .expect("a request");
    if let Some(id) = id {
        request.headers_mut().insert("x-request-id", id);
    }
    request
}

/// Runs `update` on `store` without reasoning.
fn unreasoned(store: Arc<StoreService>, update: &str) {
    let off = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    MutationPipeline::new(store, Arc::new(off))
        .execute_update_str(update)
        .expect("written");
}

/// Spec (docs/ops/http-api.md, the 500 row): a server's fault is one line of the log, under the
/// id its answer carries, the client's or one the server makes. A client's id is written
/// escaped and at most 128 bytes of it, so that it can start no line and fill no log.
#[tokio::test]
async fn a_500_is_one_line_with_the_id_its_answer_carries() -> TestResult {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )?;
    let app = crate::support::build_app(state.clone());
    let (log, _guard) = Log::start();
    let long = "0123456789".repeat(500);
    // The id sent, and how it is logged; `None`: as the answer carries it.
    let ids: [(Option<&[u8]>, Option<&str>); 6] = [
        (None, None),
        (Some(b"log-id-1"), Some("\"log-id-1\"")),
        (Some(br"a\nERROR b"), Some(r#""a\\nERROR b""#)),
        (Some(b"a\tb\"c"), Some(r#""a\tb\"c""#)),
        (Some(long.as_bytes()), Some(&long[..128])),
        // Not text: the answer carries an id of the server's instead.
        (Some(b"caf\xe9"), None),
    ];
    for (sent, logged) in ids {
        state.store().quarantine().fail_next_commit();
        let id = sent.map(HeaderValue::from_bytes).transpose()?;
        let response = app.clone().oneshot(failing_import(id)).await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let answered = response.headers()["x-request-id"].clone();
        let lines = log.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        let logged = match logged {
            Some(logged) => logged.to_owned(),
            None => format!("\"{}\"", answered.to_str()?),
        };
        assert!(line.contains(&logged), "{logged}: {line}");
        assert!(!line.contains(&long[..129]), "cut: {line}");
        let document = body_text(response).await?;
        let document: serde_json::Value = serde_json::from_str(&document)?;
        assert_eq!(document["request_id"], answered.to_str()?);
    }
    Ok(())
}

/// Spec: what a server in quarantine answers its probes is expected, so ten of them log
/// nothing, and a fault beside them is the one line there is.
#[tokio::test]
async fn a_quarantined_servers_probes_leave_a_fault_alone_in_the_log() -> TestResult {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )?;
    unreasoned(state.store(), CLASH);
    let rules = nrese_reasoner::rulesets::Ruleset::Owl2Rl;
    state.store().rematerialise(rules)?;
    let app = crate::support::build_app(state.clone());
    let (log, _guard) = Log::start();
    for n in 0..10 {
        let path = ["/readyz", "/api/v1/health"][n % 2];
        let status = app.clone().oneshot(get(path)).await?.status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    assert_eq!(log.lines(), Vec::<String>::new());
    state.store().quarantine().fail_next_commit();
    let id = Some(HeaderValue::from_static("log-id-2"));
    let status = app.oneshot(failing_import(id)).await?.status();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let lines = log.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("log-id-2"), "{lines:?}");
    Ok(())
}

/// A clash of the rules by an annotation property's domain, which OWL 2 DL gives no meaning.
const UNDECIDED_CLASH: &str = "PREFIX : <urn:ex:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
    INSERT DATA {
        :note a owl:AnnotationProperty ; <http://www.w3.org/2000/01/rdf-schema#domain> :C .
        :C owl:disjointWith :D . :x a :D ; :note 1 }";

/// An ill-typed literal in a ranged property: the rules find a violation, and the OWL 2 QL
/// assessment, which decides, can't tell.
const ILL_TYPED: &str = "INSERT DATA {
    <urn:d> a <http://www.w3.org/2002/07/owl#DatatypeProperty> ;
        <http://www.w3.org/2000/01/rdf-schema#range> <http://www.w3.org/2001/XMLSchema#integer> .
    <urn:x> <urn:d> \"abc\"^^<http://www.w3.org/2001/XMLSchema#integer> }";

/// Spec (docs/spec/reasoning-semantics.md, consistency): with the OWL 2 QL assessment on, its
/// verdict decides whether a store is in quarantine, not the violations the rules find. A
/// rebuild tells a quarantine where there is one: not where an undecided verdict is only
/// marked, and with the violations where it is refused.
#[tokio::test]
async fn a_rebuild_tells_no_quarantine_where_the_store_stays_ready() -> TestResult {
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        let refused = policy == UndecidedPolicy::Refuse;
        let config = StoreConfig {
            gates_undecided: policy,
            ..StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(
            config.with_ql_consistency(QlConsistency::On),
        )?);
        unreasoned(Arc::clone(&store), ILL_TYPED);
        let ql = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Ql));
        let _pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(ql));
        let (log, _guard) = Log::start();
        let report = store.rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)?;
        assert_eq!(report.violations, 1, "setup");
        assert_eq!(store.is_quarantined(), refused, "setup");
        let lines = log.lines();
        assert_eq!(lines.len(), usize::from(refused), "{lines:?}");
        for line in lines {
            for told in ["in quarantine", "violations=1", "owl2-ql"] {
                assert!(line.contains(told), "{told}: {line}");
            }
        }
    }
    Ok(())
}

/// Spec: a read replica is never in quarantine, so its start tells none: also over the store of
/// a former primary that was in one.
#[tokio::test]
async fn a_replica_over_a_quarantined_primarys_store_tells_no_quarantine() -> TestResult {
    let dir = tempfile::tempdir()?;
    let start = |replica| {
        let config = StoreConfig {
            replica,
            ..StoreConfig::on_disk(dir.path())
        };
        let reasoner = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
        test_state_with_store_config(config, PolicyConfig::default(), reasoner)
    };
    {
        let primary = start(false)?;
        unreasoned(primary.store(), CLASH);
        let rules = nrese_reasoner::rulesets::Ruleset::Owl2Rl;
        primary.store().rematerialise(rules)?;
        assert!(primary.store().is_quarantined(), "setup");
    }
    let (log, _guard) = Log::start();
    let replica = start(true)?;
    assert!(!replica.store().is_quarantined(), "setup");
    assert_eq!(log.lines(), Vec::<String>::new());
    Ok(())
}

/// Spec: a repository whose rules change to ones under which it is in quarantine is told so
/// once, by the change.
#[tokio::test]
async fn a_change_of_rules_that_ends_in_quarantine_tells_it_once() -> TestResult {
    let config = StoreConfig {
        gates_undecided: UndecidedPolicy::Refuse,
        ..StoreConfig::in_memory()
    };
    for (data, reasoning) in [(CLASH, "owl2-rl"), (UNDECIDED, "owl2-ql")] {
        let state = test_state_with_store_config(
            config.clone().with_ql_consistency(QlConsistency::On),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )?;
        unreasoned(state.store(), data);
        let (log, _guard) = Log::start();
        let settings = RepositorySettings {
            reasoning: Some(reasoning.to_owned()),
            ..RepositorySettings::default()
        };
        state.repositories().change("nrese", settings)?;
        assert!(state.store().is_quarantined(), "setup: {reasoning}");
        let lines = log.lines();
        assert_eq!(lines.len(), 1, "{reasoning}: {lines:?}");
        assert!(lines[0].contains("in quarantine"), "{lines:?}");
    }
    Ok(())
}

/// Spec: a repository in quarantine is told in the log once, with the cause, by the rebuild
/// that finds it and by each later start, which rebuilds nothing: for a clash of the rules and
/// for an OWL 2 QL assessment that stays undecided where that is refused, for the default
/// repository and for another.
#[tokio::test]
async fn a_quarantine_is_told_once_by_the_rebuild_and_once_by_a_later_start() -> TestResult {
    let rl = ReasoningMode::Owl2Rl;
    let mut wrong = Vec::new();
    for (what, id, mode, data, cause) in [
        ("a clash", "nrese", rl, CLASH, "inconsistent"),
        ("another's clash", "other", rl, CLASH, "inconsistent"),
        (
            "a clash OWL 2 DL doesn't decide",
            "nrese",
            ReasoningMode::Owl2Dl,
            UNDECIDED_CLASH,
            "doesn't decide whether the data is consistent under OWL 2 DL",
        ),
        (
            "an undecided assessment",
            "nrese",
            ReasoningMode::Owl2Ql,
            UNDECIDED,
            "do not establish a consistency verdict",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let config = StoreConfig {
            gates_undecided: UndecidedPolicy::Refuse,
            ..StoreConfig::on_disk(dir.path())
        };
        let config = config.with_ql_consistency(QlConsistency::On);
        let start = || {
            let reasoner = ReasonerConfig::for_mode(mode);
            test_state_with_store_config(config.clone(), PolicyConfig::default(), reasoner)
        };
        let store = |state: &nrese_server::AppState| {
            let repository = state.repositories().get(id).expect(id);
            let pipeline = Arc::clone(&*repository.pipeline.read());
            Arc::clone(pipeline.store())
        };
        {
            let state = start()?;
            if id != "nrese" {
                state
                    .repositories()
                    .create(id, RepositorySettings::default())?;
            }
            unreasoned(store(&state), data);
        }
        let (log, _guard) = Log::start();
        for (when, rebuilds) in [("the rebuild", true), ("the next start", false)] {
            let state = start()?;
            let store = store(&state);
            assert!(store.is_quarantined(), "setup: {what}, {when}");
            assert_eq!(store.last_materialisation().is_some(), rebuilds, "setup");
            let lines = log.lines();
            let told = lines.len() == 1
                && lines[0].contains("in quarantine")
                && lines[0].contains(cause)
                && lines[0].contains("ruleset=")
                && lines[0].contains("violations=")
                && (rebuilds || lines[0].contains(id));
            if !told {
                wrong.push(format!("{what}, {when}: {lines:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (`Catalog::create`): a creation derives its repository's inferences once, before it
/// is given its name; the open under its name finds them current and derives nothing, under
/// each reasoning: its own mode, its own rules alone, and the server's mode where it names none.
#[test]
fn a_creation_derives_its_inferences_once() -> TestResult {
    let mut wrong = Vec::new();
    let rules = nrese_store::catalog::RepositoryRules {
        name: "own.n3".to_owned(),
        format: "n3".to_owned(),
        text: "{ ?x <http://example.org/p> ?y } => { ?x <http://example.org/q> ?y } .".to_owned(),
    };
    let named = |reasoning: &str| RepositorySettings {
        reasoning: Some(reasoning.to_owned()),
        ..RepositorySettings::default()
    };
    let servers = |mode| ReasonerConfig { mode, rules: None };
    for (reasoning, server, settings) in [
        ("owl2-rl", ReasonerConfig::default(), named("owl2-rl")),
        ("owl2-dl", ReasonerConfig::default(), named("owl2-dl")),
        ("owl2-ql", ReasonerConfig::default(), named("owl2-ql")),
        (
            "custom",
            ReasonerConfig::default(),
            RepositorySettings {
                rules: Some(rules.clone()),
                ..named("custom")
            },
        ),
        (
            "the server's",
            servers(ReasoningMode::Owl2Rl),
            RepositorySettings::default(),
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let state = test_state_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            server,
        )?;
        let (log, guard) = Log::start_at(tracing::Level::INFO);
        state.repositories().create("made", settings)?;
        drop(guard);
        let lines = log.lines();
        let derived = lines
            .iter()
            .filter(|line| line.contains("deriving the inferences"))
            .count();
        if derived != 1 {
            wrong.push(format!("{reasoning}: derived {derived} times: {lines:#?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// One stated statement.
const STATED: &str = "INSERT DATA {
    <http://example.org/a> <http://example.org/p> <http://example.org/b> }";

/// Spec (docs/ops/server-setup.md, the start): a start that has to derive a repository's
/// inferences (no usable record of them, or one that doesn't fit its rules) says so first,
/// once, at `INFO`, with the data directory, the number of stated statements, the rules and
/// the reason; one whose inferences are current neither says it nor derives.
#[test]
fn a_start_says_that_it_derives_before_it_derives() -> TestResult {
    use ReasoningMode::{Owl2Rl, Rdfs};
    let dir = tempfile::tempdir()?;
    let start = |mode| {
        let config = StoreConfig::on_disk(dir.path());
        let reasoner = ReasonerConfig::for_mode(mode);
        test_state_with_store_config(config, PolicyConfig::default(), reasoner)
    };
    unreasoned(start(Owl2Rl)?.store(), STATED);
    let directory = dir.path().display().to_string();
    let no_record = &["there is no usable record of the inferences"][..];
    let mut wrong = Vec::new();
    for (when, mode, damaged, told) in [
        ("after a write without reasoning", Owl2Rl, false, no_record),
        ("with current inferences", Owl2Rl, false, &[][..]),
        ("with a damaged record", Owl2Rl, true, no_record),
        (
            "under other rules",
            Rdfs,
            false,
            &["don't fit these rules", "recorded=", "owl2-rl"][..],
        ),
    ] {
        if damaged {
            std::fs::write(dir.path().join("reasoning.state"), "x")?;
        }
        let (log, guard) = Log::start_at(tracing::Level::INFO);
        drop(start(mode)?);
        drop(guard);
        let lines = log.lines();
        let at = |text: &str| lines.iter().position(|line| line.contains(text));
        let says = (lines.iter()).filter(|line| line.contains("deriving the inferences"));
        let right = match (says.count(), at("deriving the inferences")) {
            (0, _) => told.is_empty() && at("inferred stack rematerialised").is_none(),
            (1, Some(said)) => {
                let line = &lines[said];
                let common = [&*directory, "stated=1", "serves nothing until this is done"];
                !told.is_empty()
                    && at("inferred stack rematerialised").is_some_and(|derived| said < derived)
                    && common.iter().chain(told).all(|text| line.contains(text))
            }
            _ => false,
        };
        if !right {
            wrong.push(format!("{when}: {lines:#?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A member of two disjoint classes in the graph `g2`, and a statement in `g1`.
const CLASH_IN_G2: &str = "PREFIX ex: <http://example.org/>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    INSERT DATA {
        GRAPH ex:g2 { ex:A owl:disjointWith ex:B . ex:x a ex:A , ex:B }
        GRAPH ex:g1 { ex:c ex:p ex:d } }";

/// A clash of the rules through an annotation property's domain, which OWL 2 DL gives no
/// meaning, in `g2`: its member's class `ex:C` is inferred.
const UNDECIDED_IN_G2: &str = "PREFIX ex: <http://example.org/>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
    INSERT DATA {
        GRAPH ex:g2 { ex:note a owl:AnnotationProperty ; rdfs:domain ex:C .
            ex:C owl:disjointWith ex:D . ex:y a ex:D ; ex:note 1 }
        GRAPH ex:g1 { ex:c ex:p ex:d } }";

/// A reader of `g1` alone.
const ONE_GRAPH: &str = r#"
default = "deny"
inferred = "supported"

[[role]]
name = "one"
read = ["http://example.org/g1"]
default_graph = "read"
"#;

/// Members of three classes of an `owl:AllDisjointClasses` axiom in `g2`: a list rule's clash.
const LIST_CLASH_IN_G2: &str = "PREFIX ex: <http://example.org/>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    INSERT DATA {
        GRAPH ex:g2 { [] a owl:AllDisjointClasses ; owl:members ( ex:E ex:F ex:G ) .
            ex:z a ex:E , ex:F }
        GRAPH ex:g1 { ex:c ex:p ex:d } }";

/// A clash of the schema alone, at no individual: nothing can exist.
const THING_EMPTY_IN_G2: &str = "PREFIX ex: <http://example.org/>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
    INSERT DATA { GRAPH ex:g2 { owl:Thing rdfs:subClassOf owl:Nothing } }";

/// [`CLASH_IN_G2`]'s clash beside a schema of thirty axioms, and thirty more facts of its
/// individual.
fn clash_in_a_schema() -> String {
    let schema: String = (1..=30)
        .map(|i| format!("ex:S{i} rdfs:subClassOf ex:T{i} . "))
        .collect();
    let facts: String = (1..=30)
        .map(|i| format!("ex:x ex:r{i} ex:o{i} . "))
        .collect();
    format!(
        "PREFIX ex: <http://example.org/>
        PREFIX owl: <http://www.w3.org/2002/07/owl#>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
        INSERT DATA {{
            GRAPH ex:g2 {{ ex:A owl:disjointWith ex:B . ex:x a ex:A , ex:B . {schema}{facts} }}
            GRAPH ex:g1 {{ ex:c ex:p ex:d }} }}"
    )
}

/// Spec (docs/ops/server-setup.md, the start): where a start's derivation ends in quarantine,
/// the one line that says so names the first contradiction: the rule's where the rules
/// decide, else the OWL 2 QL clash, and the statements or terms it is about, where the rule
/// keeps them. A rule's are its premises, a list rule's its terms; the OWL 2 QL clash's its
/// denial and individuals (none for a clash of the schema alone), and none of the schema or
/// the individual's other facts.
///
/// The answers to a reader of `g1` alone are a guard, not a test that the old code fails: no
/// answer named a contradiction before, and none may now.
#[tokio::test]
async fn a_start_that_ends_in_quarantine_names_its_first_contradiction() -> TestResult {
    use ReasoningMode::{Owl2Dl, Owl2Ql, Owl2Rl};
    let no_ql = &["OWL 2 QL clash"][..];
    let mut wrong = Vec::new();
    for (what, mode, data, named, unnamed) in [
        (
            "a clash of the rules",
            Owl2Rl,
            CLASH_IN_G2.to_owned(),
            &["cax-dw", "http://example.org/x", "http://example.org/B"][..],
            no_ql,
        ),
        (
            "a list rule's clash",
            Owl2Rl,
            LIST_CLASH_IN_G2.to_owned(),
            &["cax-adc", "http://example.org/z"][..],
            no_ql,
        ),
        (
            "a clash OWL 2 DL doesn't decide",
            Owl2Dl,
            UNDECIDED_IN_G2.to_owned(),
            &[
                "cax-dw",
                "http://example.org/y",
                "http://example.org/C",
                "(inferred)",
            ][..],
            no_ql,
        ),
        (
            "an OWL 2 QL clash in a schema",
            Owl2Ql,
            clash_in_a_schema(),
            &[
                "OWL 2 QL clash: disjoint classes <http://example.org/",
                "http://example.org/A",
                "http://example.org/B",
                ", at {<http://example.org/x>}",
            ][..],
            &[
                "cax-dw",
                "example.org/S",
                "example.org/T",
                "example.org/r",
                "example.org/o",
            ][..],
        ),
        (
            "an OWL 2 QL clash of the schema alone",
            Owl2Ql,
            THING_EMPTY_IN_G2.to_owned(),
            &["OWL 2 QL clash: "][..],
            &["cax-", ", at"][..],
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let config = StoreConfig {
            gates_undecided: UndecidedPolicy::Refuse,
            ..StoreConfig::on_disk(dir.path())
        };
        let config = config.with_ql_consistency(QlConsistency::On);
        let start = |policy| {
            let reasoner = ReasonerConfig::for_mode(mode);
            test_state_with_store_config(config.clone(), policy, reasoner)
        };
        unreasoned(start(PolicyConfig::default())?.store(), &data);
        let (log, guard) = Log::start();
        let state = start(crate::access_control_tests::policy_of(ONE_GRAPH)?)?;
        drop(guard);
        assert!(state.store().is_quarantined(), "setup: {what}");
        let lines = log.lines();
        let told = lines.len() == 1
            && lines[0].contains("in quarantine")
            && lines[0].contains("first_contradiction=")
            && named.iter().all(|text| lines[0].contains(text))
            && !unnamed.iter().any(|text| lines[0].contains(text));
        if !told {
            wrong.push(format!("{what}: {lines:#?}"));
        }
        let app = crate::support::build_app(state.clone());
        let reader = format!(
            "Bearer {}",
            crate::access_control_tests::token(&["nrese.read", "one"])
        );
        let asked = [
            (Method::GET, "/readyz", None),
            (Method::GET, "/api/v1/health", None),
            (Method::GET, "/dataset/info", None),
            (
                Method::POST,
                "/dataset/query",
                Some("SELECT * WHERE { ?s ?p ?o }"),
            ),
        ];
        for (method, path, query) in asked {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", &reader)
                .header("content-type", "application/sparql-query")
                .body(query.map_or_else(Body::empty, Body::from))?;
            let answer = body_text(app.clone().oneshot(request).await?).await?;
            let hidden = [
                "cax-dw",
                "cax-adc",
                "OWL 2 QL clash",
                "example.org/x",
                "example.org/y",
                "example.org/z",
            ];
            if let Some(shown) = hidden.iter().find(|text| answer.contains(*text)) {
                wrong.push(format!("{what}: {path} shows {shown}: {answer}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/ops/server-setup.md, the start): the contradiction a quarantine's line names
/// (here a datatype check's, which names its terms) is at most 2,000 bytes of it, cut at a
/// character's end and marked, and a line break in one of its literals starts no line of the
/// log.
#[test]
fn a_named_contradiction_is_bounded_and_on_one_line() -> TestResult {
    let long = "ä".repeat(500_000);
    let mut wrong = Vec::new();
    for (what, literal, named) in [
        ("a literal of a megabyte", long.as_str(), "ää…"),
        (
            "a literal with a line break",
            r"one\nERROR two",
            "ERROR two",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let start = || {
            let config = StoreConfig::on_disk(dir.path());
            let reasoner = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
            test_state_with_store_config(config, PolicyConfig::default(), reasoner)
        };
        // A string where the property's range is the integers: `dt-not-type`.
        let data = format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
            INSERT DATA {{
                <http://example.org/d> <http://www.w3.org/2000/01/rdf-schema#range> xsd:integer .
                <http://example.org/x> <http://example.org/d> \"{literal}\" }}"
        );
        unreasoned(start()?.store(), &data);
        let (log, guard) = Log::start();
        let state = start()?;
        drop(guard);
        assert!(state.store().is_quarantined(), "setup: {what}");
        let lines = log.lines();
        let told = lines.len() == 1
            && lines[0].contains("dt-not-type")
            && lines[0].contains(named)
            && lines[0].len() < 3_000;
        if !told {
            let shown: Vec<&str> = lines
                .iter()
                .map(|line| &line[..line.floor_char_boundary(3_000)])
                .collect();
            wrong.push(format!("{what}: {} line(s): {shown:#?}", lines.len()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
