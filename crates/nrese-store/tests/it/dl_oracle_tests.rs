//! The DL-oracle differential.
//! What a `complete` status under `owl2-ql` or `owl2-rl` claims, since a regime may claim it
//! only where it answers every axiom the query can meet (I24c): every
//! certain answer owl2-dl gives (`DlAnswers::Exact`). One that claims `sound` too must hold
//! nothing else.
//!
//! The comparison is direct ([`Relation::Direct`]). The saturated one
//! ([`Relation::Claim`]) only attributes a miss:
//! - the case is loaded with owl2-dl's facts of its named individuals first;
//! - a miss that remains comes through anonymous individuals (the I24b ledger);
//! - one that goes away is a named individual's (the I24c classification).
//!
//! owl2-dl's certain answers come by refutation: a tuple is certain where the case with its
//! negation committed is inconsistent, which owl2-dl's commit gate decides with the DL
//! engines, whether or not its upper bound bounds the read ([`certain_by_refutation`]).
//! When owl2-dl can't decide (a load or a refutation it can't settle, a deadline), the case
//! has no verdict. That is never agreement. Where a fresh individual is an answer, every
//! element is, so owl2-dl can't list the answers: the case is declined, and says nothing of
//! `complete`.

use std::collections::BTreeSet;

use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_reasoner::rulesets::Ruleset;
use nrese_store::{DlAnswers, SparqlQueryRequest, StoreService};

use crate::support::nightly;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const VOCABULARY: [&str; 4] = [
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
    "http://www.w3.org/2000/01/rdf-schema#",
    OWL,
    "http://www.w3.org/2001/XMLSchema#",
];

/// One case: a Turtle document (ontology and data) and a query over it.
pub(crate) struct Case<'a> {
    pub name: &'a str,
    pub turtle: &'a str,
    pub query: &'a str,
}

/// What the differential found for one case under one regime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// `complete`, with every certain answer (and nothing else where `sound` is claimed).
    Agree,
    /// No `complete` claim: allowed, and counted as the precision cost.
    Reported,
    /// `complete`, with these certain answers missing: a silent incompleteness.
    Missed(Vec<String>),
    /// `sound`, with these answers that aren't certain: a wrong answer.
    Extra(Vec<String>),
    /// owl2-dl couldn't decide, for this reason: no verdict, never agreement.
    Undecided(String),
    /// owl2-dl finds the case inconsistent.
    Inconsistent,
    /// owl2-dl proves it can't answer exactly, for this reason: a class or property of the
    /// query holds of every element, so every name is an answer. Like an inconsistent case,
    /// it says nothing of `complete`.
    Declined(String),
}

/// The store's proven refusal of a read every element answers, as its reason words it.
/// Until the refusal carries its cause as a type, the test reads it here and nowhere else:
/// as owl2-dl's read path's decline ([`a_read_every_element_answers_is_declined`] fails
/// first if the wording changes).
const EVERY_ELEMENT: &str = "> holds of every element: ";

/// The terms of a Turtle document as N-Triples lines, with the case's signature: its IRIs
/// outside the RDF, RDFS, OWL and XSD vocabularies, sorted into classes, properties and
/// individuals by where they stand.
struct Parsed {
    lines: Vec<String>,
    classes: BTreeSet<String>,
    properties: BTreeSet<String>,
    individuals: BTreeSet<String>,
}

fn parse(turtle: &str) -> Parsed {
    let own = |iri: &str| !VOCABULARY.iter().any(|ns| iri.starts_with(ns));
    let iri = |t: &str| {
        t.strip_prefix('<')
            .and_then(|t| t.strip_suffix('>'))
            .map(str::to_owned)
    };
    let mut parsed = Parsed {
        lines: Vec::new(),
        classes: BTreeSet::new(),
        properties: BTreeSet::new(),
        individuals: BTreeSet::new(),
    };
    let mut named = BTreeSet::new();
    // Declared data properties: neither classes nor saturated.
    let mut data = BTreeSet::new();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(turtle.as_bytes()) {
        let quad = quad.expect("a case parses");
        let (s, p, o) = (
            quad.subject.to_string(),
            quad.predicate.to_string(),
            quad.object.to_string(),
        );
        parsed.lines.push(format!("{s} {p} {o} ."));
        let (si, pi, oi) = (iri(&s), iri(&p).unwrap_or_default(), iri(&o));
        named.extend(si.iter().chain(&oi).filter(|t| own(t)).cloned());
        if own(&pi) {
            // An edge of the case's own property: its ends are individuals.
            parsed.properties.insert(pi.clone());
            parsed.individuals.extend(si.iter().chain(&oi).cloned());
        } else if pi == RDF_TYPE {
            // A member of the case's own class, or a declared entity (generated cases).
            if let (Some(s), Some(o)) = (&si, &oi) {
                let declared = o.strip_prefix(OWL).unwrap_or_default();
                if own(o) || declared == "NamedIndividual" {
                    parsed.individuals.insert(s.clone());
                } else if declared == "ObjectProperty" {
                    parsed.properties.insert(s.clone());
                } else if declared == "DatatypeProperty" {
                    data.insert(s.clone());
                }
            }
        } else if pi == format!("{OWL}onProperty") {
            parsed
                .properties
                .extend(oi.iter().filter(|t| own(t)).cloned());
        }
    }
    parsed.properties.retain(|p| !data.contains(p));
    parsed.classes = named
        .into_iter()
        .filter(|t| {
            !parsed.properties.contains(t) && !parsed.individuals.contains(t) && !data.contains(t)
        })
        .collect();
    parsed
}

/// A run's deadline, and the token that stops owl2-dl's work at it: a
/// watcher fires it at the deadline, so a DL call begun before it stops there, whatever
/// its own timeout left. The watcher ends with the run.
pub(crate) struct Expiry {
    deadline: std::time::Instant,
    cancel: nrese_store::CancellationToken,
    /// Dropped with the run, which wakes the watcher before the deadline.
    _ended: std::sync::mpsc::Sender<()>,
}

impl Expiry {
    pub(crate) fn at(deadline: std::time::Instant) -> Self {
        let cancel = nrese_store::CancellationToken::new();
        let fire = cancel.clone();
        Self {
            deadline,
            cancel,
            _ended: watch(deadline, move || {
                fire.cancel();
            }),
        }
    }
}

/// A watcher that calls `fire` at `deadline`, unless the returned sender is dropped first.
fn watch(
    deadline: std::time::Instant,
    fire: impl FnOnce() + Send + 'static,
) -> std::sync::mpsc::Sender<()> {
    let (ended, run) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let wait = deadline.saturating_duration_since(std::time::Instant::now());
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = run.recv_timeout(wait) {
            fire();
        }
    });
    ended
}

/// Commits `text` to the DL store `dl` within `expiry`: at the deadline the commit's ticket
/// is cancelled, which the commit's bounds and consistency gate poll as their stop. The
/// outer `Err` where the expiry fired before the commit ended, so its result isn't used.
fn commit(
    dl: &nrese_store::MutationPipeline,
    text: &str,
    expiry: &Expiry,
) -> Result<Result<u64, nrese_store::MutationError>, String> {
    let ticket = nrese_store::MutationTicket::new();
    let stop = ticket.clone();
    let _watch = watch(expiry.deadline, move || {
        stop.cancel();
    });
    let expired = || left(expiry.deadline).is_none() || expiry.cancel.is_cancelled();
    if expired() {
        return Err("the run's expiry fired".to_owned());
    }
    let result = crate::dl::insert_with(dl, text, &ticket);
    match expired() {
        true => Err("the run's expiry fired during a commit".to_owned()),
        false => Ok(result),
    }
}

