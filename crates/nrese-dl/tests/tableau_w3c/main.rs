//! The W3C OWL 2 test cases of species DL under the direct semantics, through the
//! hypertableau (docs/design/owl2-dl.md §6's gate): consistency and inconsistency tests
//! directly, positive and negative entailment tests as the (un)satisfiability of the
//! premise with each case of the conclusion's negation.
//!
//! - The suite: `.cache/owl-test/all.rdf` (scripts/fetch-w3c-tests.sh) or the file
//!   `NRESE_W3C_OWL_TESTS` points to; skipped without it unless `NRESE_W3C_REQUIRED`.
//! - Documents are read with their `owl:imports` closure, from the documents the suite
//!   gives for import (`test:importedOntologyIRI`); an import it doesn't give is
//!   `not-run`. A role without an RDF/XML document, or whose RDF/XML can't be read, is
//!   read from its functional-syntax one (`nrese_owl::read_functional`).
//! - A conclusion's assertions about anonymous individuals are an existential: each
//!   tree of them is rolled up into a class expression (`rollup`).
//! - `NRESE_W3C_SWITCHES` (`no-disjunct-learning`, `full-blocking`,
//!   `no-lazy-definitions`, `no-complements`, comma-separated)
//!   switches optimisations off, for A/B runs.
//! - Every test ends as `pass`, `wrong`, or not decided with the reason (`unsupported`,
//!   `gave-up`, `not-run`). A wrong answer fails the run; the rest is reported by test
//!   type and fragment. `NRESE_W3C_OUT` names a TSV file for the per-test results.
//! - Known wrong answers are listed in `expected-wrong.txt` with their cause; the run
//!   fails on any other wrong answer, and on a listed one that is no longer wrong.
//! - Tests whose expected answer is wrong under the direct semantics are listed in
//!   `disputed.txt` with a witness model (checked by `disputed_witnesses_are_models`);
//!   they are counted apart, and the run fails if one of them changes its answer.
//! - Tests documented as over budget are listed in `over-budget.txt` with their cause; they
//!   run on a small budget.
//! - Every test of species DL is decided except those listed in `undecided.txt`, each with its
//!   reason (docs/plan/2026-10-05-v2-merge-checklist.md §4, the DL scope). A listed test is one
//!   whose source text breaks OWL 2 DL though the manifest marks it DL. The run fails on an
//!   open test not listed there, and on a listed one that is decided. Not checked where
//!   `NRESE_W3C_SWITCHES` or a budget variable changes the configuration.

mod negate;
mod rdf;
mod rollup;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use nrese_dl::tableau::{Answer, Config, Features, Outcome, consistency};
use nrese_owl::{Axiom, ClassExpr, ExprId, Ontology, Term};
use nrese_rdf::{NamedOrBlankNode, Term as RdfTerm};

use negate::{Negator, import};
use rdf::{Table, parse_rdf_xml};

const TEST: &str = "http://www.w3.org/2007/OWL/testOntology#";
const EXPECTED_WRONG: &str = include_str!("expected-wrong.txt");
const DISPUTED: &str = include_str!("disputed.txt");
const OVER_BUDGET: &str = include_str!("over-budget.txt");
const UNCERTIFIED: &str = include_str!("uncertified.txt");
const FULL_WRONG: &str = include_str!("full-wrong.txt");
const UNDECIDED: &str = include_str!("undecided.txt");

thread_local! {
    /// Set while a test of `over-budget.txt` runs: [`config`] gives it a small budget.
    static SMALL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The lines of a list: `(id, rest)`.
fn listed(text: &str) -> Vec<(&str, &str)> {
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (id, rest) = l.split_once('\t').unwrap_or((l, ""));
            (id.trim(), rest.trim())
        })
        .collect()
}

fn suite_path() -> PathBuf {
    std::env::var_os("NRESE_W3C_OWL_TESTS").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.cache/owl-test/all.rdf"),
        PathBuf::from,
    )
}

/// The test cases' text. Without the file a test skips, saying so, or fails where the data is
/// required (`NRESE_W3C_REQUIRED` set and not empty).
fn suite_text() -> Option<String> {
    let path = suite_path();
    let text = std::fs::read_to_string(&path).ok();
    if text.is_none() {
        assert!(
            std::env::var_os("NRESE_W3C_REQUIRED").is_none_or(|v| v.is_empty()),
            "the W3C OWL 2 test cases are required: {}",
            path.display()
        );
        eprintln!(
            "skipped: no {} (scripts/fetch-w3c-tests.sh)",
            path.display()
        );
    }
    text
}

