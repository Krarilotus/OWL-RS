//! The product's own routes answer the deepest queries and updates the parser accepts, on
//! threads whose stack the product sets: the command line's `query` and `print-query`, and
//! the server's query, EXPLAIN and update, and its SHACL validation of a commit, with
//! `RUST_MIN_STACK` set below the default. Release builds only: the frames are the release
//! build's.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nrese_sparql_syntax::SparqlParser;

use super::upgrade_tests::{Process, Server, configure};

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// The longest one command may take, its inferences brought up to date first.
const COMMAND: Duration = Duration::from_secs(300);

/// A thread stack below std's default, for the server's environment.
const SMALL_STACK: &str = "524288";

/// Shapes whose length is their nesting.
const NESTED: [&str; 15] = [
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
    "path-nested",
    "parentheses",
    "sum",
];

fn p(i: usize) -> String {
    format!("<http://e/p{}>", i % 7)
}

/// A query of `shape`, `n` deep: a `SELECT *` of a pattern.
fn query(shape: &str, n: usize) -> String {
    let repeat = |f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<String>();
    match shape {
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

/// The deepest query and update of `shape` the parser accepts.
fn deepest_of(shape: &str) -> (String, String) {
    // The tests' own texts, at the limit a request's parser has.
    #[allow(clippy::disallowed_methods)]
    let parser = SparqlParser::new();
    let n = deepest(|n| parser.parse_query(&query(shape, n)).is_ok());
    let m = deepest(|n| parser.parse_update(&update(shape, n)).is_ok());
    (query(shape, n), update(shape, m))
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

/// The command line answers the deepest query of each shape, and prints it or refuses it
/// with its error; neither ends otherwise.
#[test]
#[cfg_attr(debug_assertions, ignore = "the release build's frames")]
fn the_command_line_answers_the_deepest_queries_the_parser_accepts() -> Outcome {
    let dir = tempfile::tempdir()?;
    let config = store(dir.path())?;
    let mut failed = Vec::new();
    for shape in NESTED {
        let (text, _) = deepest_of(shape);
        let file = dir.path().join(format!("{shape}.rq"));
        std::fs::write(&file, &text)?;
        let (status, output) = command(&config, "query", &file)?;
        if !status.success() {
            failed.push(format!("query, {shape}: {status}\n{output}"));
        }
        // Over a constant predicate, which `print-query` prints.
        std::fs::write(&file, text.replace("?q", "<http://e/p0>"))?;
        let (status, output) = command(&config, "print-query", &file)?;
        if !matches!(status.code(), Some(0..=2)) {
            failed.push(format!("print-query, {shape}: {status}\n{output}"));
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
        let (text, update) = deepest_of(shape);
        let at = |error: Box<dyn std::error::Error>| format!("{shape}: {error}");
        server.query("nrese", &text).await.map_err(at)?;
        server.explain("nrese", &text, "true").await.map_err(at)?;
        server.explain("nrese", &text, "plan").await.map_err(at)?;
        server.update("nrese", &update).await.map_err(at)?;
    }
    Ok(())
}

/// A shape on every `<http://e/T>` whose SPARQL constraint is the deepest query of `shape`
/// the parser accepts, about `$this`: an update into the shapes graph.
fn shape_of(shape: &str) -> String {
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
    format!(
        "INSERT DATA {{ GRAPH <http://rdf4j.org/schema/rdf4j#SHACLShapeGraph> {{ \
         <http://e/S> a <{SH}NodeShape> ; <{SH}targetClass> <http://e/T> ; \
         <{SH}sparql> [ a <{SH}SPARQLConstraint> ; <{SH}select> \"{}\" ] }} }}",
        constraint(n)
    )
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
    server.update("nrese", &shape_of("optional")).await?;
    let nodes: String = (0..100)
        .map(|i| {
            format!(
                "<http://e/n{i}> a <http://e/T> ; {} <http://e/n{}> . ",
                p(i),
                (i + 1) % 100
            )
        })
        .collect();
    let status = server
        .update_status("nrese", &format!("INSERT DATA {{ {nodes} }}"))
        .await?;
    if !status.is_client_error() {
        return Err(format!("the commit: {status}\n{}", server.output()).into());
    }
    server
        .query("nrese", "SELECT * WHERE { ?s ?q ?o } LIMIT 1")
        .await?;
    Ok(())
}
