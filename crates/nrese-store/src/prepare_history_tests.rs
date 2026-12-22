//! Maintained reasoning equals a rebuild, over random histories of writes and restarts, in every
//! mode and equality setting (docs/spec/reasoning-semantics.md, "Maintenance").

use super::*;

/// Every mode that materialises a built-in ruleset.
fn modes() -> impl Iterator<Item = ReasoningMode> {
    use ReasoningMode::*;
    // A new mode doesn't compile here until it is placed: list it below if it reasons.
    let reasons = |mode| match mode {
        Disabled | Custom => false,
        Rdfs | RdfsFull | RdfsPlus | OwlHorst | Owl2Ql | Owl2Rl | Owl2Dl => true,
    };
    ReasoningMode::REASONING
        .into_iter()
        .chain([Owl2Dl])
        .filter(move |&mode| reasons(mode))
}

#[derive(Clone, Copy, Debug)]
struct Case {
    mode: ReasoningMode,
    equality: Equality,
}

impl std::fmt::Display for Case {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{:?}", self.mode.as_str(), self.equality)
    }
}

fn cases() -> Vec<Case> {
    use Equality::*;
    modes()
        .flat_map(|mode| {
            [Replicate, Representatives, Compact].map(|equality| Case { mode, equality })
        })
        .collect()
}

/// What a history holds beside a random ontology's statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    /// An anonymous inverse, `_:i owl:inverseOf :p`.
    InverseExpression,
    /// One value in two spellings under a functional data property.
    TwoSpellings,
    /// A literal under a symmetric property or one with an inverse.
    LiteralSubject,
    /// An unnamed union that a delete hides.
    HiddenUnion,
    /// A list that a delete makes invalid and an insert valid again.
    EditedList,
    /// A violation from before the history that stands through a delete.
    OldViolation,
    /// Statements in named graphs, some in two.
    NamedGraphs,
    /// A term declared `owl:sameAs` a literal, a datatype or the empty list.
    DeclaredAlias,
}

const SHAPES: [Shape; 8] = [
    Shape::InverseExpression,
    Shape::TwoSpellings,
    Shape::LiteralSubject,
    Shape::HiddenUnion,
    Shape::EditedList,
    Shape::OldViolation,
    Shape::NamedGraphs,
    Shape::DeclaredAlias,
];

#[derive(Clone, Debug)]
struct History {
    setup: Edit,
    /// Each edit, and whether the reopened writer restarts before it.
    steps: Vec<(Edit, bool)>,
}