#[derive(Debug, Default, Clone)]
struct Case {
    name: String,
    dl: bool,
    direct: bool,
    types: Vec<String>,
    /// By role: `Premise`, `Conclusion`, `NonConclusion`, `Input`.
    documents: HashMap<String, String>,
    /// The same roles' functional-syntax documents.
    functional: HashMap<String, String>,
    /// `test:importedOntologyIRI`, of an imported document.
    iri: Option<String>,
    /// Every document the suite gives for import, by ontology IRI (`test:importedOntology`
    /// lists them per case, not always all a case's premise imports).
    imports: HashMap<String, String>,
}

/// How a test ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Pass,
    Wrong(String),
    Open(String),
}

/// The suite's configuration: a test is bounded by branch points and merges (per variant
/// of the portfolio; `NRESE_W3C_BRANCH_POINTS`, `NRESE_W3C_MERGES`), nodes and memory,
/// never by the clock, so its answer is the same on every machine (DL-203 needs 325 k
/// branch points of its plain clauses; DL-906 merges far more than it branches). The clock (`NRESE_W3C_TIMEOUT`, seconds) is only
/// a safety net. `NRESE_W3C_SWITCHES` names optimisations to switch off, for A/B runs.
fn config() -> Config {
    let number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let off = std::env::var("NRESE_W3C_SWITCHES").unwrap_or_default();
    let off = |name: &str| off.split(',').any(|s| s.trim() == name);
    let small = SMALL.with(std::cell::Cell::get);
    Config {
        max_nodes: if small {
            Some(500)
        } else {
            Config::default().max_nodes
        },
        max_branch_points: Some(number("NRESE_W3C_BRANCH_POINTS", 1_000_000)),
        max_merges: Some(if small {
            1_000
        } else {
            number("NRESE_W3C_MERGES", 20_000)
        }),
        timeout: Some(Duration::from_secs(number("NRESE_W3C_TIMEOUT", 600))),
        max_memory: Some(2 << 30),
        disjunct_learning: !off("no-disjunct-learning"),
        incremental_blocking: !off("full-blocking"),
        lazy_definitions: !off("no-lazy-definitions"),
        complements: !off("no-complements"),
        ..Config::default()
    }
}

fn open_reason(a: &Answer) -> String {
    match a {
        Answer::Unsupported(why) => format!("unsupported: {why}"),
        Answer::GaveUp(why) => format!("gave-up: {why}"),
        other => format!("{other:?}"),
    }
}

/// A short class of the reason (for the tally).
fn reason_class(why: &str) -> String {
    if why.contains("data") || why.contains("datatype") {
        "datatypes".into()
    } else if why.contains("keys") {
        "keys".into()
    } else if why.contains("NI rule") {
        "NI rule".into()
    } else if ["time", "node", "branch-point", "merge"]
        .iter()
        .any(|kind| why.contains(&format!("{kind} budget")))
    {
        "budget".into()
    } else if why.starts_with("not-run") {
        why.split(':').take(2).collect::<Vec<_>>().join(":")
    } else {
        why.chars().take(60).collect()
    }
}

/// Entailment of `conclusion` by `premise`: `Some(true)` if every case of every axiom's
/// negation is inconsistent, `Some(false)` if one is consistent, else why not.
fn entailed(
    premise: &Ontology,
    conclusion: &Ontology,
    table: &Table,
    features: &mut Features,
) -> Result<bool, String> {
    let mut open: Option<String> = None;
    let anonymous: Vec<&Axiom> = conclusion
        .axioms
        .iter()
        .filter(|a| axiom_mentions_blank(a, table))
        .collect();
    if !anonymous.is_empty() {
        let mut o = premise.clone();
        o.data.extend(&conclusion.data);
        match rollup::roll_up(conclusion, &anonymous, |t| table.is_blank(t), &mut o) {
            Err(why) => {
                open.get_or_insert(why);
            }
            Ok(groups) => {
                for c in groups {
                    // Some individual is a `c` iff `⊤ ⊑ ¬c` is inconsistent with the premise.
                    let mut test = o.clone();
                    let thing = ExprId(test.classes.intern(ClassExpr::Thing));
                    let not = ExprId(test.classes.intern(ClassExpr::Not(c)));
                    test.axioms.push(Axiom::SubClassOf(thing, not));
                    test.sources.push(Vec::new());
                    let out: Outcome = consistency(&test, &config());
                    merge_features(features, out.features);
                    match out.answer {
                        Answer::Inconsistent => {}
                        Answer::Consistent => return Ok(false),
                        other => {
                            open.get_or_insert(open_reason(&other));
                        }
                    }
                }
            }
        }
    }
    for axiom in &conclusion.axioms {
        if axiom_mentions_blank(axiom, table) {
            continue;
        }
        let mut o = premise.clone();
        o.data.extend(&conclusion.data);
        let imported = import(conclusion, axiom, &mut o);
        let Some(cases) = Negator::new(&mut o).cases(&imported) else {
            open.get_or_insert(format!(
                "not-run: no reduction for {}",
                format!("{axiom:?}").split('(').next().unwrap_or("")
            ));
            continue;
        };
        for case in cases {
            let mut test = o.clone();
            for a in case {
                test.axioms.push(a);
                test.sources.push(Vec::new());
            }
            let out: Outcome = consistency(&test, &config());
            merge_features(features, out.features);
            match out.answer {
                Answer::Inconsistent => {}
                Answer::Consistent => return Ok(false),
                other => {
                    open.get_or_insert(open_reason(&other));
                }
            }
        }
    }
    match open {
        Some(why) => Err(why),
        None => Ok(true),
    }
}