/// `Ok` where owl2-dl's consistency status at `revision` is decided consistent.
fn consistent_at(dl: &nrese_store::MutationPipeline, revision: u64) -> Result<(), String> {
    match dl.store().dl().status() {
        Some(s)
            if s.revision == revision
                && s.consistency.verdict == nrese_store::dl::Verdict::Consistent =>
        {
            Ok(())
        }
        other => Err(format!("consistency not decided: {other:?}")),
    }
}

/// owl2-dl's certain answers to `query`, as a set of rows (`true` for an ASK that holds);
/// `Err` with the reason where it can't decide, `expiry` has fired among them.
fn certain(
    dl: &nrese_store::MutationPipeline,
    query: &str,
    expiry: &Expiry,
) -> Result<BTreeSet<String>, String> {
    let store = dl.store();
    let mut request = SparqlQueryRequest::all(query);
    request.dl_answers = Some(DlAnswers::Exact);
    let prepared = store.prepare_query(&request).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    match store.run_query_dl(&prepared, &expiry.cancel, &mut out) {
        Ok(_) => Ok(rows(&out)),
        Err(e) => Err(e.to_string()),
    }
}

/// The DL store's configuration for `time`: the tableau's node and branch budgets decide;
/// past them it can't decide, never agrees. What is left of the deadline only stops a hung
/// task.
fn dl_config(time: std::time::Duration) -> nrese_store::DlConfig {
    nrese_store::DlConfig {
        timeout: Some(time),
        max_nodes: Some(100_000),
        max_branch_points: Some(100_000),
        ..nrese_store::DlConfig::default()
    }
}

/// Whether the case's statements with `negation` added are inconsistent under owl2-dl: a
/// fresh store commits both at once, and its commit gate decides. Refused as inconsistent:
/// `true`; accepted with consistency decided: `false`; anything else, `Err` with why.
fn refuted(parsed: &Parsed, negation: &str, expiry: &Expiry) -> Result<bool, String> {
    let time = left(expiry.deadline).ok_or("the deadline passed")?;
    let dl = crate::dl::pipeline_with(dl_config(time));
    let text = format!("{}\n{negation}", parsed.lines.join("\n"));
    match commit(&dl, &text, expiry)? {
        Err(nrese_store::MutationError::Rejected(r))
            if r.kind == nrese_store::RejectKind::Inconsistent =>
        {
            Ok(true)
        }
        Err(e) => Err(format!("refutation: {e}")),
        Ok(revision) => consistent_at(&dl, revision)
            .map(|()| false)
            .map_err(|e| format!("refutation: accepted, {e}")),
    }
}

/// `query`'s certain answers by refutation. The query is a tree of class and object-property
/// atoms, rooted at `SELECT ?x`'s variable or at an ASK's individual; it rolls up to a class
/// `C_q` at its root, and a candidate (each named individual, or the ASK's) is a certain
/// answer where the case with it typed `¬C_q` is inconsistent. `None` where an anonymous
/// individual (a blank node, which no key binds and the case can't name) is one for a
/// SELECT: the case entails `⊤ ⊑ C_q`, so every element answers it and no list of names is
/// its answers. `Err` where one can't be decided, or the query is no such tree.
fn certain_by_refutation(
    parsed: &Parsed,
    query: &str,
    expiry: &Expiry,
) -> Result<Option<BTreeSet<String>>, String> {
    let shape = || format!("not a tree query of class and property atoms: {query}");
    let (_, body) = query.split_once('{').ok_or_else(shape)?;
    let (body, _) = body.rsplit_once('}').ok_or_else(shape)?;
    let atoms: Vec<[&str; 3]> = (body.split(" . "))
        .map(|a| {
            a.split_whitespace()
                .collect::<Vec<_>>()
                .try_into()
                .map_err(|_| shape())
        })
        .collect::<Result<_, _>>()?;
    let select = query.trim_start().starts_with("SELECT");
    let constants: Vec<&str> = (atoms.iter())
        .flat_map(|[s, p, o]| [Some(*s), (*p != "a").then_some(*o)])
        .flatten()
        .filter(|t| t.starts_with('<'))
        .collect();
    // The generator puts a constant where an individual stands only as an ASK's root, one of
    // the case's individuals, and the fixtures keep to that: no other shape is taken.
    for t in &constants {
        assert!(
            parsed.individuals.contains(&t[1..t.len() - 1]),
            "{t} stands for an individual and is none of the case's: a query the oracle \
             doesn't take: {query}"
        );
    }
    let root = match select {
        true => query.split_whitespace().nth(1).ok_or_else(shape)?,
        false => constants.first().copied().ok_or_else(shape)?,
    };
    let mut used = vec![false; atoms.len()];
    let c_q =
        roll(&atoms, root, root, &mut used, &mut BTreeSet::new()).map_err(|e| e + ": " + query)?;
    if used.contains(&false) {
        return Err(shape());
    }
    let negated =
        |a: &str| format!("{a} <{RDF_TYPE}> [ a <{OWL}Class> ; <{OWL}complementOf> {c_q} ] .");
    if select && refuted(parsed, &negated("[]"), expiry)? {
        return Ok(None);
    }
    let candidates: Vec<String> = match select {
        true => parsed
            .individuals
            .iter()
            .map(|a| format!("<{a}>"))
            .collect(),
        false => vec![root.to_owned()],
    };
    let mut rows = BTreeSet::new();
    for a in candidates {
        if refuted(parsed, &negated(&a), expiry)? {
            let iri = serde_json::Value::from(&a[1..a.len() - 1]);
            rows.insert(match select {
                true => format!("{}={iri}", &root[1..]),
                false => "true".to_owned(),
            });
        }
    }
    Ok(Some(rows))
}

/// The class `node` stands for in the tree of `atoms` rooted at `root`: its classes, and an
/// existential per edge not yet `used` (an inverse one where `node` is the object). Another
/// individual is a nominal; the root, met again, is one too. A variable met twice is a cycle.
fn roll(
    atoms: &[[&str; 3]],
    node: &str,
    root: &str,
    used: &mut [bool],
    seen: &mut BTreeSet<String>,
) -> Result<String, String> {
    let nominal = |a: &str| format!("[ a <{OWL}Class> ; <{OWL}oneOf> ( {a} ) ]");
    if !seen.insert(node.to_owned()) {
        return Err(format!("a cycle at {node}"));
    }
    let mut parts = Vec::new();
    if node != root && node.starts_with('<') {
        parts.push(nominal(node));
    }
    for (i, &[s, p, o]) in atoms.iter().enumerate() {
        if used[i] || (s != node && o != node) {
            continue;
        }
        used[i] = true;
        if p == "a" {
            parts.push(o.to_owned());
            continue;
        }
        let (property, next) = match s == node {
            true => (p.to_owned(), o),
            false => (format!("[ <{OWL}inverseOf> {p} ]"), s),
        };
        let filler = match next == root && root.starts_with('<') {
            true => nominal(root),
            false => roll(atoms, next, root, used, seen)?,
        };
        parts.push(format!(
            "[ a <{OWL}Restriction> ; <{OWL}onProperty> {property} ; <{OWL}someValuesFrom> {filler} ]"
        ));
    }
    Ok(match parts.len() {
        0 => format!("<{OWL}Thing>"),
        1 => parts.remove(0),
        _ => format!(
            "[ a <{OWL}Class> ; <{OWL}intersectionOf> ( {} ) ]",
            parts.join(" ")
        ),
    })
}