/// A shape's statements: those before the history, then each step's inserted and removed ones.
fn story(
    shape: Shape,
    next: &mut impl FnMut(usize) -> usize,
) -> (String, Vec<(String, &'static str)>) {
    let step = |insert: &str, remove| (insert.to_owned(), remove);
    // One of `choices`.
    macro_rules! draw {
        ($($choice:expr),+ $(,)?) => {{
            let choices = [$($choice),+];
            choices[next(choices.len())]
        }};
    }
    match shape {
        Shape::InverseExpression => {
            let axiom = draw![
                "_:i rdfs:domain ex:C1 .",
                "_:i rdfs:range ex:C1 .",
                "_:i rdfs:subPropertyOf ex:p1 .",
                "ex:p1 rdfs:subPropertyOf _:i .",
                "_:i a owl:TransitiveProperty .",
                "_:i rdfs:domain owl:Nothing .",
            ];
            let declared = draw!["", "ex:p0 a owl:ObjectProperty . ex:C1 a owl:Class ."];
            (
                format!(
                    "{declared} _:i owl:inverseOf ex:p0 . ex:i0 ex:p0 ex:i1 . ex:i1 a ex:C2 . \
                     ex:i2 ex:p1 ex:i3 ."
                ),
                vec![
                    step(axiom, ""),
                    step("ex:i1 ex:p0 ex:i2 .", ""),
                    step("ex:C1 owl:disjointWith ex:C2 .", "ex:i0 ex:p0 ex:i1 ."),
                    step("", "_:i owl:inverseOf ex:p0 ."),
                ],
            )
        }
        Shape::TwoSpellings => {
            let (one, other) = draw![
                ("\"1\"^^xsd:int", "\"01\"^^xsd:int"),
                ("\"1\"^^xsd:integer", "\"1.0\"^^xsd:decimal"),
                ("\"1\"^^xsd:integer", "\"+1\"^^xsd:integer"),
            ];
            let both = format!("ex:i0 ex:d0 {other} .");
            let (before, later) = draw![(both.as_str(), ""), ("", both.as_str())];
            (
                format!(
                    "ex:d0 a owl:DatatypeProperty , owl:FunctionalProperty . \
                     ex:d1 a owl:DatatypeProperty . ex:i0 ex:d0 {one} . {before}"
                ),
                vec![
                    step(later, ""),
                    step(&format!("ex:i1 ex:d1 {one} ."), ""),
                    step(&format!("ex:i2 ex:d1 {other} ."), ""),
                    step("ex:d1 rdfs:domain ex:C1 .", ""),
                ],
            )
        }
        Shape::LiteralSubject => {
            let axiom = draw![
                "ex:p0 owl:inverseOf ex:p1 .",
                "ex:p1 owl:inverseOf ex:p0 .",
                "ex:p0 a owl:SymmetricProperty . ex:p0 rdfs:subPropertyOf ex:p1 .",
            ];
            let later = draw![
                "ex:p1 rdfs:range ex:C1 .",
                "ex:p1 rdfs:domain ex:C1 .",
                "ex:p1 rdfs:domain xsd:integer .",
                "ex:p1 rdfs:subPropertyOf ex:p2 .",
            ];
            (
                format!("{axiom} ex:i0 ex:p0 \"v\" ."),
                vec![
                    step(later, ""),
                    step("ex:i1 ex:p0 \"v\" .", ""),
                    step("", "ex:i0 ex:p0 \"v\" ."),
                ],
            )
        }
        Shape::HiddenUnion => {
            let consumer = draw![
                "ex:i5 ex:p3 _:u .",
                "_:u rdfs:subClassOf ex:C3 .",
                "ex:C4 owl:equivalentClass _:u .",
            ];
            (
                format!(
                    "_:u owl:unionOf _:u1 . _:u1 rdf:first ex:C0 ; rdf:rest _:u2 . \
                     _:u2 rdf:first ex:C1 ; rdf:rest rdf:nil . ex:p2 rdfs:range _:u . \
                     ex:i0 a ex:C0 . {consumer}"
                ),
                vec![
                    step("", consumer),
                    step("ex:i1 a ex:C1 . ex:i2 ex:p2 ex:i3 .", ""),
                    step(consumer, ""),
                    step("ex:i4 a ex:C0 .", ""),
                ],
            )
        }
        Shape::EditedList => {
            let (axiom, one, other) = draw![
                ("ex:C2 owl:intersectionOf _:l .", "ex:C0", "ex:C1"),
                ("ex:C2 owl:unionOf _:l .", "ex:C0", "ex:C1"),
                ("ex:C2 owl:oneOf _:l .", "ex:i0", "ex:i3"),
                ("ex:p2 owl:propertyChainAxiom _:l .", "ex:p0", "ex:p1"),
                ("ex:C0 owl:hasKey _:l .", "ex:p0", "ex:p3"),
                (
                    "_:x a owl:AllDisjointClasses ; owl:members _:l .",
                    "ex:C0",
                    "ex:C3"
                ),
            ];
            let cut = draw!["_:m rdf:rest rdf:nil .", "_:l rdf:rest _:m ."];
            (
                format!(
                    "{axiom} _:l rdf:first {one} ; rdf:rest _:m . _:m rdf:first {other} ; \
                     rdf:rest rdf:nil . ex:i0 a ex:C0 , ex:C1 ; ex:p0 ex:i1 ; ex:p3 ex:i2 . \
                     ex:i1 ex:p1 ex:i2 . ex:i4 a ex:C0 ; ex:p0 ex:i1 ."
                ),
                vec![
                    step("", cut),
                    step("ex:i4 a ex:C1 ; ex:p3 ex:i2 .", ""),
                    step(cut, ""),
                    step("_:l rdf:first ex:C4 .", ""),
                ],
            )
        }
        Shape::OldViolation => {
            let (clash, axiom, again, repair) = draw![
                (
                    "ex:i0 a ex:C0 , ex:C1 .",
                    "ex:C0 owl:disjointWith ex:C1 .",
                    "ex:C2 owl:sameAs ex:C0 ; owl:disjointWith ex:C1 .",
                    "ex:i0 a ex:C1 ."
                ),
                (
                    "ex:i0 ex:p0 ex:i1 ; ex:p1 ex:i1 .",
                    "ex:p0 owl:propertyDisjointWith ex:p1 .",
                    "ex:p2 owl:sameAs ex:p0 ; owl:propertyDisjointWith ex:p1 .",
                    "ex:i0 ex:p1 ex:i1 ."
                ),
                (
                    "ex:i0 ex:p0 ex:i0 .",
                    "ex:p0 a owl:IrreflexiveProperty .",
                    "ex:p2 owl:sameAs ex:p0 ; a owl:IrreflexiveProperty .",
                    "ex:i0 ex:p0 ex:i0 ."
                ),
                (
                    "ex:i0 a ex:C0 .",
                    "ex:C0 rdfs:subClassOf owl:Nothing .",
                    "ex:C0 rdfs:subClassOf ex:C1 . ex:C1 rdfs:subClassOf owl:Nothing .",
                    "ex:i0 a ex:C0 ."
                ),
            ];
            let again = draw![again, ""];
            (
                format!("{clash} {axiom} {again} ex:i2 a ex:C3 ."),
                vec![
                    step("", "ex:i2 a ex:C3 ."),
                    step("", axiom),
                    step("ex:i3 a ex:C3 .", ""),
                    step(axiom, repair),
                ],
            )
        }
        Shape::DeclaredAlias => {
            let (before, first, second) = draw![
                (
                    "ex:i0 ex:p3 ex:i5 .",
                    "ex:i0 owl:sameAs ex:i1 . ex:p0 a owl:FunctionalProperty . \
                     ex:i1 ex:p0 ex:i2 , 42 .",
                    "ex:i2 owl:sameAs 43 ."
                ),
                (
                    "ex:t owl:sameAs xsd:integer . ex:p0 rdfs:range xsd:integer .",
                    "ex:i1 ex:p0 5 .",
                    "ex:i0 ex:p0 \"bad\"^^xsd:integer ."
                ),
                (
                    "ex:C0 owl:hasKey _:l . _:l owl:sameAs rdf:nil .",
                    "ex:i0 a ex:C0 .",
                    "ex:i1 a ex:C0 ."
                ),
                (
                    "ex:C0 owl:oneOf _:l . _:l rdf:first ex:i0 ; rdf:rest rdf:nil .",
                    "_:l owl:sameAs rdf:nil .",
                    "ex:C0 rdfs:subClassOf owl:Nothing ."
                ),
            ];
            (
                before.to_owned(),
                vec![
                    step(first, ""),
                    step(second, ""),
                    step("ex:i4 a ex:C4 .", ""),
                ],
            )
        }
        Shape::NamedGraphs => {
            let axiom = draw![
                "ex:g3 { ex:C0 rdfs:subClassOf ex:C1 }",
                "ex:g3 { ex:C0 rdfs:subClassOf ex:C1 } ex:C0 rdfs:subClassOf ex:C1 .",
            ];
            (
                format!("ex:g1 {{ ex:i0 a ex:C0 }} ex:g2 {{ ex:i0 a ex:C0 }} {axiom}"),
                vec![
                    step("ex:g2 { ex:i0 a ex:C1 }", "ex:g1 { ex:i0 a ex:C0 }"),
                    step("", "ex:g2 { ex:i0 a ex:C1 }"),
                    step("ex:g1 { ex:i0 a ex:C1 }", "ex:g2 { ex:i0 a ex:C0 }"),
                    step("", "ex:g3 { ex:C0 rdfs:subClassOf ex:C1 }"),
                ],
            )
        }
    }
}

/// The history of `seed`: its shape's statements among none, a few or all of a random ontology's.
fn history_of_seed(seed: u64) -> (Shape, History) {
    let shape = SHAPES[(seed % SHAPES.len() as u64) as usize];
    let mut next = generator::rng(seed.wrapping_add(1).wrapping_mul(0x2545_F491_4F6C_DD1D));
    let mut lines = generator::random_ontology(&mut next);
    lines.truncate([0, 8, lines.len()][next(3)]);
    let mut pool: Vec<Quad> = (lines.iter())
        .flat_map(|line| parse(&format!("{line} .")))
        .collect();
    if shape == Shape::NamedGraphs {
        for index in 0..pool.len() {
            let graph = |n: usize| {
                let name = format!("http://example.org/g{n}");
                GraphName::NamedNode(nrese_rdf::NamedNode::new(name).unwrap())
            };
            match next(4) {
                0 => {}
                3 => {
                    let copy = Quad {
                        graph_name: graph(1),
                        ..pool[index].clone()
                    };
                    pool[index].graph_name = graph(2);
                    pool.push(copy);
                }
                n => pool[index].graph_name = graph(n),
            }
        }
    }
    let mut active: BTreeSet<_> = (0..pool.len()).filter(|_| next(10) < 7).collect();
    let (before, told) = story(shape, &mut next);
    let mut setup = Edit {
        insert: active.iter().map(|&i| pool[i].clone()).collect(),
        ..Edit::default()
    };
    setup.insert.extend(parse(&before));
    let steps = (told.iter())
        .map(|(insert, remove)| {
            let mut edit = toggled(&pool, &mut active, &mut next);
            if next(6) > 0 {
                edit.insert.extend(parse(insert));
                edit.remove.extend(parse(remove));
            }
            (edit, next(2) == 0)
        })
        .collect();
    (shape, History { setup, steps })
}

impl History {
    /// What the history leaves asserted, written as one commit into a store that holds one unrelated
    /// statement.
    fn in_one_commit(&self) -> Self {
        let mut held: Vec<Quad> = Vec::new();
        for edit in std::iter::once(&self.setup).chain(self.steps.iter().map(|(edit, _)| edit)) {
            held.retain(|quad| !edit.remove.contains(quad));
            for quad in &edit.insert {
                if !held.contains(quad) {
                    held.push(quad.clone());
                }
            }
        }
        let whole = Edit {
            insert: held,
            ..Edit::default()
        };
        // A store with no statement takes its first commit as a rebuild, not by its delta.
        Self {
            setup: Edit {
                insert: parse("ex:i9 ex:p9 ex:i9 ."),
                ..Edit::default()
            },
            steps: vec![(whole, false)],
        }
    }
}

/// Whether `shape` has an open fault in `case`, so that the default and nightly forms don't run it
/// there. It says what isn't run and never judges a red. Each line has its own ignored tests below
/// and their lines in scripts/lib/known-faults.tsv: they go together, when the fault is fixed.
///
/// One open fault depends on a state and not on a case: beside an old clash a commit's verdict
/// misses what an inverse expression gave. So in those forms a history of that shape ends where the
/// rebuilt store holds a clash ([`beside_a_clash`]).
fn open_in(shape: Shape, case: Case) -> bool {
    use ReasoningMode::{Owl2Ql, Rdfs, RdfsFull};
    match shape {
        // Derived facts that RDF can't write are forgotten between commits. The modes left run no
        // rule that derives one from these histories, or none that reads it.
        Shape::TwoSpellings => !matches!(case.mode, Rdfs | RdfsFull | Owl2Ql),
        Shape::LiteralSubject => !matches!(case.mode, Rdfs | RdfsFull),
        // A commit and a rebuild read a class that holds a literal or a datatype differently.
        Shape::DeclaredAlias => case.equality == Equality::Compact,
        _ => false,
    }
}

/// [`open_in`]'s one state: `shape` is an inverse expression, the store `clashed` before the step.
fn beside_a_clash(shape: Shape, clashed: bool) -> bool {
    shape == Shape::InverseExpression && clashed
}

/// How a maintained store differs from the rebuilt one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Panicked,
    /// The closures differ, and a read of a differing statement is wrong and told `complete`.
    FalselyComplete,
    /// The writers' verdicts differ from each other.
    Writers,
    Verdict,
    /// The asserted statements differ, or their graphs.
    Asserted,
    Closure,
    /// Another number of inferred rows that RDF can't write.
    Unwritable,
    Status,
}