fn axiom_mentions_blank(axiom: &Axiom, table: &Table) -> bool {
    let b = |t: &Term| table.is_blank(*t);
    match axiom {
        Axiom::ClassAssertion(_, a) => b(a),
        Axiom::ObjectPropertyAssertion(_, x, y)
        | Axiom::NegativeObjectPropertyAssertion(_, x, y) => b(x) || b(y),
        Axiom::SameIndividual(xs) | Axiom::DifferentIndividuals(xs) => xs.iter().any(b),
        Axiom::DataPropertyAssertion(_, x, _) | Axiom::NegativeDataPropertyAssertion(_, x, _) => {
            b(x)
        }
        _ => false,
    }
}

fn merge_features(into: &mut Features, f: Features) {
    into.inverses |= f.inverses;
    into.numbers |= f.numbers;
    into.nominals |= f.nominals;
    into.disjunctions |= f.disjunctions;
    into.datatypes |= f.datatypes;
    into.weakened |= f.weakened;
}

fn fragment(f: &Features) -> String {
    let mut s = String::from("AL");
    if f.disjunctions {
        s.push('C');
    }
    if f.inverses {
        s.push('I');
    }
    if f.nominals {
        s.push('O');
    }
    if f.numbers {
        s.push('Q');
    }
    if f.datatypes {
        s.push_str("(D)");
    }
    if f.weakened {
        s.push_str("(D/keys)");
    }
    s
}

/// The ontology of a case's document of one of `roles` (the first it has): from RDF/XML,
/// else (or where the RDF/XML can't be read) from the functional syntax; `None` if it has
/// none.
fn document(case: &Case, roles: &[&str], table: &mut Table) -> Option<Result<Ontology, String>> {
    let functional = roles.iter().find_map(|r| case.functional.get(*r));
    if let Some(text) = roles.iter().find_map(|r| case.documents.get(*r)) {
        return Some(match (table.ontology(text, &case.imports), functional) {
            (Err(_), Some(text)) => table.functional(text),
            (read, _) => read,
        });
    }
    Some(table.functional(functional?))
}

fn run_case(case: &Case, kind: &str) -> (Verdict, Features) {
    let mut features = Features::default();
    let mut table = Table::default();
    let premise = match document(case, &["Premise", "Input"], &mut table) {
        None => return (Verdict::Open("not-run: no premise".into()), features),
        Some(Err(why)) => return (Verdict::Open(format!("not-run: {why}")), features),
        Some(Ok(o)) => o,
    };
    if std::env::var_os("NRESE_W3C_DUMP").is_some() {
        for a in &premise.axioms {
            eprintln!("  premise: {}", premise.functional(a, &|t| table.name(t)));
        }
        eprintln!("  diagnostics: {:?}", premise.diagnostics);
        let n = nrese_owl::normalise(&premise);
        eprintln!(
            "  unsupported: {:?}; {} clauses",
            n.unsupported,
            n.clauses.len()
        );
    }
    let verdict = match kind {
        "ConsistencyTest" | "InconsistencyTest" => {
            let out = consistency(&premise, &config());
            if std::env::var_os("NRESE_W3C_TRACE").is_some() {
                eprintln!("  {:?} {}", out.answer, out.telemetry);
            }
            features = out.features;
            let expected = if kind == "ConsistencyTest" {
                Answer::Consistent
            } else {
                Answer::Inconsistent
            };
            match out.answer {
                a if a == expected => Verdict::Pass,
                a @ (Answer::Consistent | Answer::Inconsistent) => {
                    Verdict::Wrong(format!("answered {a:?}"))
                }
                other => Verdict::Open(open_reason(&other)),
            }
        }
        _ => {
            let positive = kind == "PositiveEntailmentTest";
            let role = if positive {
                "Conclusion"
            } else {
                "NonConclusion"
            };
            let conclusion = match document(case, &[role], &mut table) {
                None => return (Verdict::Open(format!("not-run: no {role}")), features),
                Some(Err(why)) => return (Verdict::Open(format!("not-run: {why}")), features),
                Some(Ok(o)) => o,
            };
            // A conclusion the reader couldn't read whole isn't entailed by its read part.
            // A structure no axiom uses says something in OWL 2 Full, but not in a graph of
            // species DL: the reverse mapping removes an expression's triples when it parses
            // them, used or not (*OWL 2 Mapping to RDF Graphs* §3.2.4), and the graph is
            // still empty at the end (§3.2.5). WebOnt-I5.26-010 and I5.5-005 state such
            // expressions in their conclusions and are entailed by their declarations.
            let partial = conclusion.diagnostics.iter().any(|d| {
                d.is_fatal() || (!case.dl && matches!(d, nrese_owl::Diagnostic::Unused { .. }))
            });
            // An anonymous individual in a nominal or `hasValue` is one to prove, which the
            // roll-up doesn't take: held as a constant, either answer may be wrong.
            let anonymous = (conclusion.diagnostics.iter())
                .any(|d| matches!(d, nrese_owl::Diagnostic::AnonymousIndividual { .. }));
            match entailed(&premise, &conclusion, &table, &mut features) {
                Ok(_) if anonymous => Verdict::Open(
                    "unsupported: an anonymous individual in the conclusion's expression".into(),
                ),
                Ok(true) if partial => {
                    Verdict::Open("unsupported: the conclusion isn't OWL 2 DL as a whole".into())
                }
                Ok(e) if e == positive => Verdict::Pass,
                Ok(e) => Verdict::Wrong(format!("entailed: {e}")),
                Err(why) => Verdict::Open(why),
            }
        }
    };
    (verdict, features)
}

