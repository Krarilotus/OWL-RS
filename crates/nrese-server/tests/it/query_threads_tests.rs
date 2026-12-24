//! The product's own routes answer the deepest queries and updates the parser accepts, on
//! threads whose stack the product sets: the command line's `query` and `print-query`, and
//! the server's query, EXPLAIN and update, and its SHACL validation of a commit, with
//! `RUST_MIN_STACK` set below the default. What each shape takes through those routes stays
//! within the figures the threads are sized by (`nrese_server::threads`), measured to the
//! stack's step in processes of their own. And the server starts on a first thread of the
//! stack Windows gives one, from the deepest of what its start reads. Release builds only:
//! the frames are the release build's.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nrese_reasoner::UserRules;
use nrese_sparql_syntax::SparqlParser;

use super::upgrade_tests::{Process, Server, configure};

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// The longest one command may take, its inferences brought up to date first.
const COMMAND: Duration = Duration::from_secs(300);

/// A thread stack below std's default, for the server's environment.
const SMALL_STACK: &str = "524288";

/// Shapes whose length is their nesting.
const NESTED: [&str; 16] = [
    "bind-triples",
    "optional",
    "minus",
    "lateral",
    "lateral-nested",
    "groups-nested",
    "optional-nested",
    "union-nested",
    "exists-nested",
    "exists-correlated",
    "graph-nested",
    "subquery-nested",
    "limit-nested",
    "path-nested",
    "parentheses",
    "sum",
];

/// The shape `limit-nested` in a store without a result cache: each level is evaluated by another
/// way than through one.
const UNCACHED: &str = "limit-nested-uncached";

/// The nested shapes a `SERVICE` is asked in the innermost level of (see [`query`]).
const FEDERATED: [&str; 11] = [
    "service in optional",
    "service in minus",
    "service in lateral",
    "service in groups-nested",
    "service in optional-nested",
    "service in union-nested",
    "service in exists-nested",
    "service in graph-nested",
    "service in subquery-nested",
    "service in limit-nested",
    "service in lateral-nested",
];

/// The endpoint those shapes name; the probe puts its own in its place.
const ENDPOINT: &str = "http://service.invalid/sparql";

fn p(i: usize) -> String {
    format!("<http://e/p{}>", i % 7)
}

/// Shapes whose length is not their nesting.
const LONG: [&str; 9] = [
    "union",
    "groups",
    "and",
    "or",
    "sequence",
    "alternative",
    "values",
    "bind",
    "select",
];