#[derive(Clone, Debug)]
struct Fault {
    kind: Kind,
    /// The writers that show it.
    writers: String,
    detail: String,
}

impl Fault {
    fn like(&self, other: &Self) -> bool {
        (self.kind, &self.writers) == (other.kind, &other.writers)
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} {}", self.kind, self.writers)
    }
}

/// The first step of a history that leaves a maintained store other than the rebuilt one.
struct Red {
    case: Case,
    step: usize,
    /// The store held a clash before it.
    clashed: bool,
    /// Every difference there.
    faults: Vec<Fault>,
}

/// Steps by what became of them.
#[derive(Clone, Copy, Debug, Default)]
struct Steps {
    accepted: usize,
    refused: usize,
    /// The settled verdict takes no side.
    unresolved: usize,
    /// It takes none because a clash doesn't name its pair.
    pair_not_named: usize,
    /// Not reached after a red.
    after_a_red: usize,
    /// Not judged, from [`beside_a_clash`] on.
    beside_a_clash: usize,
}

/// `text` with the prefixes of [`parse`].
fn short(text: &str) -> String {
    [
        ("<http://example.org/", "ex:"),
        ("<http://www.w3.org/1999/02/22-rdf-syntax-ns#", "rdf:"),
        ("<http://www.w3.org/2000/01/rdf-schema#", "rdfs:"),
        ("<http://www.w3.org/2002/07/owl#", "owl:"),
        ("<http://www.w3.org/2001/XMLSchema#", "xsd:"),
    ]
    .into_iter()
    .fold(text.to_owned(), |text, (iri, prefix)| {
        text.replace(iri, prefix)
    })
    .replace('>', "")
}