fn read_cases(text: &str) -> Vec<Case> {
    read_cases_of(text, true)
}

/// The cases under the direct semantics of species DL (`dl`) or of the others (OWL 2 Full
/// graphs the suite gives direct-semantics answers for).
fn read_cases_of(text: &str, dl: bool) -> Vec<Case> {
    let triples = parse_rdf_xml(text).expect("the test case collection parses");
    let mut cases: HashMap<NamedOrBlankNode, Case> = HashMap::new();
    for t in &triples {
        let case = cases.entry(t.subject.clone()).or_default();
        let value = match &t.object {
            RdfTerm::Literal(l) => Some(l.value().to_owned()),
            _ => None,
        };
        let object_local = match &t.object {
            RdfTerm::NamedNode(n) => n.as_str().strip_prefix(TEST).map(str::to_owned),
            _ => None,
        };
        let predicate = t.predicate.as_str();
        if predicate == "http://www.w3.org/1999/02/22-rdf-syntax-ns#type" {
            if let Some(local) = object_local {
                case.types.push(local);
            }
            continue;
        }
        let Some(local) = predicate.strip_prefix(TEST) else {
            continue;
        };
        match local {
            "identifier" => case.name = value.unwrap_or_default(),
            "importedOntologyIRI" => {
                if let RdfTerm::NamedNode(n) = &t.object {
                    case.iri = Some(n.as_str().to_owned());
                }
            }
            "species" => case.dl |= object_local.as_deref() == Some("DL"),
            "semantics" => case.direct |= object_local.as_deref() == Some("DIRECT"),
            _ => {
                if let (Some(role), Some(text)) = (
                    local
                        .strip_prefix("rdfXml")
                        .and_then(|r| r.strip_suffix("Ontology")),
                    value.clone(),
                ) {
                    case.documents.insert(role.to_owned(), text);
                } else if let (Some(role), Some(text)) = (
                    local
                        .strip_prefix("fs")
                        .and_then(|r| r.strip_suffix("Ontology")),
                    value,
                ) {
                    case.functional.insert(role.to_owned(), text);
                }
            }
        }
    }
    let library: HashMap<String, String> = cases
        .values()
        .filter_map(|c| Some((c.iri.clone()?, c.documents.get("Input")?.clone())))
        .collect();
    let mut out: Vec<Case> = cases
        .into_values()
        .filter(|c| c.dl == dl && c.direct && !c.name.is_empty())
        .map(|mut c| {
            c.imports = library.clone();
            c
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// W3C tests that are hard for the search, decided within a budget: DL-202 (a modal
/// formula as definitions, 20 s and given up before disjunct learning; HermiT 0.3 s),
/// DL-206 (HermiT 3 s), DL-204 (k_grz: decided only with lazily unfolded definitions, in
/// the portfolio) and DL-661 (k_branch: lazily unfolding definitions by restrictions too
/// made it eight times slower); DL-662 to 664 (k_d4, k_dum, k_grz as OWL Lite writes them,
/// complements through cardinalities: undecided until complementary definitions became one
/// class and its negation, `nrese_owl`'s `complements.rs`; then k_d4 and k_dum by the plain
/// clauses, k_grz by the unfolded ones). Guards of docs/design/performance.md §0.
#[test]
fn hard_search_tests_are_decided() {
    let Some(text) = suite_text() else {
        return;
    };
    for name in [
        "WebOnt-description-logic-202",
        "WebOnt-description-logic-206",
        "WebOnt-description-logic-204",
        "WebOnt-description-logic-661",
        "WebOnt-description-logic-662",
        "WebOnt-description-logic-663",
        "WebOnt-description-logic-664",
    ] {
        let case = read_cases(&text)
            .into_iter()
            .find(|c| c.name == name)
            .expect("the suite has it");
        let (verdict, _) = run_case(&case, "ConsistencyTest");
        assert_eq!(verdict, Verdict::Pass, "{name}");
    }
}

/// Guard (the number module, docs/design/owl2-dl.md#number-reasoning-layers): the
/// integer-multiplication tests lie in its fragment as the RDF reader gives them, and
/// counting decides them before any search: DL-906 and 907 consistent by a validated
/// compressed model (907's 60,000 witnesses never built: no tableau node), DL-910 refuted.
#[test]
fn the_multiplication_tests_are_decided_by_counting() {
    let Some(text) = suite_text() else {
        return;
    };
    let cases = read_cases(&text);
    for name in [
        "WebOnt-description-logic-906",
        "WebOnt-description-logic-907",
        "WebOnt-description-logic-910",
    ] {
        let case = cases
            .iter()
            .find(|c| c.name == name)
            .expect("the suite has it");
        let mut table = Table::default();
        let premise = document(case, &["Premise", "Input"], &mut table)
            .expect("a premise")
            .expect("it reads");
        let problem = nrese_dl::numbers::problem::extract(&premise);
        assert!(problem.complete(), "{name}: {:?}", problem.outside);
        let out = consistency(&premise, &config());
        let expected = if name.ends_with("910") {
            Answer::Inconsistent
        } else {
            Answer::Consistent
        };
        assert_eq!(out.answer, expected, "{name}");
        assert_eq!(out.telemetry.nodes_created, 0, "{name}: {}", out.telemetry);
        assert_eq!(out.telemetry.branch_points, 0, "{name}: {}", out.telemetry);
    }
}

/// Every consistent answer to a consistency test with a model from the engine, data
/// values included, is certified (`nrese_dl::certificate`) but those listed in
/// `uncertified.txt` with the reason.
#[test]
fn consistent_answers_are_certified() {
    let Some(text) = suite_text() else {
        return;
    };
    let listed_uncertified: Vec<(&str, &str)> = listed(UNCERTIFIED);
    let (mut certified, mut declined) = (0usize, Vec::new());
    for case in read_cases(&text) {
        if !case.types.iter().any(|t| t == "ConsistencyTest") {
            continue;
        }
        let mut table = Table::default();
        let Some(Ok(premise)) = document(&case, &["Premise", "Input"], &mut table) else {
            continue;
        };
        let over = listed(OVER_BUDGET).iter().any(|(id, _)| *id == case.name);
        SMALL.with(|s| s.set(over));
        // The hard search tests (`hard_search_tests_are_decided`) need the portfolio, which
        // keeps no model: within this budget they give up and are skipped.
        let config = Config {
            keep_model: true,
            max_branch_points: Some(50_000),
            ..config()
        };
        SMALL.with(|s| s.set(false));
        let started = std::time::Instant::now();
        let out = consistency(&premise, &config);
        if std::env::var_os("NRESE_W3C_TRACE").is_some() {
            eprintln!("{}: {:?} in {:?}", case.name, out.answer, started.elapsed());
        }
        let (Answer::Consistent, Some(model)) = (&out.answer, &out.model) else {
            continue;
        };
        match nrese_dl::certificate::certify(&premise, model) {
            nrese_dl::certificate::Certificate::Model { .. } => certified += 1,
            nrese_dl::certificate::Certificate::Declined(why) => {
                if std::env::var_os("NRESE_W3C_TRACE").is_some() {
                    let mut i = nrese_dl::certificate::interpretation(model);
                    nrese_dl::certificate::close(&premise, &mut i);
                    eprintln!("{}: {model:?}", case.name);
                    for k in nrese_dl::certificate::failures(&premise, &i).unwrap_or_default() {
                        eprintln!(
                            "  fails {}",
                            premise.functional(&premise.axioms[k], &|t| table.name(t))
                        );
                    }
                }
                declined.push((case.name.clone(), why));
            }
        }
    }
    eprintln!(
        "certified {certified}, declined {}: {declined:#?}",
        declined.len()
    );
    let unlisted: Vec<&(String, String)> = declined
        .iter()
        .filter(|(name, _)| !listed_uncertified.iter().any(|(id, _)| id == name))
        .collect();
    assert!(
        unlisted.is_empty(),
        "consistent without a certificate: {unlisted:#?}"
    );
}

/// Spec (*OWL 2 Direct Semantics* Table 6: `DisjointUnion(C C1 … Cn)` holds where `C`'s
/// extension is the union of the `Ci`'s and they are pairwise disjoint; Table 2: `owl:Thing` is
/// the domain, `owl:Nothing` empty): the certificate checker accepts a model of a disjoint union
/// on `owl:Thing` whose parts cover the domain, and one on `owl:Nothing` whose parts are empty
/// in a domain that isn't; it refuses one whose parts leave an element out, and one with an
/// element of a part of a disjoint union on `owl:Nothing`, whatever a class named by those IRIs
/// holds in the interpretation. Each case's failing axioms printed.
#[test]
fn the_certificate_reads_a_disjoint_union_on_the_top_or_bottom_class_as_that_class() {
    const OWL: &str = "http://www.w3.org/2002/07/owl#";
    const EX: &str = "http://example.org/";
    let mut wrong = Vec::new();
    for (axiom, model, a_model) in [
        (
            "DisjointUnion(owl:Thing ex:A ex:B)",
            format!("2 elements; <{EX}A> = {{0}}; <{EX}B> = {{1}}"),
            true,
        ),
        (
            "DisjointUnion(owl:Thing ex:A ex:B)",
            format!("2 elements; <{EX}A> = {{0}}; <{EX}B> = {{}}; <{OWL}Thing> = {{0}}"),
            false,
        ),
        (
            "DisjointUnion(owl:Nothing ex:A ex:B)",
            format!("2 elements; <{EX}A> = {{}}; <{EX}B> = {{}}"),
            true,
        ),
        (
            "DisjointUnion(owl:Nothing ex:A ex:B)",
            format!("1 element; <{EX}A> = {{0}}; <{EX}B> = {{}}; <{OWL}Nothing> = {{0}}"),
            false,
        ),
    ] {
        let mut table = Table::default();
        let o = (table.functional(&format!("Prefix(ex:=<{EX}>) Ontology({axiom})")))
            .expect("OWL 2 DL, no fatal diagnostic");
        let failing = nrese_dl::certificate::failures(&o, &witness(&model, &table));
        eprintln!("CERTIFICATE {axiom} under {model}: fails {failing:?}");
        if failing.as_ref().map(Vec::is_empty) != Ok(a_model) {
            wrong.push(format!("{axiom} under {model}: fails {failing:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (*OWL 2 Direct Semantics* Table 6: `DisjointUnion(C C1 … Cn)` makes the `Ci` pairwise
/// disjoint; *Structural Specification* §9.1.4 gives no rule against two operands that read as
/// one): a disjoint union on `:C` repeating `:A`, or of `≥ 1 :p` and `≥ 1 :p.⊤` (one expression
/// twice), empties that operand and so `:C`: an individual in `:C` has no model. Read by the
/// functional-syntax reader, decided as the store decides an ontology that isn't Horn; each
/// case's answer printed.
#[test]
fn a_disjoint_union_whose_operands_read_as_one_empties_its_class() {
    let mut wrong = Vec::new();
    for axioms in [
        "DisjointUnion(ex:C ex:A ex:A) ClassAssertion(ex:C ex:c)",
        "Declaration(ObjectProperty(ex:p)) DisjointUnion(ex:C ObjectMinCardinality(1 ex:p) \
         ObjectMinCardinality(1 ex:p owl:Thing)) ClassAssertion(ex:C ex:c)",
    ] {
        let mut table = Table::default();
        let o = (table.functional(&format!(
            "Prefix(ex:=<http://example.org/>) Ontology({axioms})"
        )))
        .expect("OWL 2 DL, no fatal diagnostic");
        let answer = nrese_dl::islands::consistency(&o, &Config::default()).answer;
        eprintln!("REPEATED DISJOINT UNION {axioms}: {answer:?}");
        if answer != Answer::Inconsistent {
            wrong.push(format!("{axioms}: {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The witness of every disputed test is a model of its premise.
#[test]
fn disputed_witnesses_are_models() {
    let Some(text) = suite_text() else {
        return;
    };
    let cases = read_cases(&text);
    for (id, model) in listed(DISPUTED) {
        let name = id.split(" (").next().unwrap_or(id);
        let case = cases
            .iter()
            .find(|c| c.name == name)
            .expect("the suite has the test");
        let premise = case
            .documents
            .get("Premise")
            .or_else(|| case.documents.get("Input"))
            .expect("a premise");
        let mut table = Table::default();
        let o = table.ontology(premise, &case.imports).expect("reads");
        let i = witness(model, &table);
        // By the certificate checker, the direct semantics on finite interpretations.
        let failing: Vec<String> = nrese_dl::certificate::failures(&o, &i)
            .unwrap_or_else(|why| panic!("{id}: the witness can't be checked: {why}"))
            .into_iter()
            .map(|k| o.functional(&o.axioms[k], &|t| table.name(t)))
            .collect();
        assert!(failing.is_empty(), "{id}: the witness fails {failing:#?}");
    }
}

/// The interpretation a `disputed.txt` model line describes.
fn witness(line: &str, table: &Table) -> nrese_dl::certificate::Interpretation {
    use nrese_owl::Terms;
    let mut parts = line.split("; ");
    let n: u32 = parts
        .next()
        .and_then(|p| p.split(' ').next())
        .and_then(|k| k.parse().ok())
        .expect("N elements");
    let mut i = nrese_dl::certificate::Interpretation {
        size: n as usize,
        ..nrese_dl::certificate::Interpretation::default()
    };
    for part in parts {
        let (iri, value) = part.split_once(" = ").expect("<iri> = value");
        let term = table
            .iri(iri.trim_start_matches('<').trim_end_matches('>'))
            .unwrap_or_else(|| panic!("{iri} is in the premise"));
        let value = value.trim();
        if let Some(set) = value.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            if set.contains('(') {
                for pair in set
                    .split("),")
                    .map(|p| p.trim_matches(|c| " ()".contains(c)))
                {
                    let (a, b) = pair.split_once(',').expect("(j, k)");
                    i.roles
                        .entry(term)
                        .or_default()
                        .push((a.trim().parse().unwrap(), b.trim().parse().unwrap()));
                }
            } else {
                let members = set
                    .split(',')
                    .filter(|k| !k.trim().is_empty())
                    .map(|k| k.trim().parse::<usize>().unwrap())
                    .collect();
                i.classes.insert(term, members);
            }
        } else {
            i.individuals
                .insert(term, value.parse().expect("an element"));
        }
    }
    i
}

#[test]
fn the_w3c_dl_suite() {
    let Some(text) = suite_text() else {
        return;
    };
    let kinds = [
        "ConsistencyTest",
        "InconsistencyTest",
        "PositiveEntailmentTest",
        "NegativeEntailmentTest",
    ];
    let only = std::env::var("NRESE_W3C_ONLY").ok();
    let mut by_kind: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut by_fragment: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let (mut wrong, mut open, mut rows) = (Vec::new(), Vec::new(), String::new());
    let disputed: Vec<&str> = listed(DISPUTED).into_iter().map(|(id, _)| id).collect();
    let mut changed = Vec::new();
    for case in read_cases(&text) {
        if only
            .as_ref()
            .is_some_and(|o| !case.name.contains(o.as_str()))
        {
            continue;
        }
        for kind in kinds.iter().filter(|k| case.types.iter().any(|t| t == *k)) {
            let started = std::time::Instant::now();
            if std::env::var_os("NRESE_W3C_TRACE").is_some() {
                eprintln!("running {} ({kind})", case.name);
            }
            let over = listed(OVER_BUDGET).iter().any(|(id, _)| *id == case.name);
            SMALL.with(|s| s.set(over));
            let (verdict, features) = run_case(&case, kind);
            SMALL.with(|s| s.set(false));
            let ms = started.elapsed().as_millis();
            let id = format!("{} ({kind})", case.name);
            let is_disputed = disputed.contains(&id.as_str());
            if is_disputed && !matches!(verdict, Verdict::Wrong(_)) {
                changed.push(format!("{id}: {verdict:?}"));
            }
            let (class, detail) = match &verdict {
                Verdict::Wrong(why) if is_disputed => ("disputed", why.clone()),
                Verdict::Pass => ("pass", String::new()),
                Verdict::Wrong(why) => {
                    wrong.push(format!("{} ({kind}): {why}", case.name));
                    ("wrong", why.clone())
                }
                Verdict::Open(why) => {
                    *reasons.entry(reason_class(why)).or_default() += 1;
                    open.push((id.clone(), why.clone()));
                    ("open", why.clone())
                }
            };
            *by_kind.entry((kind.to_string(), class.into())).or_default() += 1;
            *by_fragment
                .entry((fragment(&features), class.into()))
                .or_default() += 1;
            let _ = writeln!(
                rows,
                "{}\t{kind}\t{}\t{class}\t{ms}\t{detail}",
                case.name,
                fragment(&features)
            );
        }
    }
    eprintln!("by test type: {by_kind:#?}");
    eprintln!("by fragment: {by_fragment:#?}");
    eprintln!("open, by reason: {reasons:#?}");
    if let Some(out) = std::env::var_os("NRESE_W3C_OUT") {
        std::fs::write(out, rows).expect("writes the results");
    }
    let expected: Vec<&str> = listed(EXPECTED_WRONG)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert!(
        changed.is_empty(),
        "disputed tests that changed their answer:\n{changed:#?}"
    );
    let ids: Vec<String> = wrong
        .iter()
        .map(|w| w.split("): ").next().unwrap_or(w).to_owned() + ")")
        .collect();
    let unlisted: Vec<&String> = wrong
        .iter()
        .zip(&ids)
        .filter(|(_, id)| !expected.contains(&id.as_str()))
        .map(|(w, _)| w)
        .collect();
    let fixed: Vec<&&str> = expected
        .iter()
        .filter(|e| only.is_none() && !ids.iter().any(|id| id == *e))
        .collect();
    eprintln!(
        "wrong: {} ({} listed in expected-wrong.txt)",
        wrong.len(),
        wrong.len() - unlisted.len()
    );
    assert!(
        unlisted.is_empty() && fixed.is_empty(),
        "wrong answers not listed:\n{unlisted:#?}\nlisted but no longer wrong:\n{fixed:#?}"
    );
    // Open answers, against the suite's configuration only: switches and smaller budgets
    // are for A/B runs, and under them a test may give up.
    let reconfigured = [
        "NRESE_W3C_SWITCHES",
        "NRESE_W3C_BRANCH_POINTS",
        "NRESE_W3C_MERGES",
        "NRESE_W3C_TIMEOUT",
    ]
    .iter()
    .any(|v| std::env::var_os(v).is_some());
    if reconfigured {
        return;
    }
    let undecided: Vec<&str> = listed(UNDECIDED).into_iter().map(|(id, _)| id).collect();
    let unlisted: Vec<&(String, String)> = open
        .iter()
        .filter(|(id, _)| !undecided.contains(&id.as_str()))
        .collect();
    let decided: Vec<&&str> = undecided
        .iter()
        .filter(|u| only.is_none() && !open.iter().any(|(id, _)| id == *u))
        .collect();
    assert!(
        unlisted.is_empty() && decided.is_empty(),
        "open tests not listed in undecided.txt:\n{unlisted:#?}\nlisted but decided:\n{decided:#?}"
    );
}

/// The suite's tests of species OWL 2 Full it gives direct-semantics answers for
/// (docs/design/owl2-dl.md §16): read with the reader's repairs (a property typed by its
/// use, a shared blank node), what it can't read left out, and answered only as far as
/// that is sound (monotonicity: "inconsistent" and "entailed" from what was read; a
/// conclusion read in part is entailed by nothing). No wrong answer but those listed in
/// `full-wrong.txt`.
#[test]
fn the_w3c_full_tests_with_direct_answers() {
    let Some(text) = suite_text() else {
        return;
    };
    let listed_wrong: Vec<(&str, &str)> = listed(FULL_WRONG);
    let kinds = [
        "ConsistencyTest",
        "InconsistencyTest",
        "PositiveEntailmentTest",
        "NegativeEntailmentTest",
    ];
    let mut tally: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let (mut wrong, mut rows) = (Vec::new(), String::new());
    for case in read_cases_of(&text, false) {
        for kind in kinds.iter().filter(|k| case.types.iter().any(|t| t == *k)) {
            let (verdict, _) = run_case(&case, kind);
            let id = format!("{} ({kind})", case.name);
            let class = match &verdict {
                Verdict::Pass => "pass",
                Verdict::Wrong(why) => {
                    wrong.push(format!("{id}: {why}"));
                    "wrong"
                }
                Verdict::Open(why) => {
                    *reasons.entry(reason_class(why)).or_default() += 1;
                    "open"
                }
            };
            *tally.entry((kind.to_string(), class.into())).or_default() += 1;
            let _ = writeln!(rows, "{}\t{kind}\t{class}\t{verdict:?}", case.name);
        }
    }
    eprintln!("species Full, direct semantics: {tally:#?}\nopen, by reason: {reasons:#?}");
    if let Some(out) = std::env::var_os("NRESE_W3C_FULL_OUT") {
        std::fs::write(out, rows).expect("writes the results");
    }
    let unlisted: Vec<&String> = wrong
        .iter()
        .filter(|w| !listed_wrong.iter().any(|(id, _)| w.starts_with(id)))
        .collect();
    assert!(
        unlisted.is_empty(),
        "wrong answers not listed: {unlisted:#?}"
    );
}