/// A query of `shape`, `n` deep or long; a nested one is a `SELECT *` of a pattern. `service in`
/// a nested shape: that one with a `SERVICE` in its innermost level, the innermost braces or,
/// of parts one after the other, the first of them.
fn query(shape: &str, n: usize) -> String {
    if let Some(shape) = shape.strip_prefix("service in ") {
        let text = query(shape, n);
        let innermost = match shape.ends_with("-nested") {
            true => {
                let opened = text.rfind('{').expect("the innermost braces");
                opened + text[opened..].find('}').expect("their end")
            }
            false => text.find("?s ?q ?o").expect("the first part"),
        };
        let (before, after) = text.split_at(innermost);
        return format!("{before} SERVICE <{ENDPOINT}> {{ ?s ?q ?deep }} {after}");
    }
    let repeat = |f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
    let joined = |f: &dyn Fn(usize) -> String, by: &str| (0..n).map(f).collect::<Vec<_>>().join(by);
    match shape {
        "union" => format!(
            "SELECT * WHERE {{ {} }}",
            joined(&|i| format!("{{ ?s {} ?o }}", p(i)), " UNION ")
        ),
        "groups" => format!(
            "SELECT ?s WHERE {{ {} }} LIMIT 1",
            repeat(&|i| format!("{{ ?s {} ?o{i} FILTER(?s != <http://e/x{i}>) }} ", p(i)))
        ),
        "and" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}) }}",
            joined(&|i| format!("?o != {i}"), " && ")
        ),
        "or" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}) }}",
            joined(&|i| format!("?o = {i}"), " || ")
        ),
        "sequence" => format!("SELECT * WHERE {{ ?s ({})? ?o }}", joined(&p, "/")),
        "alternative" => format!("SELECT * WHERE {{ ?s {} ?o }}", joined(&p, "|")),
        "values" => format!(
            "SELECT * WHERE {{ ?s ?q ?o VALUES ?q {{ {} }} }}",
            joined(&p, " ")
        ),
        "bind" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("BIND({i} AS ?b{i}) "))
        ),
        "select" => format!(
            "SELECT ?s {} WHERE {{ ?s ?q ?o }}",
            repeat(&|i| format!("(?o AS ?o{i}) "))
        ),
        "bind-triples" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("BIND({i} AS ?b{i}) ?s {} ?o{i} . ", p(i)))
        ),
        "optional" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("OPTIONAL {{ ?s {} ?o{i} }} ", p(i)))
        ),
        "minus" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!("MINUS {{ ?s {} ?x{i} }} ", p(i)))
        ),
        "lateral" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            repeat(&|i| format!(
                "LATERAL {{ SELECT ?s ?l{i} WHERE {{ ?s {} ?l{i} }} LIMIT 1 }} ",
                p(i)
            ))
        ),
        "lateral-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {}{}}}",
            repeat(&|i| format!("LATERAL {{ SELECT * WHERE {{ ?s {} ?l{i} ", p(i))),
            "} } ".repeat(n)
        ),
        "groups-nested" => format!(
            "SELECT * WHERE {} ?s ?q ?o {}",
            "{ ".repeat(n),
            "} ".repeat(n)
        ),
        "optional-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "OPTIONAL { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        "union-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "{ ?s ?q ?o } UNION { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        "exists-nested" => format!(
            "SELECT * WHERE {{ ?s ?q ?o {} }}",
            "FILTER EXISTS { ?s ?q ?o ".repeat(n) + &"} ".repeat(n)
        ),
        // Each level reads the variable the level around it binds.
        "exists-correlated" => format!(
            "SELECT * WHERE {{ ?s ?q ?o0 {}{}}}",
            repeat(&|i| format!("FILTER EXISTS {{ ?o{i} {} ?o{} ", p(i), i + 1)),
            "} ".repeat(n)
        ),
        "graph-nested" => format!(
            "SELECT * WHERE {{ {} ?s ?q ?o {} }}",
            "GRAPH ?g { ".repeat(n),
            "} ".repeat(n)
        ),
        "subquery-nested" => format!(
            "SELECT * WHERE {{ {} ?s ?q ?o {} }}",
            "{ SELECT * WHERE { ".repeat(n),
            "} } ".repeat(n)
        ),
        "limit-nested" | UNCACHED => format!(
            "SELECT * WHERE {{ {} ?s ?q ?o {} }}",
            "{ SELECT * WHERE { ".repeat(n),
            "} LIMIT 9 } ".repeat(n)
        ),
        // Sequences and alternatives in turn, each holding the next.
        "path-nested" => format!(
            "SELECT * WHERE {{ ?s {}{}{} ?o }}",
            repeat(&|i| format!("({} {} ", p(i), if i % 2 == 0 { '/' } else { '|' })),
            p(n),
            ")".repeat(n)
        ),
        "parentheses" => format!(
            "SELECT * WHERE {{ ?s ?q ?o FILTER({}?o{}) }}",
            "(".repeat(n),
            ")".repeat(n)
        ),
        "sum" => format!(
            "SELECT * WHERE {{ ?s ?q ?o BIND(1{} AS ?sum) }}",
            " + 1".repeat(n)
        ),
        other => panic!("no shape {other}"),
    }
}

/// [`query`]'s pattern under an INSERT.
fn update(shape: &str, n: usize) -> String {
    let text = query(shape, n);
    let pattern = text
        .strip_prefix("SELECT * WHERE ")
        .expect("a SELECT * of a pattern");
    format!("INSERT {{ ?s <http://e/seen> true }} WHERE {pattern}")
}

/// The largest `n` that `accepts`, which accepts every `n` up to it.
fn deepest(accepts: impl Fn(usize) -> bool) -> usize {
    let (mut accepted, mut refused) = (0, 1);
    while accepts(refused) {
        (accepted, refused) = (refused, refused * 2);
        assert!(refused <= 1 << 16, "accepted at {accepted}");
    }
    while refused - accepted > 1 {
        let middle = (accepted + refused) / 2;
        if accepts(middle) {
            accepted = middle;
        } else {
            refused = middle;
        }
    }
    accepted
}