/// Whether the old oracle (owl2-dl's read path) runs beside the refutation and the two certain
/// sets are compared wherever the old one decides (`NRESE_ORACLE_CROSS_CHECK=1`): the
/// refutation's acceptance, once. Each attempt prints a `CROSS` line (`query`, `decline`,
/// `saturation` or `load`), compared where both decided, and [`assert_cross_check`] fails a
/// test that compared none, met a difference, or lost a decision of the old oracle.
fn cross_check() -> bool {
    std::env::var("NRESE_ORACLE_CROSS_CHECK").is_ok_and(|v| v == "1")
}

thread_local! {
    /// This test's cross-check pairs (each test runs in a thread of its own): compared,
    /// different, decided by the old oracle alone.
    static CROSS: std::cell::Cell<[usize; 3]> = const { std::cell::Cell::new([0; 3]) };
}

/// In cross-check mode, the old oracle's `old` answer (`Err` where it can't decide) against
/// the refutation's `new` one, for `what` of `case`.
fn cross<T: PartialEq + std::fmt::Debug>(
    case: &Case,
    what: &str,
    old: &Result<T, String>,
    new: &Result<T, String>,
) {
    let (tally, line) = match (old, new) {
        (Ok(o), Ok(n)) if o == n => ([1, 0, 0], "compared same".to_owned()),
        (Ok(o), Ok(n)) => (
            [1, 1, 0],
            format!(
                "compared DIFFERS old {o:?} new {n:?}\n{}\n{}",
                case.query, case.turtle
            ),
        ),
        (Ok(_), Err(e)) => (
            [0, 0, 1],
            format!("attempt, not compared: new-undecided {e}"),
        ),
        (Err(e), Ok(_)) => (
            [0; 3],
            format!(
                "attempt, not compared: old-undecided {}",
                e.chars().take(120).collect::<String>()
            ),
        ),
        (Err(_), Err(_)) => ([0; 3], "attempt, not compared: both-undecided".to_owned()),
    };
    CROSS.with(|c| {
        let mut counts = c.get();
        counts.iter_mut().zip(tally).for_each(|(n, t)| *n += t);
        c.set(counts);
    });
    eprintln!("CROSS {what} {}: {line}", case.name);
}

/// In cross-check mode: this test compared a pair at least, with no difference, and the
/// refutation decided wherever the old oracle did.
fn assert_cross_check() {
    let [compared, differs, lost] = CROSS.with(std::cell::Cell::get);
    assert!(
        !cross_check() || (compared > 0 && differs == 0 && lost == 0),
        "cross-check: {compared} pair(s) compared, {differs} different, \
         {lost} decided by the old oracle alone"
    );
}

/// A store's answers as rows: `true` for an ASK that holds, nothing for one that doesn't,
/// and per solution its bindings, sorted by variable.
fn rows(json: &[u8]) -> BTreeSet<String> {
    let json: serde_json::Value = serde_json::from_slice(json).expect("json results");
    if let Some(b) = json.get("boolean") {
        return match b.as_bool() == Some(true) {
            true => BTreeSet::from(["true".to_owned()]),
            false => BTreeSet::new(),
        };
    }
    json["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .map(|row| {
            let mut cells: Vec<String> = row
                .as_object()
                .expect("a row")
                .iter()
                .map(|(var, value)| format!("{var}={}", value["value"]))
                .collect();
            cells.sort();
            cells.join(" ")
        })
        .collect()
}

/// What a QL/RL `complete` answer is compared with
/// (confirmed on 8 Nov).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relation {
    /// Attribution: the named individuals are saturated under owl2-dl first, so only answers
    /// through anonymous individuals can be missed.
    Claim,
    /// The contract: owl2-dl's certain answers directly.
    Direct,
}

/// The test's deadline: past it, owl2-dl gets no time, a store no query,
/// and a case no verdict.
fn left(deadline: std::time::Instant) -> Option<std::time::Duration> {
    deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|d| !d.is_zero())
}

/// The facts owl2-dl entails of the case's named individuals:
/// - their types among its classes;
/// - its properties between them;
/// - equality between them.
///
/// `Err` where one can't be decided, or the deadline has passed. Each fact is decided by
/// refutation, its negation committed ([`refuted`]): a class's complement, a negative
/// property assertion, a difference; with `old`, by owl2-dl's read path instead (an ASK).
fn saturation(
    old: Option<&nrese_store::MutationPipeline>,
    parsed: &Parsed,
    expiry: &Expiry,
) -> Result<Vec<String>, String> {
    let mut facts = Vec::new();
    let mut ask = |triple: String, negation: String| -> Result<(), String> {
        left(expiry.deadline).ok_or("the deadline passed")?;
        let holds = match old {
            Some(dl) => !certain(dl, &format!("ASK {{ {triple} }}"), expiry)?.is_empty(),
            None => refuted(parsed, &negation, expiry)?,
        };
        if holds {
            facts.push(format!("{triple} ."));
        }
        Ok(())
    };
    for a in &parsed.individuals {
        for c in &parsed.classes {
            ask(
                format!("<{a}> <{RDF_TYPE}> <{c}>"),
                format!("<{a}> <{RDF_TYPE}> [ a <{OWL}Class> ; <{OWL}complementOf> <{c}> ] ."),
            )?;
        }
        for p in &parsed.properties {
            for b in &parsed.individuals {
                ask(
                    format!("<{a}> <{p}> <{b}>"),
                    format!(
                        "[ a <{OWL}NegativePropertyAssertion> ; <{OWL}sourceIndividual> <{a}> ; \
                         <{OWL}assertionProperty> <{p}> ; <{OWL}targetIndividual> <{b}> ] ."
                    ),
                )?;
            }
        }
        for b in parsed.individuals.iter().filter(|b| *b > a) {
            ask(
                format!("<{a}> <{OWL}sameAs> <{b}>"),
                format!("<{a}> <{OWL}differentFrom> <{b}> ."),
            )?;
        }
    }
    Ok(facts)
}