/// Reads whose answer the statement is in; a blank node, which a query can't name, is a variable.
fn reads(quad: &Quad) -> [String; 4] {
    let named = |term: String, variable: &str| match term.starts_with("_:") {
        true => variable.to_owned(),
        false => term,
    };
    let s = named(quad.subject.to_string(), "?s");
    let p = &quad.predicate;
    let o = named(quad.object.to_string(), "?o");
    [
        format!("ASK {{ {s} {p} {o} }}"),
        format!("SELECT ?o {{ {s} {p} ?o }}"),
        format!("SELECT ?s {{ ?s {p} {o} }}"),
        format!("SELECT (COUNT(*) AS ?n) {{ {s} {p} ?o }}"),
    ]
}

/// The answer to `query`, its rows in one order and its blank nodes one, and its status.
fn answer(store: &StoreService, query: &str) -> (Vec<String>, String) {
    let result = store.execute_query_str(query).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
    let mut rows: Vec<String> = match json["results"]["bindings"].as_array() {
        None => vec![json["boolean"].to_string()],
        Some(rows) => (rows.iter())
            .map(|row| {
                let mut row = row.clone();
                for (_, term) in row.as_object_mut().unwrap() {
                    if term["type"] == "bnode" {
                        term["value"] = "blank".into();
                    }
                }
                row.to_string()
            })
            .collect(),
    };
    rows.sort();
    let status = (result.completeness.as_ref()).map_or("none", |status| status.as_str());
    (rows, status.to_owned())
}

/// What the store says of its data's consistency: the rules' status, and under `owl2-dl` the verdict
/// a read is told.
fn consistency(store: &StoreService) -> String {
    use crate::dl::Verdict;
    let read = "ASK { <http://example.org/i0> a <http://example.org/C0> }";
    let claim = store.execute_query_str(read).unwrap().completeness;
    let verdict = match claim.as_ref().and_then(|claim| claim.dl_verdict()) {
        None => "none",
        Some(Verdict::Consistent) => "consistent",
        Some(Verdict::Inconsistent) => "inconsistent",
        Some(Verdict::Unknown(_)) => "unknown",
    };
    format!("{:?}, DL {verdict}", store.consistency())
}