/// The deepest query and update of `shape` the parser accepts, and the larger of their
/// lengths.
fn deepest_of(shape: &str) -> (String, String, usize) {
    // The tests' own texts, at the limit a request's parser has.
    #[allow(clippy::disallowed_methods)]
    let parser = SparqlParser::new();
    let n = deepest(|n| parser.parse_query(&query(shape, n)).is_ok());
    let m = deepest(|n| parser.parse_update(&update(shape, n)).is_ok());
    (query(shape, n), update(shape, m), n.max(m))
}

/// Five subjects, each with an edge of each of seven predicates, as N-Triples.
fn data() -> String {
    let mut text = String::new();
    for s in 0..5 {
        for i in 0..7 {
            text.push_str(&format!(
                "<http://e/s{s}> <http://e/p{i}> <http://e/s{}> .\n",
                (s + i) % 5
            ));
        }
    }
    text
}

/// An endpoint whose every answer holds one value: a triple term as deep as a store may hold.
fn deep_endpoint() -> std::io::Result<String> {
    let iri = |name: &str| format!(r#"{{"type":"uri","value":"http://e/{name}"}}"#);
    let levels = nrese_rdf::MAX_TRIPLE_TERM_DEPTH;
    let (subject, predicate) = (iri("s"), iri("p"));
    let term = format!(
        r#"{{"type":"triple","value":{{"subject":{subject},"predicate":{predicate},"object":"#
    )
    .repeat(levels)
        + &iri("o")
        + &"}}".repeat(levels);
    let answer =
        format!(r#"{{"head":{{"vars":["deep"]}},"results":{{"bindings":[{{"deep":{term}}}]}}}}"#);
    let head =
        "HTTP/1.1 200 OK\r\ncontent-type: application/sparql-results+json\r\ncontent-length: ";
    super::federation_tests::canned(format!("{head}{}\r\n\r\n{answer}", answer.len()).into())
}

/// An on-disk store in `dir` holding [`data`]: its configuration.
fn store(dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let config = configure(dir, &dir.join("data"))?;
    let file = dir.join("data.nt");
    std::fs::write(&file, data())?;
    let (status, output) = command(&config, "load", &file)?;
    assert!(status.success(), "load: {status}\n{output}");
    Ok(config)
}

/// `nrese-server SUBCOMMAND --config CONFIG --file FILE` to its end: its status and output.
fn command(
    config: &Path,
    subcommand: &str,
    file: &Path,
) -> Result<(std::process::ExitStatus, String), Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nrese-server"));
    command.arg(subcommand).arg("--config").arg(config);
    if subcommand == "load" {
        command.arg(file);
    } else {
        command.arg("--file").arg(file);
    }
    Process::spawn(command.env("RUST_LOG", "warn"))?.finish(COMMAND)
}

/// `nrese-server print-query --config CONFIG --file FILE` to its end, logging errors only:
/// its status, standard output and standard error.
fn print(
    config: &Path,
    file: &Path,
) -> Result<(std::process::ExitStatus, String, String), Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nrese-server"));
    command.arg("print-query").arg("--config").arg(config);
    command.arg("--file").arg(file);
    Process::spawn(command.env("RUST_LOG", "error"))?.finish_apart(COMMAND)
}