/// The verdict for `case` under each of owl2-ql and owl2-rl, rewriting on, compared by
/// `relation`, within `expiry`.
pub(crate) fn verdicts(
    case: &Case,
    relation: Relation,
    expiry: &Expiry,
) -> Vec<(Ruleset, Verdict)> {
    let deadline = expiry.deadline;
    let both = |v: Verdict| vec![(Ruleset::Owl2Ql, v.clone()), (Ruleset::Owl2Rl, v)];
    let Some(time) = left(deadline) else {
        return both(Verdict::Undecided("the deadline passed".to_owned()));
    };
    let parsed = parse(case.turtle);
    let dl = crate::dl::pipeline_with(dl_config(time));
    // The old oracle, in cross-check mode: owl2-dl's read path, whose own decline is a read
    // every element answers.
    let old = || {
        certain(&dl, case.query, expiry)
            .map(Some)
            .or_else(|e| match e.contains(EVERY_ELEMENT) {
                true => Ok(None),
                false => Err(e),
            })
    };
    // A refused or expired load leaves nothing for the old oracle to read.
    match commit(&dl, &parsed.lines.join("\n"), expiry) {
        Err(e) => return both(Verdict::Undecided(format!("load: {e}"))),
        Ok(Err(nrese_store::MutationError::Rejected(r)))
            if r.kind == nrese_store::RejectKind::Inconsistent =>
        {
            return both(Verdict::Inconsistent);
        }
        Ok(Err(e)) => return both(Verdict::Undecided(format!("load: {e}"))),
        // A refutation over a case not known consistent proves nothing.
        Ok(Ok(revision)) => {
            if let Err(e) = consistent_at(&dl, revision) {
                let e = format!("load: {e}");
                if cross_check() {
                    cross(case, "load", &old(), &Err(e.clone()));
                }
                return both(Verdict::Undecided(e));
            }
        }
    }
    let new = certain_by_refutation(&parsed, case.query, expiry);
    if cross_check() {
        let old = old();
        let what = match matches!(old, Ok(None)) || matches!(new, Ok(None)) {
            true => "decline",
            false => "query",
        };
        cross(case, what, &old, &new);
    }
    let expected = match new {
        Ok(Some(rows)) => rows,
        Ok(None) => {
            return both(Verdict::Declined(
                "an anonymous individual answers it, so every element does".to_owned(),
            ));
        }
        Err(e) => return both(Verdict::Undecided(format!("query: {e}"))),
    };
    let facts = match relation {
        Relation::Direct => Ok(Vec::new()),
        Relation::Claim => {
            let new = saturation(None, &parsed, expiry);
            if cross_check() {
                cross(
                    case,
                    "saturation",
                    &saturation(Some(&dl), &parsed, expiry),
                    &new,
                );
            }
            new
        }
    };
    let facts = match facts {
        Ok(facts) => facts,
        Err(e) => return both(Verdict::Undecided(format!("saturation: {e}"))),
    };
    let saturated = format!("{}\n{}", parsed.lines.join("\n"), facts.join("\n"));
    let mut out = Vec::new();
    for ruleset in [Ruleset::Owl2Ql, Ruleset::Owl2Rl] {
        if left(deadline).is_none() {
            out.push((
                ruleset,
                Verdict::Undecided("the deadline passed".to_owned()),
            ));
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let store: StoreService =
            crate::ql_rewriting_tests::store(&saturated, dir.path(), ruleset, true);
        let result = store
            .execute_query(&SparqlQueryRequest::all(case.query))
            .unwrap_or_else(|e| panic!("{}, {}: {e}", case.name, ruleset.name()));
        let got = rows(&result.payload);
        // No status: nothing could leave answers out, which claims both. A withheld
        // certification claims neither.
        let (complete, sound) = result.completeness.as_ref().map_or((true, true), |c| {
            let claimed = !c.certification_withheld;
            (claimed && c.complete, claimed && c.sound)
        });
        let missing: Vec<String> = expected.difference(&got).cloned().collect();
        let extra: Vec<String> = got.difference(&expected).cloned().collect();
        let verdict = if sound && !extra.is_empty() {
            Verdict::Extra(extra)
        } else if !complete {
            Verdict::Reported
        } else if !missing.is_empty() {
            Verdict::Missed(missing)
        } else {
            Verdict::Agree
        };
        out.push((ruleset, verdict));
    }
    out
}

const HEAD: &str = "@prefix : <http://e/> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

/// The fixtures of I24b, each with an
/// entailed answer under the OWL 2 Direct Semantics that the rewriting missed on
/// engine-v2 `1fd11df3`. Kept as the differential's fixed
/// cases.
fn review_fixtures() -> Vec<(&'static str, String, &'static str)> {
    let some = "[ a owl:Restriction ; owl:onProperty :S ; owl:someValuesFrom :D ]";
    let none = "[ a owl:Restriction ; owl:onProperty :S ; owl:onClass :D ;
                  owl:maxQualifiedCardinality \"0\"^^xsd:nonNegativeInteger ]";
    let not_some = format!("[ a owl:Class ; owl:complementOf {some} ]");
    let x_succ = "ASK { <http://e/x> <http://e/S> ?y . ?y a <http://e/D> }";
    let c_succ = "ASK { <http://e/c> <http://e/S> ?y . ?y a <http://e/D> }";
    vec![
        (
            "I24b, C ⊑ ∀R.∃S.D",
            format!(
                ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ; owl:allValuesFrom {some} ] .
                 :c a :C ; :R :x ."
            ),
            x_succ,
        ),
        (
            "F1, A ⊓ B ⊑ ∃S.D",
            format!(
                "[ owl:intersectionOf ( :A :B ) ] rdfs:subClassOf {some} .
                 :c a :A, :B ."
            ),
            c_succ,
        ),
        (
            "F1, A ⊓ B ⊑ ∀R.∃S.D",
            format!(
                "[ owl:intersectionOf ( :A :B ) ] rdfs:subClassOf
                     [ a owl:Restriction ; owl:onProperty :R ; owl:allValuesFrom {some} ] .
                 :c a :A, :B ; :R :x ."
            ),
            x_succ,
        ),
        (
            "F2, DisjointUnion(C, ∃R.A, ∃R.B)",
            ":C a owl:Class ; owl:disjointUnionOf (
                 [ a owl:Restriction ; owl:onProperty :R ; owl:someValuesFrom :A ]
                 [ a owl:Restriction ; owl:onProperty :R ; owl:someValuesFrom :B ] ) .
             :c a :C ."
                .to_owned(),
            "ASK { <http://e/c> <http://e/R> ?y }",
        ),
        (
            "F3, DisjointUnion(C, A, ≤0 S.D)",
            format!(":C a owl:Class ; owl:disjointUnionOf ( :A {none} ) . :c a :A ."),
            c_succ,
        ),
        (
            "F3, A disjointWith ≤0 S.D",
            format!(":A owl:disjointWith {none} . :c a :A ."),
            c_succ,
        ),
        (
            "F4, C ⊑ ¬≥1 R.¬∃S.D",
            format!(
                ":C rdfs:subClassOf [ a owl:Class ; owl:complementOf
                     [ a owl:Restriction ; owl:onProperty :R ;
                       owl:minQualifiedCardinality \"1\"^^xsd:nonNegativeInteger ;
                       owl:onClass {not_some} ] ] .
                 :c a :C ; :R :x ."
            ),
            x_succ,
        ),
        (
            "F4, C ⊑ =0 R.¬∃S.D",
            format!(
                ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ;
                     owl:qualifiedCardinality \"0\"^^xsd:nonNegativeInteger ;
                     owl:onClass {not_some} ] .
                 :c a :C ; :R :x ."
            ),
            x_succ,
        ),
        // Two shapes that force a fact on an existing successor, no existential (I24b).
        // Each comes with a named successor and with an
        // anonymous one. Under (a) the named successor's forced fact is in the
        // saturation, so only the anonymous form tests the claim; (b) shows both.
        (
            "Self, named successor: C ⊑ ∀R.Self(S)",
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ; owl:allValuesFrom
                 [ a owl:Restriction ; owl:onProperty :S ; owl:hasSelf true ] ] .
             :c a :C ; :R :x ."
                .to_owned(),
            "ASK { <http://e/x> <http://e/S> <http://e/x> }",
        ),
        (
            "Self, anonymous successor: C ⊑ ∃R.⊤ ⊓ ∀R.Self(S)",
            // As a tree query: `?y :S ?y` is a cycle owl2-dl's exact path leaves undecided
            // (fixed-case run 2), so a class `E ≡ ∃S.Self` names the loop.
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ; owl:someValuesFrom owl:Thing ] ,
                 [ a owl:Restriction ; owl:onProperty :R ; owl:allValuesFrom
                   [ a owl:Restriction ; owl:onProperty :S ; owl:hasSelf true ] ] .
             [ a owl:Restriction ; owl:onProperty :S ; owl:hasSelf true ] rdfs:subClassOf :E .
             :c a :C ."
                .to_owned(),
            "ASK { <http://e/c> <http://e/R> ?y . ?y a <http://e/E> }",
        ),
        (
            "Nominal, named successor: C ⊑ ∀R.{a}",
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ;
                 owl:allValuesFrom [ a owl:Class ; owl:oneOf ( :a ) ] ] .
             :c a :C ; :R :x . :a a :D ."
                .to_owned(),
            "ASK { <http://e/x> a <http://e/D> }",
        ),
        (
            "Nominal, anonymous successor: C ⊑ ∃R.⊤ ⊓ ∀R.{a}",
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :R ; owl:someValuesFrom owl:Thing ] ,
                 [ a owl:Restriction ; owl:onProperty :R ;
                   owl:allValuesFrom [ a owl:Class ; owl:oneOf ( :a ) ] ] .
             :c a :C . :a a :D ."
                .to_owned(),
            "ASK { <http://e/c> <http://e/R> ?y . ?y a <http://e/D> }",
        ),
    ]
}