/// Every difference of a step's writers from the rebuilt oracle.
fn faults_of(step: &Step<'_>) -> Vec<Fault> {
    let mut faults: Vec<Fault> = Vec::new();
    let mut report = |kind, writer: &str, detail: String| {
        // The same difference in two writers is one, of both.
        match (faults.iter_mut()).find(|f| (f.kind, &f.detail) == (kind, &detail)) {
            Some(fault) => fault.writers = format!("{}+{writer}", fault.writers),
            None => faults.push(Fault {
                kind,
                writers: writer.to_owned(),
                detail,
            }),
        }
    };
    let [warm, cold, reopened] = step.accepted;
    if warm != cold || warm != reopened {
        let detail = format!("accepted {:?}", step.accepted);
        report(Kind::Writers, "all", detail);
    } else if (step.verdict == Settled::Accept && !warm)
        || (step.verdict == Settled::Refuse && warm)
    {
        let detail = format!("accepted {warm}, settled {:?}", step.verdict);
        report(Kind::Verdict, "all", detail);
    }
    let asserted = rows(step.oracle, ReadModel::Asserted).0;
    let (inferred, unwritable) = rows(step.oracle, ReadModel::Inferred);
    let status = consistency(step.oracle);
    let writers = ["warm", "cold", "reopened"].into_iter().zip(step.writers);
    for ((name, store), accepted) in writers.zip(step.accepted) {
        if accepted != warm {
            continue; // The oracle followed the warm writer.
        }
        if let Some((_, detail)) = differing(&asserted, &rows(store, ReadModel::Asserted).0) {
            report(Kind::Asserted, name, detail);
        }
        let (held, shown) = rows(store, ReadModel::Inferred);
        if shown != unwritable {
            let detail = format!("{shown} rows RDF can't write, rebuilt {unwritable}");
            report(Kind::Unwritable, name, detail);
        }
        if let Some((quads, detail)) = differing(&inferred, &held) {
            let told = quads.iter().flat_map(reads).find(|read| {
                let (rows, status) = answer(store, read);
                status == "complete" && rows != answer(step.oracle, read).0
            });
            match told {
                Some(read) => {
                    let detail = format!("{detail}; wrong and complete: {}", short(&read));
                    report(Kind::FalselyComplete, name, detail);
                }
                None => report(Kind::Closure, name, detail),
            }
        }
        let says = consistency(store);
        if says != status {
            let detail = format!("{says}; rebuilt {status}");
            report(Kind::Status, name, detail);
        }
    }
    faults.sort_by_key(|fault| fault.kind);
    faults
}

/// The statements only one of the two sides holds, if any, and what to print of them.
fn differing(
    rebuilt: &BTreeMap<String, Quad>,
    held: &BTreeMap<String, Quad>,
) -> Option<(Vec<Quad>, String)> {
    let only = |a: &BTreeMap<String, Quad>, b: &BTreeMap<String, Quad>| -> Vec<Quad> {
        (a.iter())
            .filter(|(text, _)| !b.contains_key(*text))
            .map(|(_, quad)| quad.clone())
            .collect()
    };
    let texts = |quads: &[Quad]| -> Vec<String> {
        (quads.iter().take(6))
            .map(|quad| short(&quad.to_string()))
            .collect()
    };
    let (missing, extra) = (only(rebuilt, held), only(held, rebuilt));
    let detail = format!(
        "{} missing {:?}, {} extra {:?}",
        missing.len(),
        texts(&missing),
        extra.len(),
        texts(&extra)
    );
    let quads = [missing, extra].concat();
    (!quads.is_empty()).then_some((quads, detail))
}

/// The first red of `history` in `case`; the steps from the first that `ends` (told whether the
/// store held a clash before it) are not judged.
fn first_red(
    history: &History,
    case: Case,
    ends: impl Fn(bool) -> bool,
    steps: &mut Steps,
) -> Option<Red> {
    let (mut index, mut found) = (0, None);
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let reasoner = Arc::new(ReasonerService::new(ReasonerConfig::for_mode(case.mode)));
        let edits = history.steps.iter().cloned();
        run_steps(&reasoner, case.equality, &history.setup, edits, |step| {
            if ends(step.clashed) {
                steps.beside_a_clash += history.steps.len() - index;
                return false;
            }
            match (step.verdict, step.accepted[0]) {
                (Settled::Unresolved, _) => steps.unresolved += 1,
                (Settled::PairNotNamed, _) => steps.pair_not_named += 1,
                (_, true) => steps.accepted += 1,
                (_, false) => steps.refused += 1,
            }
            let faults = faults_of(step);
            if !faults.is_empty() {
                found = Some(Red {
                    case,
                    step: index,
                    clashed: step.clashed,
                    faults,
                });
                return false;
            }
            index += 1;
            true
        });
    }));
    if let Err(payload) = run {
        found = Some(Red {
            case,
            step: index,
            clashed: false,
            faults: vec![Fault {
                kind: Kind::Panicked,
                writers: "all".to_owned(),
                detail: panic_text(payload),
            }],
        });
    }
    if found.is_some() {
        steps.after_a_red += history.steps.len().saturating_sub(index + 1);
    }
    found
}

/// A history's statement lists: the setup's, then each step's inserted and removed.
fn list(history: &mut History, n: usize) -> &mut Vec<Quad> {
    match n.checked_sub(1) {
        None => &mut history.setup.insert,
        Some(n) if n % 2 == 0 => &mut history.steps[n / 2].0.insert,
        Some(n) => &mut history.steps[n / 2].0.remove,
    }
}