/// The command line answers the deepest query of each shape, and prints it (exit 0) or says
/// why it can't be printed without reasoning (exit 2).
#[test]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
fn the_command_line_answers_the_deepest_queries_the_parser_accepts() -> Outcome {
    let dir = tempfile::tempdir()?;
    let config = store(dir.path())?;
    // The tests' own reading of what `print-query` prints, at a request's limit.
    #[allow(clippy::disallowed_methods)]
    let parser = SparqlParser::new();
    let mut failed = Vec::new();
    for shape in NESTED {
        let (text, _, _) = deepest_of(shape);
        let file = dir.path().join(format!("{shape}.rq"));
        std::fs::write(&file, &text)?;
        let (status, output) = command(&config, "query", &file)?;
        if !status.success() {
            failed.push(format!("query, {shape}: {status}\n{output}"));
        }
        // Over a constant predicate, which `print-query` prints.
        std::fs::write(&file, text.replace("?q", "<http://e/p0>"))?;
        let (status, stdout, stderr) = print(&config, &file)?;
        let printed = match status.code() {
            // The header, then a query the parser reads back, and no error.
            Some(0) => {
                stderr.is_empty()
                    && stdout.split_once('\n').is_some_and(|(header, query)| {
                        header.starts_with("# NRESE completeness: ")
                            && parser.parse_query(query).is_ok()
                    })
            }
            Some(2) => stderr.starts_with("not expressible in SPARQL 1.1 without reasoning:\n"),
            _ => false,
        };
        if !printed {
            failed.push(format!(
                "print-query, {shape}: {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    Ok(())
}

/// The server answers the deepest query of each shape, its EXPLAIN run and planned, and the
/// deepest update, on the threads it starts with a small `RUST_MIN_STACK` in its environment.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
async fn the_server_answers_them_whatever_stack_its_environment_sets() -> Outcome {
    let dir = tempfile::tempdir()?;
    let config = store(dir.path())?;
    let server = Server::start_with(&config, &[("RUST_MIN_STACK", SMALL_STACK)]).await?;
    for shape in NESTED {
        let (text, update, _) = deepest_of(shape);
        let at = |error: Box<dyn std::error::Error>| format!("{shape}: {error}");
        server.query("nrese", &text).await.map_err(at)?;
        server.explain("nrese", &text, "true").await.map_err(at)?;
        server.explain("nrese", &text, "plan").await.map_err(at)?;
        server.update("nrese", &update).await.map_err(at)?;
    }
    Ok(())
}

/// The SHACL fixture's constraint: the deepest query of this shape.
const CONSTRAINED: &str = "optional";

/// A shape `<http://e/S>` on every `<http://e/T>` whose SPARQL constraint is the deepest
/// query of `shape` the parser accepts, about `$this`: an update into the shapes graph, and
/// the constraint's nesting.
fn shape_of(shape: &str) -> (String, usize) {
    const SH: &str = "http://www.w3.org/ns/shacl#";
    let constraint = |n| {
        query(shape, n)
            .replacen("SELECT *", "SELECT $this", 1)
            .replace("?s ", "$this ")
    };
    // The tests' own texts, at the limit a request's parser has.
    #[allow(clippy::disallowed_methods)]
    let parser = SparqlParser::new();
    let n = deepest(|n| parser.parse_query(&constraint(n)).is_ok());
    let update = format!(
        "INSERT DATA {{ GRAPH <http://rdf4j.org/schema/rdf4j#SHACLShapeGraph> {{ \
         <http://e/S> a <{SH}NodeShape> ; <{SH}targetClass> <http://e/T> ; \
         <{SH}sparql> [ a <{SH}SPARQLConstraint> ; <{SH}select> \"{}\" ] }} }}",
        constraint(n)
    );
    (update, n)
}

/// How many focus nodes the SHACL fixture's commit holds.
const FOCUS_NODES: usize = 100;

/// The SHACL fixture's commit: [`FOCUS_NODES`] of `<http://e/T>`, each with an edge, every one
/// a focus node [`shape_of`] reports.
fn focus_nodes() -> String {
    let nodes: String = (0..FOCUS_NODES)
        .map(|i| {
            format!(
                "<http://e/n{i}> a <http://e/T> ; {} <http://e/n{}> . ",
                p(i),
                (i + 1) % FOCUS_NODES
            )
        })
        .collect();
    format!("INSERT DATA {{ {nodes} }}")
}

/// The server validates a commit of a hundred focus nodes, in parallel, against a shape whose
/// SPARQL constraint is the deepest OPTIONAL chain the parser accepts, on the threads it starts
/// with a small `RUST_MIN_STACK` in its environment: the commit is refused with the shape's
/// results, and the server answers after it.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
async fn the_server_validates_a_commit_whatever_stack_its_environment_sets() -> Outcome {
    let dir = tempfile::tempdir()?;
    let config = store(dir.path())?;
    let server = Server::start_with(
        &config,
        &[
            ("RUST_MIN_STACK", SMALL_STACK),
            ("NRESE_SHACL_GATE", "enforce"),
        ],
    )
    .await?;
    server.update("nrese", &shape_of(CONSTRAINED).0).await?;
    let status = server.update_status("nrese", &focus_nodes()).await?;
    if !status.is_client_error() {
        return Err(format!("the commit: {status}\n{}", server.output()).into());
    }
    server
        .query("nrese", "SELECT * WHERE { ?s ?q ?o } LIMIT 1")
        .await?;
    Ok(())
}

/// The stack Windows gives a process's first thread, in KiB; the case below gives Linux's
/// the same.
const FIRST_THREAD_KIB: usize = 1024;

/// A rule whose body nests `n` property lists: `?x :q [ :q [ ... :q :end ] ]`. It derives
/// `?x a :Deep` for the start of a `:q` chain of `n + 1` edges ending at `:end`.
fn rule(n: usize) -> String {
    format!(
        "{{ ?x <http://e/q> {}<http://e/end>{} }} => {{ ?x a <http://e/Deep> }} .\n",
        "[ <http://e/q> ".repeat(n),
        " ]".repeat(n)
    )
}

/// `subject`'s `:q` chain of `n + 1` edges, through IRIs of its own, ending at `:end`.
fn chain(subject: &str, n: usize) -> String {
    let node = |i: usize| match i {
        0 => format!("<http://e/{subject}>"),
        i if i > n => "<http://e/end>".to_owned(),
        i => format!("<http://e/{subject}{i}>"),
    };
    (0..=n)
        .map(|i| format!("{} <http://e/q> {} .\n", node(i), node(i + 1)))
        .collect()
}

/// `subject` `:t` a triple term nested as deep as a store allows.
fn deep_term(subject: &str) -> String {
    let depth = nrese_rdf::MAX_TRIPLE_TERM_DEPTH;
    format!(
        "<http://e/{subject}> <http://e/t> {}<http://e/o>{} .\n",
        "<<( <http://e/s> <http://e/p> ".repeat(depth),
        " )>>".repeat(depth)
    )
}

/// The server for `config`, its first thread's stack [`FIRST_THREAD_KIB`] and `env` set.
async fn start_on_a_small_first_thread(
    config: &Path,
    env: &[(&str, String)],
) -> Result<Server, Box<dyn std::error::Error>> {
    let server = env!("CARGO_BIN_EXE_nrese-server");
    let mut command = if cfg!(windows) {
        Command::new(server)
    } else {
        let mut shell = Command::new("sh");
        shell
            .arg("-c")
            .arg(format!(
                "ulimit -s {FIRST_THREAD_KIB} && exec \"$0\" \"$@\""
            ))
            .arg(server);
        shell
    };
    command.arg("--config").arg(config);
    for (name, value) in env {
        command.env(name, value);
    }
    Server::start_command(&mut command).await
}

/// The server starts on a first thread of 1 MiB from the deepest of what its start reads:
/// the rules the N3 reader accepts both named by its configuration and stored for the
/// default repository, a log to replay and an ontology to preload each holding a triple term
/// at the store's deepest, the inferences to bring up to date over the preload, a stored
/// shape whose SPARQL constraint is the deepest of its shape the parser accepts, pinned
/// queries, the deepest of each nested shape, and a second repository whose inferences it
/// settles again under OWL 2 DL over a chain and a deep term of its own. Then it answers what
/// each put there.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
async fn the_server_starts_on_a_small_first_thread_from_its_deepest_inputs() -> Outcome {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let n = deepest(|n| UserRules::n3("deep.n3", rule(n)).is_ok());
    let rules = dir.path().join("deep.n3");
    std::fs::write(&rules, rule(n))?;
    let ontology = dir.path().join("deep.ttl");
    std::fs::write(&ontology, chain("y", n) + &deep_term("y"))?;
    let mut pins = Vec::new();
    for shape in NESTED {
        let file = dir.path().join(format!("{shape}.rq"));
        std::fs::write(&file, deepest_of(shape).0)?;
        pins.push(file.display().to_string());
    }
    {
        let server = Server::start(&config).await?;
        server.update("nrese", &shape_of(CONSTRAINED).0).await?;
        let stored = "/api/v1/repositories/nrese/rules?name=deep.n3";
        server
            .send_as(reqwest::Method::PUT, stored, "text/n3", &rule(n))
            .await?;
        let data = chain("x", n) + &deep_term("z");
        let statements = "/repositories/nrese/statements";
        server
            .send_as(reqwest::Method::POST, statements, "text/turtle", &data)
            .await?;
        // A repository without reasoning of its own: the restart's OWL 2 DL reasoning is
        // a program it wasn't settled under, so its open settles it again.
        server
            .send(
                reqwest::Method::PUT,
                "/api/v1/repositories/deepdl",
                r#"{"title": "deepdl"}"#,
            )
            .await?;
        let data = chain("w", n) + &deep_term("w");
        server
            .send_as(
                reqwest::Method::POST,
                "/repositories/deepdl/statements",
                "text/turtle",
                &data,
            )
            .await?;
        // Dropped: killed, so its commits are in the log the next start replays.
    }
    let server = start_on_a_small_first_thread(
        &config,
        &[
            ("NRESE_REASONING_MODE", "owl2-dl".to_owned()),
            ("NRESE_REASONING_RULES", rules.display().to_string()),
            ("NRESE_ONTOLOGY_PATH", ontology.display().to_string()),
            ("NRESE_PINNED_QUERIES", pins.join(";")),
        ],
    )
    .await?;
    let view: serde_json::Value =
        serde_json::from_str(&server.get("/api/v1/repositories/deepdl").await?)?;
    assert_eq!(
        view["reasoning"], "owl2-dl",
        "the DL repository's reasoning"
    );
    for (query, answer) in [
        (
            "SELECT ?s WHERE { ?s a <http://e/Deep> }",
            "the DL rule's answer",
        ),
        ("SELECT ?s WHERE { ?s <http://e/t> ?o }", "the DL deep term"),
    ] {
        let rows = server.query("deepdl", query).await?;
        assert_eq!(rows, ["?s", "<http://e/w>"], "{answer}");
    }
    let cache: serde_json::Value =
        serde_json::from_str(&server.get("/api/v1/repositories/nrese/cache").await?)?;
    let pinned: BTreeSet<&str> = cache["pins"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|pin| pin["name"].as_str())
        .collect();
    assert_eq!(pinned, BTreeSet::from(NESTED), "the pins");
    let deep = server
        .query("nrese", "SELECT ?s WHERE { ?s a <http://e/Deep> }")
        .await?;
    assert_eq!(
        deep,
        ["?s", "<http://e/x>", "<http://e/y>"],
        "the rule's answers"
    );
    let terms = server
        .query("nrese", "SELECT ?s WHERE { ?s <http://e/t> ?o }")
        .await?;
    assert_eq!(
        terms,
        ["?s", "<http://e/y>", "<http://e/z>"],
        "the deep terms"
    );
    Ok(())
}

/// The variable that makes [`stack_probe`] a probe: `SHAPE,N,BYTES`, `N` a length or
/// `deepest`, `SHAPE` a shape or [`SHACL`].
const PROBE: &str = "NRESE_THREADS_PROBE";

/// The probe's case for the SHACL fixture: the commit of [`focus_nodes`] validated in
/// parallel against [`shape_of`] [`CONSTRAINED`].
const SHACL: &str = "shacl";

/// The line [`stack_probe`] prints once it has run its whole workload.
const DONE: &str = "stack probe: done";

/// The longest one probe may take.
const PROBE_LIMIT: Duration = Duration::from_secs(120);

/// The step a thread's stack comes in: Windows reserves 64 KiB at a time.
const STEP: usize = if cfg!(windows) { 64 << 10 } else { 4 << 10 };

/// The probe's child: with [`PROBE`] set, its workload on the product's runtime and parallel
/// pool with `BYTES` of stack a thread. For a shape, its query (and its update, at the
/// deepest) through the server's routes, then as the command line runs and prints it, on a
/// thread of `BYTES`, a `SERVICE` in it answered by [`deep_endpoint`]. For [`SHACL`], the fixture's shape stored, then its commit refused with
/// the shape's report. It runs the workload to its end and prints [`DONE`].
#[test]
#[ignore = "run by the_stack_figures_hold"]
fn stack_probe() -> Outcome {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use nrese_reasoner::ReasonerConfig;
    use nrese_server::policy::PolicyConfig;
    use nrese_server::threads;
    use nrese_store::{
        CancellationToken, GateSeverity, ShaclGate, SparqlQueryRequest, StoreConfig,
    };
    use tower::util::ServiceExt;

    let Ok(spec) = std::env::var(PROBE) else {
        return Ok(());
    };
    let [shape, n, bytes] = spec.split(',').collect::<Vec<_>>()[..] else {
        return Err(format!("{PROBE}: {spec}").into());
    };
    let bytes: usize = bytes.parse()?;
    threads::start_parallel_pool(bytes)?;
    let runtime = threads::runtime(bytes)?;
    let mut config = StoreConfig::in_memory();
    if shape == SHACL {
        config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
        config.shacl_reject_results = None;
    }
    if shape == UNCACHED {
        config.query_cache_bytes = 0;
    }
    let state = super::support::test_state_with_store_config(
        config,
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )?;
    let app = crate::support::build_app(state.clone());
    // On a worker of the runtime, as the server takes a request: its status and its answer,
    // read whole.
    let answer = |uri: &str, kind: &str, body: String| -> Result<(StatusCode, String), String> {
        let request = Request::builder()
            .uri(uri)
            .method(Method::POST)
            .header("content-type", kind)
            .body(Body::from(body))
            .map_err(|error| error.to_string())?;
        let app = app.clone();
        runtime
            .block_on(runtime.spawn(async move {
                let response = app.oneshot(request).await.map_err(|e| e.to_string())?;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok((status, String::from_utf8_lossy(&body).into_owned()))
            }))
            .map_err(|error| error.to_string())?
    };
    let send = |uri: &str, kind: &str, body: String| -> Result<(), String> {
        match answer(uri, kind, body)? {
            (status, _) if status.is_success() => Ok(()),
            (status, body) => Err(format!("{status}: {body}")),
        }
    };
    let update = "application/sparql-update";
    if shape == SHACL {
        send("/dataset/update", update, shape_of(CONSTRAINED).0)?;
        let (status, body) = answer("/dataset/update", update, focus_nodes())?;
        refused_by_the_shape(status, &body)?;
        println!("{DONE}");
        return Ok(());
    }
    let (text, deepest) = match n {
        "deepest" => {
            let (text, update, _) = deepest_of(shape);
            (text, Some(update))
        }
        n => (query(shape, n.parse()?), None),
    };
    let (text, deepest) = if FEDERATED.contains(&shape) {
        let endpoint = deep_endpoint()?;
        let federation = nrese_store::FederationConfig {
            allow: vec![endpoint.clone()],
            ..Default::default()
        };
        let client =
            nrese_server::federation::HttpServiceClient::new(federation, runtime.handle().clone())?;
        state
            .store()
            .set_service_client(std::sync::Arc::new(client));
        let named = |text: String| text.replace(ENDPOINT, &endpoint);
        (named(text), deepest.map(named))
    } else {
        (text, deepest)
    };
    let form = |how: &str| serde_urlencoded::to_string([("query", &*text), ("explain", how)]);
    send(
        "/dataset/update",
        update,
        format!("INSERT DATA {{ {} }}", data()),
    )?;
    send("/dataset/query", "application/sparql-query", text.clone())?;
    for how in ["true", "plan"] {
        send(
            "/dataset/query",
            "application/x-www-form-urlencoded",
            form(how)?,
        )?;
    }
    if let Some(deepest) = deepest {
        send("/dataset/update", update, deepest)?;
    }
    let store = state.store();
    threads::on_thread(bytes, move || -> Result<(), String> {
        let prepared = store
            .prepare_query(&SparqlQueryRequest::all(text.clone()))
            .map_err(|error| error.to_string())?;
        store
            .run_query(&prepared, &CancellationToken::new(), std::io::sink())
            .map_err(|error| error.to_string())?;
        // Printed or refused: either ends here.
        let _ = store.print_query(
            &text.replace("?q", "<http://e/p0>"),
            nrese_sparql::ql::PrintForm::Paths,
        );
        Ok(())
    })??;
    println!("{DONE}");
    Ok(())
}

/// A commit's answer is its refusal by the SHACL fixture's shape `<http://e/S>`, every one of
/// [`focus_nodes`] in the report and no other.
fn refused_by_the_shape(status: axum::http::StatusCode, body: &str) -> Result<(), String> {
    let problem: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("{status}: {error}: {body}"))?;
    let results = problem["shacl"]["results"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let focus: BTreeSet<String> = results
        .iter()
        .filter_map(|result| result["focusNode"].as_str().map(str::to_owned))
        .collect();
    let expected: BTreeSet<String> = (0..FOCUS_NODES).map(|i| format!("http://e/n{i}")).collect();
    if status == axum::http::StatusCode::BAD_REQUEST
        && problem["type"] == "https://nrese.dev/problems/shacl-reject"
        && results
            .iter()
            .all(|result| result["sourceShape"] == "http://e/S")
        && focus == expected
    {
        Ok(())
    } else {
        Err(format!("not the shape's refusal: {status}: {body}"))
    }
}

/// The smallest stack, in [`STEP`]s, on which [`stack_probe`] runs `shape` `n` long or deep
/// (`deepest`) to its end, its [`DONE`] line printed, each try in a process of its own.
fn smallest(shape: &str, n: &str) -> Result<usize, Box<dyn std::error::Error>> {
    let fits = |bytes: usize| -> Result<(bool, String), Box<dyn std::error::Error>> {
        let (status, output) = Process::spawn(
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "query_threads_tests::stack_probe",
                    "--ignored",
                    "--nocapture",
                ])
                .env(PROBE, format!("{shape},{n},{bytes}")),
        )?
        .finish(PROBE_LIMIT)?;
        let done = output.lines().any(|line| line.contains(DONE));
        if status.success() && !done {
            return Err(format!("{shape} {n}: the probe ran no workload:\n{output}").into());
        }
        Ok((done && status.success(), output))
    };
    let roomy = 256 << 20;
    let (mut low, mut high) = (STEP, 32 * STEP);
    loop {
        let (fit, output) = fits(high)?;
        if fit {
            break;
        }
        if high == roomy {
            return Err(
                format!("{shape} {n} doesn't run on {} MiB:\n{output}", roomy >> 20).into(),
            );
        }
        (low, high) = (high, (2 * high).min(roomy));
    }
    while high - low > STEP {
        let middle = (low + high) / 2 / STEP * STEP;
        if fits(middle)?.0 {
            high = middle;
        } else {
            low = middle;
        }
    }
    Ok(high)
}

/// What the guard holds each shape to: a base and a figure a level. On Windows, the figures
/// the threads are sized by. On Linux, its own: from the same measurement there, with the
/// same margin on its tightest shape as Windows has, so a growth of the frames that fails
/// on Windows fails on Linux too.
#[cfg(windows)]
const ALLOWANCE: (usize, usize) = (
    nrese_server::threads::STACK_BASE,
    nrese_server::threads::STACK_PER_LEVEL,
);
#[cfg(not(windows))]
const ALLOWANCE: (usize, usize) = (96 << 10, 18_720);

/// The stack each shape takes through the product's routes is within its [`ALLOWANCE`]: a
/// nested shape at the deepest the parser accepts, and the SHACL fixture's commit, within the
/// base and a level's figure for each level; a long one at 2,000 within the base, and no more
/// at 2,000 than at 500 but for a step. One figure a level serves every shape: the guard fails
/// when any shape's need passes its allowance. A shape with a `SERVICE` innermost, answered with
/// the deepest term a store may hold, fits a thread as the product sizes it.
#[test]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
fn the_stack_figures_hold() -> Outcome {
    let (base, per_level) = ALLOWANCE;
    let kib = |bytes: usize| bytes >> 10;
    let mut over = Vec::new();
    eprintln!(
        "threads: {} KiB; allowance: base {} KiB, {} B a level",
        kib(nrese_server::threads::QUERY_STACK),
        kib(base),
        per_level
    );
    let mut nested: Vec<(&str, usize)> = NESTED
        .iter()
        .map(|shape| (*shape, deepest_of(shape).2))
        .collect();
    nested.push((UNCACHED, deepest_of(UNCACHED).2));
    nested.push((SHACL, shape_of(CONSTRAINED).1));
    for (shape, levels) in nested {
        let (taken, figure) = (smallest(shape, "deepest")?, base + levels * per_level);
        eprintln!(
            "{shape}: {levels} levels, {} KiB of {} KiB",
            kib(taken),
            kib(figure)
        );
        if taken > figure {
            over.push(format!(
                "{shape}: {} KiB, over {} KiB",
                kib(taken),
                kib(figure)
            ));
        }
    }
    for shape in FEDERATED {
        let levels = deepest_of(shape).2;
        assert!(levels > 50, "{shape}: {levels} levels, so not nested");
        let (taken, thread) = (
            smallest(shape, "deepest")?,
            nrese_server::threads::QUERY_STACK,
        );
        eprintln!(
            "{shape}: {levels} levels, {} KiB of {} KiB",
            kib(taken),
            kib(thread)
        );
        if taken > thread {
            over.push(format!(
                "{shape}: {} KiB, over {} KiB",
                kib(taken),
                kib(thread)
            ));
        }
    }
    for shape in LONG {
        let (short, long) = (smallest(shape, "500")?, smallest(shape, "2000")?);
        eprintln!(
            "{shape}: {} KiB at 500, {} KiB at 2,000",
            kib(short),
            kib(long)
        );
        if long > base || long > short + STEP {
            over.push(format!(
                "{shape}: {} KiB at 500, {} KiB at 2,000, over {} KiB or growing",
                kib(short),
                kib(long),
                kib(base)
            ));
        }
    }
    assert!(over.is_empty(), "{}", over.join("\n"));
    Ok(())
}