/// The fixed cases. No QL or RL answer labelled `complete` misses a certain answer, and
/// none claimed `sound` holds an uncertain one, under the direct comparison (the contract)
/// and the saturated one (the direct verdict was printed, never asserted).
/// Every fixture is decidable, so a fixture without a verdict fails too.
///
/// On engine-v2 `1fd11df3`, each of the I24b, F1–F4 fixtures should be `missed`: the
/// harness's own check.
#[test]
fn the_review_fixtures_answer_as_the_dl_oracle() {
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(300));
    let mut wrong = Vec::new();
    for (name, body, query) in review_fixtures() {
        let turtle = format!("{HEAD}{body}");
        let case = Case {
            name,
            turtle: &turtle,
            query,
        };
        let direct = verdicts(&case, Relation::Direct, &expiry);
        for ((ruleset, saturated), (_, verdict)) in verdicts(&case, Relation::Claim, &expiry)
            .into_iter()
            .zip(direct)
        {
            eprintln!(
                "VERDICT {name}, {}: direct {verdict:?}; saturated {saturated:?}",
                ruleset.name()
            );
            for (relation, v) in [("direct", &verdict), ("saturated", &saturated)] {
                if !matches!(v, Verdict::Agree | Verdict::Reported) {
                    wrong.push(format!("{name}, {}, {relation}: {v:?}", ruleset.name()));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_cross_check();
}

/// owl2-dl's work stops at the run's deadline, whatever its own timeout leaves (each DL call had a fresh timeout, so one begun before the deadline could run
/// past it).
/// With the run's expiry fired and its deadline still ahead, a decidable fixture
/// gets no verdict under either relation: owl2-dl decides nothing, and nothing agrees.
#[test]
fn a_fired_expiry_stops_owl2_dl() {
    let (name, body, query) = review_fixtures().swap_remove(0);
    let turtle = format!("{HEAD}{body}");
    let case = Case {
        name,
        turtle: &turtle,
        query,
    };
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(300));
    expiry.cancel.cancel();
    for relation in [Relation::Direct, Relation::Claim] {
        for (ruleset, verdict) in verdicts(&case, relation, &expiry) {
            assert!(
                matches!(verdict, Verdict::Undecided(_)),
                "{name}, {}: {verdict:?}",
                ruleset.name()
            );
        }
    }
}

/// A number setting of the generated test, from the environment's `value` (a malformed value fell back to its default, and `NRESE_FUZZ_CASES=0` passed while
/// comparing nothing):
/// `default` where it is unset; an error where it is set but isn't a
/// whole number of at least `min` (overflow included).
fn setting(value: Option<&str>, default: u64, min: u64) -> Result<u64, String> {
    match value {
        None => Ok(default),
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if n >= min => Ok(n),
            Ok(n) => Err(format!("{n} is below {min}")),
            Err(e) => Err(format!("{v:?}: {e}")),
        },
    }
}

/// [`setting`] of the variable `name`, failing the test before any work where it is invalid.
fn env_setting(name: &str, default: u64, min: u64) -> u64 {
    let value = match std::env::var(name) {
        Ok(v) => Some(v),
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => panic!("{name}: {e}"),
    };
    setting(value.as_deref(), default, min).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Unset settings take their defaults; zero cases and malformed or overflowing values are
/// refused.
#[test]
fn generated_test_settings_refuse_zero_and_invalid_values() {
    assert_eq!(setting(None, 100, 1), Ok(100));
    assert_eq!(setting(Some(" 7 "), 100, 1), Ok(7));
    assert_eq!(setting(Some("0"), 0, 0), Ok(0), "seed 0 is a seed");
    assert_eq!(setting(Some("18446744073709551615"), 0, 0), Ok(u64::MAX));
    for refused in ["0", "", "x", "-1", "1.5", "18446744073709551616"] {
        assert!(setting(Some(refused), 100, 1).is_err(), "{refused:?} taken");
    }
}

/// A generated case (`nrese_owl::fuzz::templates::case`, all of SROIQ(D)) as N-Triples,
/// with its family and its queries.
fn generated(seed: u64) -> (String, &'static str, Vec<String>) {
    use nrese_owl::fuzz::{Name, Profile, Rng, Signature, Sizes, templates};
    let mut table = crate::dl::classification::Table::default();
    for (_, iri) in nrese_owl::Vocabulary::iris() {
        table.id(format!("<{iri}>"));
    }
    let sizes = Sizes {
        object_properties: 3,
        simple: 2,
        individuals: 4,
        ..Sizes::default()
    };
    let sig = Signature::new(sizes, &mut |name| match name {
        Name::Iri(iri) => table.id(format!("<{iri}>")),
        Name::Integer(i) => table.id(format!(
            "\"{i}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        )),
    });
    let mut rng = Rng::new(seed);
    // Depth 3 for a share of cases. The ABox is the case's own
    // (named types and edges): the generator's negative and equality assertions made
    // over a quarter of the first 40 cases inconsistent (`dlorc-g1-measure-442a326d`).
    let profile = Profile {
        axioms: 6,
        depth: 2 + u32::from(rng.one_in(3)),
        abox: false,
        ..Profile::sroiq()
    };
    let case = templates::case(&mut rng, &sig, profile);
    let vocabulary = nrese_owl::Vocabulary::new(&|iri| table.ids.get(&format!("<{iri}>")).copied());
    let triples = nrese_owl::write(&case.ontology, &vocabulary, &mut table);
    let text: String = triples
        .iter()
        .map(|t| t.map(|x| table.text[x as usize].clone()).join(" ") + " .\n")
        .collect();
    let iri = |t: nrese_owl::Term| table.text[t as usize].clone();
    let queries = (0..2 + rng.below(3))
        .map(|i| query(&mut rng, &sig, &case.focus[..], i % 2 == 0, &iri))
        .collect();
    (text, case.family, queries)
}

/// A tree-shaped conjunctive query of one to three atoms over `sig`, its classes and
/// properties from `focus` where `prefer` (and `focus` has one of the kind). Rooted at `?x`
/// (a SELECT) or at an individual (an ASK). Cyclic ones leave owl2-dl undecided
/// (fixed-case run 2), so none is drawn.
fn query(
    rng: &mut nrese_owl::fuzz::Rng,
    sig: &nrese_owl::fuzz::Signature,
    focus: &[nrese_owl::Term],
    prefer: bool,
    iri: &dyn Fn(nrese_owl::Term) -> String,
) -> String {
    let from = |rng: &mut nrese_owl::fuzz::Rng, all: &[nrese_owl::Term]| {
        let preferred: Vec<nrese_owl::Term> =
            focus.iter().copied().filter(|t| all.contains(t)).collect();
        let pool = match prefer && !preferred.is_empty() {
            true => &preferred[..],
            false => all,
        };
        iri(pool[rng.below(pool.len() as u64) as usize])
    };
    let ask = rng.one_in(2);
    let root = match ask {
        true => from(rng, &sig.individuals),
        false => "?x".to_owned(),
    };
    let mut nodes = vec![root];
    let mut atoms = Vec::new();
    for i in 0..1 + rng.below(3) {
        let at = nodes[rng.below(nodes.len() as u64) as usize].clone();
        if rng.one_in(2) {
            atoms.push(format!("{at} a {}", from(rng, &sig.classes)));
        } else {
            let (p, next) = (from(rng, &sig.object_properties), format!("?y{i}"));
            atoms.push(match rng.one_in(3) {
                true => format!("{next} {p} {at}"),
                false => format!("{at} {p} {next}"),
            });
            nodes.push(next);
        }
    }
    let body = atoms.join(" . ");
    match ask {
        true => format!("ASK {{ {body} }}"),
        false => format!("SELECT ?x WHERE {{ {body} }}"),
    }
}

/// FNV-1a (64-bit) of `text`: fixed by its definition, the same on every Rust version.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Check one fixed query per generator family. The disjoint case keeps the exact input
/// from seed 15, where a false completeness claim hid two certain rows.
fn pinned_oracle_witnesses(expiry: &Expiry) {
    use Verdict::{Agree, Reported};
    use nrese_owl::fuzz::templates::FAMILIES;

    let disjoint = Case {
        name: "disjoint",
        turtle: include_str!("dl/oracle_seed_15.nt"),
        query: "SELECT ?x WHERE { ?x <http://example.org/fuzz#p1> ?y0 }",
    };
    // Its certain answers `a0` and `a2` are not in the QL or RL rows, so a `complete` claim
    // misses them and `Reported` is the only right verdict.
    assert_eq!(
        verdicts(&disjoint, Relation::Direct, expiry),
        [(Ruleset::Owl2Ql, Reported), (Ruleset::Owl2Rl, Reported)],
        "seed 15, disjoint: {}",
        disjoint.query,
    );
    let mut witnessed = BTreeSet::from([disjoint.name]);
    // Family, exact generation seed (after any redraw), query index, and the FNV-1a hash of the
    // N-Triples, a newline and the query, so that a changed generator can't swap the input
    // unnoticed. Each witness is compared in both regimes, `Agree` or `Reported`: which of the
    // two is the rulesets' precision.
    for (family, seed, query, frozen) in [
        ("asserted", 23, 0, 0x460b_e6cd_97bf_a9f0),
        ("bounded", 37, 0, 0x182f_54eb_af35_b1be),
        ("left", 7, 0, 0x0aa7_f7c3_dd0c_f526),
        ("review", 21, 0, 0xbd85_4fd0_82e2_5720),
        ("self-nominal", 42_880_953_483_324, 0, 0x389d_f3df_b226_82fb),
        ("sol", 8, 0, 0xe691_5290_cd3f_146c),
        ("uniform", 2_199_023_255_552, 0, 0x1965_0058_b34c_146f),
        ("universal", 8_796_093_022_283, 1, 0x230b_a045_7987_9ca4),
    ] {
        let (turtle, actual_family, queries) = generated(seed);
        assert_eq!(actual_family, family, "pinned seed {seed}");
        assert_eq!(
            fnv1a(&format!("{turtle}\n{}", queries[query])),
            frozen,
            "pinned seed {seed} ({family}) generates another input: choose its witness again"
        );
        let case = Case {
            name: family,
            turtle: &turtle,
            query: &queries[query],
        };
        let found = verdicts(&case, Relation::Direct, expiry);
        let compared: Vec<_> = (found.iter())
            .map(|(ruleset, verdict)| (ruleset, matches!(verdict, Agree | Reported)))
            .collect();
        assert_eq!(
            compared,
            [(&Ruleset::Owl2Ql, true), (&Ruleset::Owl2Rl, true)],
            "seed {seed}, {family}: {}: {found:?}",
            case.query,
        );
        witnessed.insert(actual_family);
    }
    assert_eq!(
        witnessed,
        FAMILIES
            .into_iter()
            .chain(["uniform"])
            .collect::<BTreeSet<_>>(),
        "pinned oracle witnesses must cover every generator family"
    );
    println!("pinned oracle families {witnessed:?}");
}

/// The generator's cases.
/// Under the direct relation, no QL or RL answer labelled `complete` misses a certain
/// answer of owl2-dl, and none claimed `sound` holds an uncertain one. Each failure names
/// its attribution, the saturated relation's verdict: missed there too, through anonymous
/// individuals (the I24b ledger); agreed there, a named individual's (the I24c
/// classification). Undecided verdicts are at most a fifth of the compared and undecided
/// ones, in total and in each family with ten verdicts or more; such a family compares at
/// least half its verdicts, and at least one verdict is compared. A case still inconsistent
/// or declined after its redraws is counted so, never compared.
/// Every family's counts are printed (`FAMILY` lines), and each failure its replay.
/// By default check one pinned witness per family. With `NRESE_CHECK_TIER=nightly` draw
/// 100 cases. An explicit seed or count also selects generated cases.
///
/// Settings, each refused before any work where invalid ([`setting`]):
/// - `NRESE_FUZZ_SEED` (default 0) varies the seeds;
/// - `NRESE_FUZZ_CASES` (at least 1) overrides either default count;
/// - `NRESE_FUZZ_DEADLINE_S` (default 1800) bounds the whole test. Past it, the run stops
///   and is inconclusive. The bound stops a hung run; it is not a speed
///   check: a slow shared host has taken about 320 s for the 100 cases beside the rest of
///   the suite, and the default leaves room for one five times slower than that.
#[test]
fn generated_cases_answer_as_the_dl_oracle() {
    let pinned = !nightly()
        && std::env::var_os("NRESE_FUZZ_SEED").is_none()
        && std::env::var_os("NRESE_FUZZ_CASES").is_none();
    let base = env_setting("NRESE_FUZZ_SEED", 0, 0);
    let cases = env_setting("NRESE_FUZZ_CASES", 100, 1);
    let deadline_s = env_setting("NRESE_FUZZ_DEADLINE_S", 1800, 1);
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(deadline_s));
    if pinned {
        pinned_oracle_witnesses(&expiry);
        assert_cross_check();
        return;
    }
    let deadline = expiry.deadline;
    // Every setting, so a custom deadline replays too.
    let replay = |i: u64| {
        format!(
            "NRESE_FUZZ_SEED={base} NRESE_FUZZ_CASES={} NRESE_FUZZ_DEADLINE_S={deadline_s} \
             cargo test --locked -p nrese-store --test it -- \
             generated_cases_answer_as_the_dl_oracle --nocapture --test-threads 1",
            i + 1
        )
    };
    let mut counts = Counts::default();
    let mut failures = Vec::new();
    let mut inconclusive = Vec::new();
    let mut redrawn = 0;
    for i in 0..cases {
        if left(deadline).is_none() {
            inconclusive.push(format!("the deadline passed after {i} of {cases} cases"));
            break;
        }
        let Drawn {
            seed,
            tries,
            turtle,
            family,
            queries,
            first,
        } = drawn(i, base, &expiry);
        redrawn += tries;
        let at = format!("base {base}, case {i}, redraw {tries}, seed {seed} ({family})");
        for (n, query) in queries.iter().enumerate() {
            let case = Case {
                name: family,
                turtle: &turtle,
                query,
            };
            let found = match n {
                0 => first.clone(),
                _ => verdicts(&case, Relation::Direct, &expiry),
            };
            for (ruleset, verdict) in found {
                if let Verdict::Undecided(why) | Verdict::Declined(why) = &verdict {
                    let why: String = why.chars().take(120).collect();
                    let kind = match verdict {
                        Verdict::Declined(_) => "DECLINED",
                        _ => "UNDECIDED",
                    };
                    eprintln!("{kind} {at}, {}: {why}", ruleset.name());
                }
                let class = match verdict {
                    Verdict::Agree => 0,
                    Verdict::Reported => 1,
                    Verdict::Missed(_) => 2,
                    Verdict::Extra(_) => 3,
                    Verdict::Undecided(_) => 4,
                    Verdict::Inconsistent => 5,
                    Verdict::Declined(_) => 6,
                };
                counts.entry(family).or_default()[class] += 1;
                if matches!(class, 2 | 3) {
                    // Attribution within the deadline: past it, `Undecided`. The miss or
                    // extra row is a failure whatever the saturated verdict, so a wrong
                    // saturation can only mislabel a failure, never hide one.
                    let saturated = verdicts(&case, Relation::Claim, &expiry)
                        .into_iter()
                        .find(|(r, _)| *r == ruleset)
                        .map(|(_, v)| v);
                    failures.push(format!(
                        "{at}, {}: {verdict:?}; saturated: {saturated:?}\n\
                         replay: {}\n{query}\n{turtle}",
                        ruleset.name(),
                        replay(i)
                    ));
                }
            }
        }
    }
    eprintln!("REDRAWN {redrawn} inconsistent or declined cases");
    inconclusive.extend(judge(&counts, deadline));
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    assert!(inconclusive.is_empty(), "{}", inconclusive.join("\n"));
    assert_cross_check();
}

/// How often a case is drawn again while owl2-dl finds it inconsistent or declines it. About
/// one draw in six is inconsistent (`NRESE_FUZZ_SEED=158`: 19 redraws for 100 cases). With
/// three, a case still inconsistent came about once in fifteen runs, and in a family of a
/// few cases it was over the family's fifth, a run inconclusive on a draw (D16-460); with
/// ten, about once in three million runs, where the family's draws are as often inconsistent.
const REDRAWS: u64 = 10;

/// A case of the generated run as drawn: its seed, how often it was drawn again, its
/// N-Triples, family and queries, and the verdicts of its first query.
struct Drawn {
    seed: u64,
    tries: u64,
    turtle: String,
    family: &'static str,
    queries: Vec<String>,
    first: Vec<(Ruleset, Verdict)>,
}

/// Case `i` of the generated run with seed `base`. An inconsistent or declined case says
/// nothing of `complete` here, so it is drawn again, up to [`REDRAWS`] times, in the family
/// of its first draw: the families keep their share (nearly half the verdicts of
/// `dlorc-g1-measure2-6cc10f32` were inconsistent), and a family owl2-dl finds inconsistent
/// or declines throughout stays counted, under its half compared (D16-460).
fn drawn(i: u64, base: u64, expiry: &Expiry) -> Drawn {
    let (mut k, mut tries) = (0u64, 0u64);
    let mut first_family = None;
    loop {
        let seed = seed(i, base, k);
        k += 1;
        let (turtle, family, queries) = generated(seed);
        if *first_family.get_or_insert(family) != family {
            continue;
        }
        let case = Case {
            name: family,
            turtle: &turtle,
            query: &queries[0],
        };
        let first = verdicts(&case, Relation::Direct, expiry);
        let uncompared = |v: &Verdict| matches!(v, Verdict::Inconsistent | Verdict::Declined(_));
        if tries == REDRAWS || !first.iter().any(|(_, v)| uncompared(v)) {
            return Drawn {
                seed,
                tries,
                turtle,
                family,
                queries,
                first,
            };
        }
        tries += 1;
    }
}

/// The seed of draw `k` of case `i` of the generated run with seed `base`.
fn seed(i: u64, base: u64, k: u64) -> u64 {
    (i ^ base.wrapping_mul(0x9e37_79b9_7f4a_7c15)).wrapping_add(k << 40)
}

/// Verdicts per family, as the generated test counts them: agree, reported, missed,
/// extra, undecided, inconsistent, declined.
type Counts<'a> = std::collections::BTreeMap<&'a str, [usize; 7]>;

/// Why a generated run that ended by `deadline` is inconclusive, printing each family's
/// counts (`FAMILY` lines). Undecided verdicts are at most a fifth of the compared and
/// undecided ones, in total and in each family with ten verdicts or more; such a family
/// compares at least half its verdicts, so one owl2-dl finds inconsistent or declines
/// throughout doesn't pass by vanishing; and at least one verdict is compared.
fn judge(counts: &Counts, deadline: std::time::Instant) -> Vec<String> {
    let mut inconclusive = Vec::new();
    // Compared (agree, reported, missed, extra), undecided, all.
    let split = |c: &[usize; 7]| (c[..4].iter().sum::<usize>(), c[4], c.iter().sum::<usize>());
    let mut total = [0usize; 7];
    for (family, c) in counts {
        eprintln!(
            "FAMILY {family}: agree {}, reported {}, missed {}, extra {}, undecided {}, \
             inconsistent {}, declined {}",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6]
        );
        let (compared, u, n) = split(c);
        if n >= 10 && 5 * u > compared + u {
            inconclusive.push(format!("{family}: {u} of {} undecided", compared + u));
        }
        if n >= 10 && 2 * compared < n {
            inconclusive.push(format!("{family}: {compared} of {n} compared"));
        }
        for (t, x) in total.iter_mut().zip(c) {
            *t += x;
        }
    }
    let (compared, u, n) = split(&total);
    if 5 * u > compared + u {
        inconclusive.push(format!("total: {u} of {} undecided", compared + u));
    }
    if compared == 0 {
        inconclusive.push(format!("no compared verdict of {n}"));
    }
    // Time only moves on: a deadline that passed at any point in the run has passed now.
    if left(deadline).is_none() {
        inconclusive.push("the deadline passed during the run".to_owned());
    }
    inconclusive
}

/// A run whose deadline passed at any point is inconclusive, even where its counts would
/// pass: the case it was in ended undecided for want of time (a deadline
/// in the last case passed the gate). Here one family of ten verdicts, one of them
/// undecided, under a deadline already past.
#[test]
fn a_run_past_its_deadline_is_inconclusive() {
    let counts: Counts = [("uniform", [9, 0, 0, 0, 1, 0, 0])].into_iter().collect();
    let now = std::time::Instant::now();
    assert!(judge(&counts, now + std::time::Duration::from_secs(60)).is_empty());
    let past = now.checked_sub(std::time::Duration::from_secs(1)).unwrap();
    assert!(!judge(&counts, past).is_empty(), "passed past its deadline");
}

/// An inconsistent case is no undecided verdict: owl2-dl decided it, and it says nothing of
/// `complete`. A family of ten verdicts, three of them inconsistent and seven compared,
/// compares enough to be judged, and passes.
#[test]
fn inconsistent_cases_are_not_counted_as_undecided() {
    let counts: Counts = [("disjoint", [7, 0, 0, 0, 0, 3, 0])].into_iter().collect();
    let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
    assert_eq!(judge(&counts, later), Vec::<String>::new());
}

/// A declined case is no undecided verdict either, but a family must compare at least half
/// its verdicts: a family of ten verdicts, four of them declined, passes; one of ten, six of
/// them declined, beside a family that agrees, is inconclusive on that family alone.
#[test]
fn declined_cases_are_not_undecided_but_a_family_compares_half() {
    let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let counts: Counts = [("disjoint", [6, 0, 0, 0, 0, 0, 4])].into_iter().collect();
    assert_eq!(judge(&counts, later), Vec::<String>::new());
    let counts = [
        ("disjoint", [4, 0, 0, 0, 0, 0, 6]),
        ("uniform", [90, 0, 0, 0, 0, 0, 0]),
    ];
    let counts: Counts = counts.into_iter().collect();
    assert_eq!(judge(&counts, later), ["disjoint: 4 of 10 compared"]);
}

/// Undecided verdicts (a budget's, the deadline's) are at most a fifth of the compared and
/// undecided ones. A family of ten, two undecided, passes; three undecided beside a family
/// that agrees fail that family alone. Two families too small to be judged alone, each a
/// third undecided, fail the run's total.
#[test]
fn undecided_verdicts_past_a_fifth_fail_their_family_and_the_total() {
    let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let at_a_fifth: Counts = [("disjoint", [8, 0, 0, 0, 2, 0, 0])].into_iter().collect();
    assert_eq!(judge(&at_a_fifth, later), Vec::<String>::new());
    let past = [
        ("disjoint", [7, 0, 0, 0, 3, 0, 0]),
        ("uniform", [90, 0, 0, 0, 0, 0, 0]),
    ];
    let past: Counts = past.into_iter().collect();
    assert_eq!(judge(&past, later), ["disjoint: 3 of 10 undecided"]);
    let small = [
        ("left", [4, 0, 0, 0, 2, 0, 0]),
        ("sol", [4, 0, 0, 0, 2, 0, 0]),
    ];
    let small: Counts = small.into_iter().collect();
    assert_eq!(judge(&small, later), ["total: 4 of 12 undecided"]);
}

/// - Input: every element is in C0 (`owl:Thing ⊑ C0`), the classes are names with no
///   individual, and a union takes the data off the rules route; the read is `?x a C0`.
/// - Then the same with a data existential, whose invented value leaves owl2-dl's read
///   unbounded: the decline mustn't depend on the read.
/// - Expected: owl2-dl proves C0 holds of every element (an anonymous individual is in it),
///   so the case is declined under both regimes, not undecided. owl2-dl's exact read of the
///   first case refuses it alike, and the test fails first if the store's reason no longer
///   reads as [`EVERY_ELEMENT`].
#[test]
fn a_read_every_element_answers_is_declined() {
    let base = format!(
        "{HEAD}:C0 a owl:Class . :C2 a owl:Class . :a0 a owl:NamedIndividual . \
         owl:Thing rdfs:subClassOf :C0 . :a0 a :C2 . \
         :Pet rdfs:subClassOf [ owl:unionOf ( :Dog :Cat ) ] . :tib a :Pet ."
    );
    let invented = format!(
        "{base} :d a owl:DatatypeProperty . \
         :a0 a [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:integer ] ."
    );
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(120));
    let dl = crate::dl::pipeline_with(dl_config(std::time::Duration::from_secs(120)));
    crate::dl::insert(&dl, &parse(&base).lines.join("\n")).expect("the first case loads");
    let read = certain(&dl, "SELECT ?x { ?x a <http://e/C0> }", &expiry);
    assert!(
        read.as_ref().is_err_and(|e| e.contains(EVERY_ELEMENT)),
        "the exact read: {read:?}"
    );
    for (name, turtle) in [
        ("every-element", &base),
        ("every-element-invented", &invented),
    ] {
        let case = Case {
            name,
            turtle,
            query: "SELECT ?x { ?x a <http://e/C0> }",
        };
        let found = verdicts(&case, Relation::Direct, &expiry);
        assert_eq!(found.len(), 2, "{name}: {found:?}");
        for (ruleset, verdict) in found {
            assert!(
                matches!(verdict, Verdict::Declined(_)),
                "{name}, {}: {verdict:?}",
                ruleset.name()
            );
        }
    }
    assert_cross_check();
}

/// - Input: an ill-typed literal (`"x"^^xsd:integer`), which no rule types, so the load is
///   accepted with its consistency unknown; the read is `?x a C`, which `a` holds.
/// - Expected: no verdict under either regime. The case with `a` typed `¬C` added is
///   inconsistent, but so may the case be alone, so that says nothing of the answer.
#[test]
fn a_load_of_unknown_consistency_is_undecided() {
    let turtle = format!(
        "{HEAD}:C a owl:Class . :d a owl:DatatypeProperty . :a a :C . :a :d \"x\"^^xsd:integer ."
    );
    let case = Case {
        name: "ill-typed",
        turtle: &turtle,
        query: "SELECT ?x { ?x a <http://e/C> }",
    };
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(120));
    let found = verdicts(&case, Relation::Direct, &expiry);
    assert_eq!(found.len(), 2, "{found:?}");
    for (ruleset, verdict) in found {
        assert!(
            matches!(verdict, Verdict::Undecided(_)),
            "{}: {verdict:?}",
            ruleset.name()
        );
    }
}