/// `history` cut to the fewest steps, restarts and statements that still show `fault` in `case`
/// (no single one of them can go), or as far as `until` allows.
fn reduced(mut history: History, case: Case, fault: &Fault, until: Instant) -> History {
    let shows = |history: &History| {
        Instant::now() < until
            && first_red(history, case, |_| false, &mut Steps::default())
                .is_some_and(|red| red.faults.iter().any(|found| found.like(fault)))
    };
    let mut changed = true;
    while changed {
        changed = false;
        for index in (0..history.steps.len()).rev() {
            let mut smaller = history.clone();
            smaller.steps.remove(index);
            if !smaller.steps.is_empty() && shows(&smaller) {
                history = smaller;
                changed = true;
                continue;
            }
            let mut smaller = history.clone();
            if std::mem::take(&mut smaller.steps[index].1) && shows(&smaller) {
                history = smaller;
                changed = true;
            }
        }
        for n in 0..=2 * history.steps.len() {
            let mut width = list(&mut history, n).len();
            while width > 0 {
                let mut offset = 0;
                while offset < list(&mut history, n).len() {
                    let mut smaller = history.clone();
                    let quads = list(&mut smaller, n);
                    quads.drain(offset..(offset + width).min(quads.len()));
                    if shows(&smaller) {
                        history = smaller;
                        changed = true;
                    } else {
                        offset += width;
                    }
                }
                width /= 2;
            }
        }
    }
    history
}

fn print(history: &History) {
    let print = |verb: &str, quads: &[Quad]| {
        for quad in quads {
            println!("  {verb} {} .", short(&quad.to_string()));
        }
    };
    print("BEFORE", &history.setup.insert);
    for (index, (edit, restart)) in history.steps.iter().enumerate() {
        let restart = if *restart { ", after a restart" } else { "" };
        println!("  STEP {}{restart}", index + 1);
        print("DELETE", &edit.remove);
        print("INSERT", &edit.insert);
    }
}

/// What a run of seeds found.
#[derive(Default)]
struct Found {
    /// Red runs where [`open_in`] or [`beside_a_clash`] says a fault is open, and elsewhere.
    inside: usize,
    outside: usize,
    /// Runs of reduced histories that are red elsewhere.
    outside_reduced: usize,
    /// Runs with a wrong read told `complete`: of drawn histories, and of reduced ones.
    told_complete: [usize; 2],
    steps: Steps,
}

/// `seed`'s history in each of `cases`. The `sweep` runs all of it and reduces what is red; the
/// other forms leave out what [`open_in`] and [`beside_a_clash`] name.
fn check_seed(seed: u64, cases: &[Case], sweep: bool, until: Instant, found: &mut Found) {
    let (shape, history) = history_of_seed(seed);
    let inside = |red: &Red| open_in(shape, red.case) || beside_a_clash(shape, red.clashed);
    let ends = |clashed| !sweep && beside_a_clash(shape, clashed);
    let reds = (cases.iter())
        .filter(|&&case| sweep || !open_in(shape, case))
        .filter_map(|&case| first_red(&history, case, ends, &mut found.steps))
        .collect();
    let name = format!("seed={seed} {shape:?}");
    settle(&name, &history, reds, &inside, sweep, until, found);
    // Within one commit the store does use the derived facts that RDF can't write
    // (docs/limits.md), so there nothing is open, in any case.
    if matches!(shape, Shape::TwoSpellings | Shape::LiteralSubject) {
        let whole = history.in_one_commit();
        let reds = (self::cases().into_iter())
            .filter_map(|case| first_red(&whole, case, |_| false, &mut found.steps))
            .collect();
        let name = format!("{name} in one commit");
        settle(&name, &whole, reds, &|_| false, sweep, until, found);
    }
}

/// Prints and counts the `reds` of `history`; for a sweep also each distinct difference on a
/// reduced history, with the cases that show it.
fn settle(
    name: &str,
    history: &History,
    reds: Vec<Red>,
    inside: &dyn Fn(&Red) -> bool,
    sweep: bool,
    until: Instant,
    found: &mut Found,
) {
    let complete = |red: &Red| (red.faults.iter()).any(|f| f.kind == Kind::FalselyComplete);
    let place = |red: &Red| if inside(red) { "inside" } else { "OUTSIDE" };
    for red in &reds {
        found.told_complete[0] += usize::from(complete(red));
        match inside(red) {
            true => found.inside += 1,
            false => found.outside += 1,
        }
        let (case, step) = (red.case, red.step + 1);
        for fault in &red.faults {
            let detail = &fault.detail;
            println!(
                "RED {name} {case} {} {fault} step {step}: {detail}",
                place(red)
            );
        }
    }
    if !sweep {
        return;
    }
    let mut left: Vec<(Case, usize, Fault)> = (reds.into_iter())
        .flat_map(|red| (red.faults.into_iter()).map(move |fault| (red.case, red.step, fault)))
        .collect();
    while !left.is_empty() {
        let (case, step, fault) = left.remove(0);
        let mut start = history.clone();
        start.steps.truncate(step + 1);
        let small = reduced(start, case, &fault, until);
        let mut also = Vec::new();
        for other in cases() {
            let Some(red) = first_red(&small, other, |_| false, &mut Steps::default()) else {
                continue;
            };
            found.told_complete[1] += usize::from(complete(&red));
            found.outside_reduced += usize::from(!inside(&red));
            for shown in &red.faults {
                also.push(format!("{other} {} {shown}", place(&red)));
                left.retain(|(case, _, fault)| {
                    case.to_string() != other.to_string() || !fault.like(shown)
                });
            }
        }
        let cut = if Instant::now() < until {
            ""
        } else {
            " (cut short)"
        };
        println!("REDUCED{cut} {name} {case} {fault}; red in {also:?}");
        print(&small);
        println!("END");
    }
}