/// - Input: the case types `C` an individual it names `urn:x-oracle:fresh`, which a probe
///   for a class of every element could take for a name of its own; `b` may be outside
///   `C`. The read is `?x a C`.
/// - Expected: compared under both regimes, not declined: `C` holds of a named individual,
///   not of every element.
#[test]
fn a_probe_for_every_element_takes_no_name_of_the_case() {
    let turtle =
        format!("{HEAD}:C a owl:Class . <urn:x-oracle:fresh> a :C . :b a owl:NamedIndividual .");
    let case = Case {
        name: "named-probe",
        turtle: &turtle,
        query: "SELECT ?x { ?x a <http://e/C> }",
    };
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(120));
    let found = verdicts(&case, Relation::Direct, &expiry);
    assert_eq!(found.len(), 2, "{found:?}");
    for (ruleset, verdict) in found {
        assert!(
            matches!(verdict, Verdict::Agree | Verdict::Reported),
            "{}: {verdict:?}",
            ruleset.name()
        );
    }
}

/// - Input: case 95 of the generated run with `NRESE_FUZZ_SEED=158`, inconsistent in
///   its first four draws (D16-460): kept so, it was 8 of its family's 34 verdicts, over
///   the family's fifth, and the run was inconclusive on a draw. Then a family whose every
///   verdict is inconsistent, beside a family that agrees.
/// - Expected: the case drawn again, in the family of its first draw, until its first
///   query's verdicts are compared (neither inconsistent nor undecided). A family owl2-dl
///   finds inconsistent throughout, which redraws in it keep counted, compares under half.
#[test]
fn seed_158s_inconsistent_case_is_drawn_again_in_its_family_until_compared() {
    let expiry = Expiry::at(std::time::Instant::now() + std::time::Duration::from_secs(120));
    let case = drawn(95, 158, &expiry);
    let compared = (case.first.iter()).all(|(_, v)| {
        !matches!(
            v,
            Verdict::Inconsistent | Verdict::Undecided(_) | Verdict::Declined(_)
        )
    });
    assert!(compared, "{:?} after {} redraws", case.first, case.tries);
    let family = generated(seed(95, 158, 0)).1;
    assert_eq!(case.family, family, "redrawn in another family");
    assert!(case.tries > 0, "its first draw is consistent");
    let later = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let rejected = [
        ("asserted", [0, 0, 0, 0, 0, 10, 0]),
        ("uniform", [90, 0, 0, 0, 0, 0, 0]),
    ];
    let rejected: Counts = rejected.into_iter().collect();
    assert_eq!(judge(&rejected, later), ["asserted: 0 of 10 compared"]);
}