/// The default form's seeds, one of each shape in [`SHAPES`]' order. Those of the five shapes with
/// no line in [`open_in`] were each seen to turn red when the maintenance their shape is for was
/// broken on purpose. Another draw of the same shape may not (an old violation shows on 13, not on
/// 5), so that is to be checked again when the generator changes. The other three shapes have
/// faults that are open, and their own tests.
const DEFAULT_SEEDS: [u64; 8] = [0, 1, 2, 3, 4, 13, 6, 7];

/// Spec: docs/spec/reasoning-semantics.md, "Maintenance" and "Consistency": after every commit
/// of a history the warm, cold and reopened stores hold the statements written and the inferences
/// a rebuild from them gives, refuse exactly the commits that bring a new violation, and say the
/// rebuild's consistency; and no read is told `complete` where they don't. No red is excused.
///
/// - By default [`DEFAULT_SEEDS`] in each mode, the equality settings in turn; with
///   `NRESE_CHECK_TIER=nightly`, 5 seeds of each shape in every mode and setting. Neither runs what
///   has an open fault ([`open_in`]), whose own tests are below.
/// - `NRESE_HISTORY_SEEDS=first..end` runs those seeds whole, in every mode and setting, reduces
///   what is red, and stops after `NRESE_HISTORY_DEADLINE_S` seconds, saying how far it came. Its
///   line counts the reds where a fault is open and elsewhere apart.
///
/// Not compared: support sets and the views restricted by them, the kept rule program, the record
/// of the lists, the DL upper bound and the QL rewriting's certificate. A store that holds the
/// rebuild's statements and a stale one of these passes. Nor is a step's verdict judged where the
/// settled one takes no side ([`Settled::Unresolved`], [`Settled::PairNotNamed`]); the rest of the
/// step is, and the line counts these steps.
#[test]
fn maintained_histories_equal_a_rebuild() {
    let range = std::env::var("NRESE_HISTORY_SEEDS").ok().map(|range| {
        let (first, end) = range.split_once("..").expect("seed range first..end");
        first.parse::<u64>().unwrap()..end.parse::<u64>().unwrap()
    });
    let nightly = std::env::var("NRESE_CHECK_TIER").is_ok_and(|tier| tier == "nightly");
    let seconds = std::env::var("NRESE_HISTORY_DEADLINE_S").map_or(3600, |seconds| {
        seconds.parse().expect("a number of seconds")
    });
    let until = Instant::now() + Duration::from_secs(seconds);
    let every = cases();
    let sweep = range.is_some();
    let whole = sweep || nightly;
    let form = match (sweep, nightly) {
        (true, _) => "sweep",
        (_, true) => "nightly",
        _ => "default",
    };
    let seeds: Vec<u64> = match range {
        Some(range) => range.collect(),
        None if nightly => (0..5 * SHAPES.len() as u64).collect(),
        None => DEFAULT_SEEDS.to_vec(),
    };
    assert!(!seeds.is_empty(), "no seed to run");
    let (mut ran, mut found) = (0, Found::default());
    for &seed in &seeds {
        if Instant::now() >= until {
            break;
        }
        let turn = |index: &usize| whole || index % 3 == (index / 3 + seed as usize) % 3;
        let cases: Vec<Case> = (0..every.len()).filter(turn).map(|i| every[i]).collect();
        check_seed(seed, &cases, sweep, until, &mut found);
        ran += 1;
    }
    println!(
        "SWEEP {form} first={} ran={ran} red inside={} OUTSIDE={} (in reductions {}) \
         told-complete-and-wrong={} (in reductions {}) {:?}",
        seeds[0],
        found.inside,
        found.outside,
        found.outside_reduced,
        found.told_complete[0],
        found.told_complete[1],
        found.steps,
    );
    let red = found.inside + found.outside;
    assert_eq!(red, 0, "maintained stores differ from their rebuild");
    assert_eq!(ran, seeds.len(), "the deadline passed first");
}

/// A history as text: the statements before it, then each step's inserted and removed ones.
type Told<'a> = (&'a str, &'a [(&'a str, &'a str)]);

/// Fails if any of `histories` is red in `mode` and `equality`, showing each that is: an open
/// fault's own test. Each history shows only its fault, so any red is that fault, or a part of it
/// that a fix left.
fn expect_no_red(mode: ReasoningMode, equality: Equality, histories: &[Told<'_>]) {
    let case = Case { mode, equality };
    let mut reds = Vec::new();
    for (n, (before, steps)) in histories.iter().enumerate() {
        let edit = |insert: &str, remove: &str| Edit {
            insert: parse(insert),
            remove: parse(remove),
        };
        let history = History {
            setup: edit(before, ""),
            steps: (steps.iter())
                .map(|(insert, remove)| (edit(insert, remove), false))
                .collect(),
        };
        if let Some(red) = first_red(&history, case, |_| false, &mut Steps::default()) {
            let step = red.step + 1;
            for fault in &red.faults {
                let detail = &fault.detail;
                reds.push(format!("history {}, step {step}: {fault}: {detail}", n + 1));
            }
        }
    }
    assert!(reds.is_empty(), "{case}: {reds:#?}");
}

/// Not a fault of its own: the default and nightly forms leave something out as long as
/// [`open_in`] or [`beside_a_clash`] names it, so the list of known faults isn't empty before both
/// name nothing.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn the_table_of_open_faults_leaves_nothing_out() {
    let mut left_out = Vec::new();
    for shape in SHAPES {
        for case in cases() {
            if open_in(shape, case) {
                left_out.push(format!("{shape:?} {case}"));
            }
        }
        if beside_a_clash(shape, true) {
            left_out.push(format!("{shape:?} beside a clash"));
        }
    }
    assert!(left_out.is_empty(), "not run: {left_out:?}");
}

/// Known open fault: the equality of a value's two spellings is lost to the next commit.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_later_commit_copies_a_statement_to_the_other_spelling() {
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Representatives,
        &[(
            "ex:d0 a owl:FunctionalProperty . ex:i0 ex:d0 \"1\"^^xsd:int , \"01\"^^xsd:int .",
            &[("ex:i1 ex:d1 \"1\"^^xsd:int .", "")],
        )],
    );
}

/// Known open fault: a clash through a literal as subject is lost to the next commit.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_later_commit_is_refused_for_a_clash_through_a_literal_subject() {
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Representatives,
        &[(
            "ex:p0 owl:inverseOf ex:p1 . ex:i0 ex:p0 \"v\" .",
            &[("ex:p1 rdfs:domain xsd:integer .", "")],
        )],
    );
}

/// Known open fault: beside an old clash, a commit's verdict misses what an inverse expression
/// gave. Both ways: a new clash accepted, and one the edit takes away refused.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_commit_beside_an_old_clash_reads_an_inverse_expression() {
    let before = "ex:C0 a owl:Nothing . _:i owl:inverseOf ex:p0 . ex:i0 ex:p0 ex:i1 . \
                  ex:i1 a ex:C2 .";
    let new = [("_:i rdfs:domain owl:Nothing .", "")];
    let gone = [
        ("_:i rdfs:domain ex:C1 .", ""),
        ("ex:C1 owl:disjointWith ex:C2 .", "ex:i0 ex:p0 ex:i1 ."),
    ];
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Representatives,
        &[(before, &new), (before, &gone)],
    );
}

/// Known open fault: under compact equality a rebuild doesn't check a literal against a datatype
/// that has an alias, and a commit does.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_compact_rebuild_checks_a_literal_against_an_aliased_datatype() {
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Compact,
        &[(
            "ex:t owl:sameAs xsd:integer . ex:p0 rdfs:range xsd:integer .",
            &[("ex:i0 ex:p0 \"bad\"^^xsd:integer .", "")],
        )],
    );
}

/// Known open fault: under compact equality a commit that makes two values one is accepted, where
/// one of them joined its class in an earlier commit.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_compact_commit_is_refused_for_two_values_made_one() {
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Compact,
        &[(
            "",
            &[
                (
                    "ex:i0 owl:sameAs ex:i1 . ex:p0 a owl:FunctionalProperty . \
                     ex:i1 ex:p0 ex:i2 , 42 .",
                    "",
                ),
                ("ex:i2 owl:sameAs 43 .", ""),
            ],
        )],
    );
}

/// Known open fault: a statement that only a literal as subject still supports outlives its delete,
/// and `owl2-dl` tells a read of it `complete`.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_read_of_a_statement_left_behind_is_not_told_complete() {
    expect_no_red(
        ReasoningMode::Owl2Dl,
        Equality::Representatives,
        &[(
            "ex:p0 owl:inverseOf ex:p3 ; a owl:SymmetricProperty . ex:i0 ex:p0 \"v\" .",
            &[("", "ex:i0 ex:p0 \"v\" .")],
        )],
    );
}

/// Known open fault: under compact equality a commit that deletes a statement from a named graph
/// and merges a class of one of its terms keeps the statement as inferred. Under `owl2-dl` a read of
/// it is told `complete`. Rare, and on none of the pinned seeds, so [`open_in`] has no line for it.
#[test]
#[ignore = "known open fault: scripts/lib/known-faults.tsv"]
fn a_compact_merge_drops_a_statement_deleted_from_a_named_graph() {
    expect_no_red(
        ReasoningMode::Owl2Rl,
        Equality::Compact,
        &[(
            "ex:i2 ex:p1 ex:i1 . \
             ex:g1 { ex:i2 ex:p1 ex:i3 . ex:i1 ex:p1 ex:i0 . ex:p1 a owl:FunctionalProperty }",
            &[("ex:i1 owl:sameAs ex:i2 .", "ex:g1 { ex:i1 ex:p1 ex:i0 }")],
        )],
    );
}
