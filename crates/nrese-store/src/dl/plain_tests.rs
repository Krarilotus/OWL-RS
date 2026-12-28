//! Spec: a change `nrese_owl::all_plain` takes leaves the ontology as its base's was read, but
//! for the assertions and annotations changed: the reader itself is the judge ([`Judge`]), over
//! every statement of random stores and of kept ontologies, and over random transactions.

use super::cancellation_tests::Draw;
use super::pending_reading_tests::alone;
use super::*;
use crate::dl::bounds::transaction_keeps_record;
use nrese_owl::{DataRange, RangeId};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term, Triple};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::collections::BTreeSet;

const PREFIXES: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// What a store may say beside its data, each drawn for one store in five: all that makes the
/// kind of a name, or of a statement, hang on something else.
const SCHEMA: [&str; 25] = [
    ":h a owl:Ontology .",
    ":h a owl:Ontology ; :q \"v\" .",
    ":h a owl:Ontology ; :u \"v\" ; rdfs:label \"h\" .",
    ":q a owl:FunctionalProperty .",
    ":u a owl:FunctionalProperty .",
    ":r a owl:SymmetricProperty .",
    ":u rdfs:range :C .",
    ":q rdfs:domain :A .",
    ":q rdfs:subPropertyOf :r .",
    ":q a owl:ObjectProperty .",
    ":q a owl:DatatypeProperty .",
    ":p a rdfs:Class .",
    ":C a rdfs:Datatype .",
    ":d rdfs:range :D .",
    ":n a owl:AnnotationProperty .",
    ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :u ; owl:someValuesFrom :C ] .",
    ":A owl:hasKey ( :u ) .",
    ":a :q :b . [ a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty :q ; \
     owl:annotatedTarget :b ; :u \"why\" ] .",
    "[ a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :u ; \
     owl:targetValue \"v\" ] .",
    "[ a owl:Restriction ; owl:onProperty :n ; owl:hasSelf true ; owl:hasKey ( :q ) ] .",
    ":n rdfs:label \"n\" . :B owl:equivalentClass [ a owl:Restriction ; owl:onProperty :n ; \
     owl:hasValue :b ] .",
    ":S sh:path :q .",
    ":a :s <<( :a :u :b )>> .",
    "_:x :q :b ; a :C .",
    ":a owl:sameAs :c .",
];

/// A base whose `rdf:type` has no name as a value, and an axiom that reads otherwise once it has.
const UNTYPED: &str = ":x rdf:type \"v\" . \
     :A rdfs:subClassOf [ owl:onProperty rdf:type ; owl:hasSelf true ] . ";

/// What the reader made of one state: its assertions, and everything else it says of it. An
/// expression's id follows the order its class came in, so an axiom is told by its kind and the
/// properties it names; that a property needs a declaration is no finding any status tells.
struct Reading {
    assertions: BTreeSet<[u64; 3]>,
    annotated: BTreeSet<u64>,
    rest: Vec<String>,
    clean: bool,
}

/// A class expression by what it says: its operands in the order of their texts, as their ids,
/// and with them their order, follow the order the expressions came in.
fn class_text(ontology: &Ontology, id: ExprId) -> String {
    let class = |id: &ExprId| class_text(ontology, *id);
    let range = |id: &RangeId| range_text(ontology, *id);
    match ontology.class(id) {
        ClassExpr::And(xs) => format!("And{}", sorted(xs.iter().map(class))),
        ClassExpr::Or(xs) => format!("Or{}", sorted(xs.iter().map(class))),
        ClassExpr::Not(x) => format!("Not({})", class(x)),
        ClassExpr::Some(p, x) => format!("Some({p:?} {})", class(x)),
        ClassExpr::All(p, x) => format!("All({p:?} {})", class(x)),
        ClassExpr::Min(n, p, x) => format!("Min({n:?} {p:?} {})", class(x)),
        ClassExpr::Max(n, p, x) => format!("Max({n:?} {p:?} {})", class(x)),
        ClassExpr::Exact(n, p, x) => format!("Exact({n:?} {p:?} {})", class(x)),
        ClassExpr::DataSome(p, r) => format!("DataSome({p} {})", range(r)),
        ClassExpr::DataAll(p, r) => format!("DataAll({p} {})", range(r)),
        ClassExpr::DataMin(n, p, r) => format!("DataMin({n:?} {p} {})", range(r)),
        ClassExpr::DataMax(n, p, r) => format!("DataMax({n:?} {p} {})", range(r)),
        ClassExpr::DataExact(n, p, r) => format!("DataExact({n:?} {p} {})", range(r)),
        // Of terms alone.
        ClassExpr::Class(_)
        | ClassExpr::Thing
        | ClassExpr::Nothing
        | ClassExpr::OneOf(_)
        | ClassExpr::HasValue(..)
        | ClassExpr::HasSelf(_)
        | ClassExpr::DataHasValue(..) => format!("{:?}", ontology.class(id)),
    }
}

/// [`class_text`] of a data range.
fn range_text(ontology: &Ontology, id: RangeId) -> String {
    let range = |id: &RangeId| range_text(ontology, *id);
    match ontology.range(id) {
        DataRange::And(rs) => format!("And{}", sorted(rs.iter().map(range))),
        DataRange::Or(rs) => format!("Or{}", sorted(rs.iter().map(range))),
        DataRange::Not(r) => format!("Not({})", range(r)),
        DataRange::Literal
        | DataRange::Datatype(_)
        | DataRange::OneOf(_)
        | DataRange::Restriction(..) => format!("{:?}", ontology.range(id)),
    }
}

/// The operands' texts in their order, each as it is: quoted, a text would double its escapes at
/// each level it is nested in. Each is one word or one bracket, so no two sets read alike.
fn sorted(texts: impl Iterator<Item = String>) -> String {
    let mut texts: Vec<String> = texts.collect();
    texts.sort();
    format!("[{}]", texts.join(", "))
}

/// An axiom in full, its expressions and ranges by what they say.
fn said(ontology: &Ontology, axiom: &Axiom) -> String {
    let kind = std::mem::discriminant(axiom);
    let class = |id: &ExprId| class_text(ontology, *id);
    let range = |id: &RangeId| range_text(ontology, *id);
    match axiom {
        Axiom::SubClassOf(a, b) => format!("{kind:?} {} {}", class(a), class(b)),
        Axiom::EquivalentClasses(xs) | Axiom::DisjointClasses(xs) => {
            format!("{kind:?} {}", sorted(xs.iter().map(class)))
        }
        Axiom::DisjointUnion(c, xs) => {
            format!("{kind:?} {} {}", class(c), sorted(xs.iter().map(class)))
        }
        Axiom::ObjectPropertyDomain(p, x) | Axiom::ObjectPropertyRange(p, x) => {
            format!("{kind:?} {p:?} {}", class(x))
        }
        Axiom::DataPropertyDomain(p, x) => format!("{kind:?} {p} {}", class(x)),
        Axiom::DataPropertyRange(p, r) | Axiom::DatatypeDefinition(p, r) => {
            format!("{kind:?} {p} {}", range(r))
        }
        Axiom::HasKey(x, objects, data) => {
            format!("{kind:?} {} {objects:?} {data:?}", class(x))
        }
        Axiom::ClassAssertion(x, s) => format!("{kind:?} {} {s}", class(x)),
        Axiom::Declaration(..)
        | Axiom::SubObjectPropertyOf(..)
        | Axiom::EquivalentObjectProperties(_)
        | Axiom::DisjointObjectProperties(_)
        | Axiom::InverseObjectProperties(..)
        | Axiom::ObjectCharacteristic(..)
        | Axiom::SubDataPropertyOf(..)
        | Axiom::EquivalentDataProperties(_)
        | Axiom::DisjointDataProperties(_)
        | Axiom::FunctionalDataProperty(_)
        | Axiom::ObjectPropertyAssertion(..)
        | Axiom::NegativeObjectPropertyAssertion(..)
        | Axiom::DataPropertyAssertion(..)
        | Axiom::NegativeDataPropertyAssertion(..)
        | Axiom::SameIndividual(_)
        | Axiom::DifferentIndividuals(_) => format!("{axiom:?}"),
    }
}

/// The reader's findings. One names an axiom by its position, which any assertion before it
/// moves: it is told by the axiom there. That a property needs a declaration isn't one.
fn findings(ontology: &Ontology) -> Vec<String> {
    use nrese_owl::Diagnostic::{
        AnonymousIndividual, GlobalRestriction, NonSimpleProperty, UndeclaredProperty,
    };
    let at = |axiom: usize| (ontology.axioms.get(axiom)).map(|axiom| said(ontology, axiom));
    let told = ontology.diagnostics.iter().filter_map(|d| {
        Some(match d {
            UndeclaredProperty { .. } => return None,
            AnonymousIndividual { node, what, axioms } => {
                let axioms = axioms.map(|axiom| axiom.map(at));
                format!("AnonymousIndividual {node} {what} {axioms:?}")
            }
            NonSimpleProperty {
                property,
                axiom,
                what,
            } => format!("NonSimpleProperty {property} {what} {:?}", at(*axiom)),
            GlobalRestriction { term, axiom, what } => {
                format!("GlobalRestriction {term} {what} {:?}", at(*axiom))
            }
            other => format!("{other:?}"),
        })
    });
    told.collect()
}

/// `None` where the ontology didn't fit the memory it is read within.
fn reading(store: &StoreService, snapshot: &Snapshot) -> Option<Reading> {
    let kept = read_ontology(store, snapshot, &|| false).ok()?;
    let ontology = kept.value();
    let rdf_type = snapshot.lookup(NamedNodeRef::new_unchecked(RDF_TYPE).into());
    let (mut assertions, mut rest) = (BTreeSet::new(), Vec::new());
    for axiom in &ontology.axioms {
        match axiom {
            Axiom::ObjectPropertyAssertion(p, s, o) | Axiom::DataPropertyAssertion(p, s, o) => {
                assertions.insert([*s, *p, *o]);
            }
            Axiom::ClassAssertion(class, s) => match ontology.class(*class) {
                ClassExpr::Class(c) => {
                    assertions.insert([*s, rdf_type.unwrap().raw(), *c]);
                }
                _ => rest.push(said(ontology, axiom)),
            },
            _ => rest.push(said(ontology, axiom)),
        }
    }
    rest.extend(findings(ontology));
    rest.push(format!(
        "{:?} {:?}",
        ontology.annotation_schema, ontology.shacl
    ));
    rest.sort();
    Some(Reading {
        assertions,
        annotated: ontology.annotation_uses.iter().copied().collect(),
        rest,
        clean: left_out(ontology, &consistency::nameless).is_none(),
    })
}

impl Reading {
    /// Whether the reader takes the statement as an assertion or an annotation.
    fn takes(&self, statement: &[u64; 3]) -> bool {
        self.assertions.contains(statement) || self.annotated.contains(&statement[1])
    }
}

fn unlimited() -> Arc<nrese_exec::Budget> {
    Arc::new(nrese_exec::Budget::unlimited())
}

/// A state of the data and what the reader made of it: the measure of a change of it.
struct Judge<'a> {
    store: &'a StoreService,
    base: Snapshot,
    before: Reading,
}

/// What a change was: taken for plain, altering what the reader says beside the statements
/// changed, and, where it was taken wrongly, how.
struct Judged {
    taken: bool,
    altering: bool,
    wrong: Option<String>,
}

impl Judge<'_> {
    fn transaction(
        &self,
        inserted: &[Quad],
        deleted: &[Quad],
    ) -> nrese_engine::PrivateTransaction<'_> {
        let mut tx = self.store.engine().speculative(unlimited());
        for q in deleted {
            tx.remove(q.as_ref()).unwrap();
        }
        for q in inserted {
            tx.try_insert(q.as_ref()).unwrap();
        }
        tx
    }

    /// The change against a full read of what it leaves: what the reader says beside the
    /// statements changed, each of those taken, and (`status`, over a published base) what a
    /// read of it is told.
    fn change(&self, inserted: &[Quad], deleted: &[Quad], status: bool) -> Option<Judged> {
        let tx = self.transaction(inserted, deleted);
        let triples = |quads: Vec<nrese_engine::EncodedQuad>| -> BTreeSet<[u64; 3]> {
            (quads.into_iter())
                .map(crate::dl::bounds::quad_triple)
                .collect()
        };
        let added = triples(tx.inserted().collect());
        let removed = triples(tx.deleted().collect());
        let taken = transaction_keeps_record(&tx);
        let pending = tx.pending_snapshot().unwrap();
        let after = reading(self.store, &pending)?;
        let altering = self.before.rest != after.rest;
        PendingAnswers::keep_changes(&pending, &tx, &nrese_exec::Envelope::unlimited());
        let at = Revision::Pending {
            base: &self.base,
            snapshot: &pending,
            deletes: !deleted.is_empty(),
            cancel: &CancellationToken::new(),
        };
        let told = || reads_differently(self.store, at);
        let own = || alone(|| reads_differently(self.store, at));
        let stayed = self.before.assertions.difference(&removed);
        let wrong = taken
            && (altering
                || !stayed.eq(after.assertions.difference(&added))
                || !added.iter().all(|statement| after.takes(statement))
                || status && told() != own());
        let only = |a: &[String], b: &[String]| -> Vec<String> {
            (a.iter().filter(|said| !b.contains(said)).take(9).cloned()).collect()
        };
        let wrong = wrong.then(|| {
            format!(
                "+ {inserted:?} - {deleted:?}: told {:?}, its own ontology {:?}\n  said no more: \
                 {:#?}\n  said anew: {:#?}",
                status.then(told),
                status.then(own),
                only(&self.before.rest, &after.rest),
                only(&after.rest, &self.before.rest),
            )
        });
        Some(Judged {
            taken,
            altering,
            wrong,
        })
    }
}

/// Changes by kind (a deletion, an insertion, several): taken; refused, and altering what the
/// reader says; refused, and leaving it.
type Counts = [[usize; 3]; 3];

fn count(counts: &mut Counts, kind: usize, judged: &Judged) {
    let column = match (judged.taken, judged.altering) {
        (true, _) => 0,
        (false, true) => 1,
        (false, false) => 2,
    };
    counts[kind][column] += 1;
}

/// Names OWL 2 DL has no individual of: the reader leaves out the assertion that has one.
const RESERVED: [&str; 4] = [
    OWL_THING,
    "http://www.w3.org/2001/XMLSchema#integer",
    "http://www.w3.org/2000/01/rdf-schema#label",
    "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil",
];

/// A random statement about the names of [`SCHEMA`] and names of its own.
fn statement(r: &mut Draw) -> Quad {
    let ex = |local: &str| NamedNode::new_unchecked(format!("urn:test:{local}"));
    let subjects = ["a", "b", "c", "a", "b", "h", "q", "A"];
    let subject = match r.below(24) {
        0 => NamedNode::new_unchecked(OWL_THING),
        1 => NamedNode::new_unchecked("http://www.w3.org/ns/shacl#path"),
        _ => ex(r.pick(&subjects)),
    };
    let literal: Term = match r.below(5) {
        0 => Literal::new_typed_literal("3", xsd::INTEGER).into(),
        1 => Literal::new_language_tagged_literal_unchecked("v", "en").into(),
        2 => Literal::new_typed_literal("v", Datatype::new(ex("T")).unwrap()).into(),
        _ => Literal::new_simple_literal("v").into(),
    };
    if r.below(4) == 0 {
        let class = match r.below(12) {
            0 => NamedNode::new_unchecked(OWL_THING),
            _ => ex(r.pick(&["A", "C", "D", "E", "F"])),
        };
        let typed = NamedNode::new_unchecked(RDF_TYPE);
        return Quad::new(subject, typed, class, GraphName::DefaultGraph);
    }
    let predicate = match r.below(12) {
        0 => NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#label"),
        1 => NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#versionInfo"),
        _ => ex(r.pick(&["p", "d", "n", "q", "q", "u", "u", "r", "s", "t"])),
    };
    let object: Term = match r.below(16) {
        0 => Triple::new(ex("a"), ex("u"), ex("b")).into(),
        1 => NamedNode::new_unchecked("http://www.w3.org/ns/shacl#path").into(),
        2 => NamedNode::new_unchecked(r.pick(&RESERVED)).into(),
        n if n < 10 => ex(r.pick(&["a", "b", "c", "h", "A", "q"])).into(),
        _ => literal,
    };
    Quad::new(subject, predicate, object, GraphName::DefaultGraph)
}

/// Whether a base may state it: `literals` are the properties whose values are literals there,
/// `nodes` those whose values are names. A reserved name may stand anywhere, where the reader
/// leaves the statement out.
fn well_formed(q: &Quad, literals: &[&str], nodes: &[&str]) -> bool {
    let own = |iri: &str| iri.starts_with("urn:test:");
    let among = |names: &[&str]| {
        let name = q.predicate.as_str().strip_prefix("urn:test:");
        name.is_some_and(|name| names.contains(&name))
    };
    let object = match &q.object {
        Term::NamedNode(object) => match own(object.as_str()) {
            true => !among(literals),
            false => RESERVED.contains(&object.as_str()),
        },
        Term::Literal(_) => !among(nodes),
        _ => false,
    };
    let subject = q.subject.to_string();
    let subject = subject.trim_matches(['<', '>']);
    (own(subject) || RESERVED.contains(&subject)) && object
}

/// Spec (`nrese_owl::all_plain`, its rules on kinds included): over random stores with
/// ontology headers, undeclared properties under characteristics, domains and keys, names of two
/// kinds, reifiers, triple terms, reserved names as values, SHACL content and an `rdf:type` whose
/// one value is a literal, with a bare second kind counted and fatal, the deletion of every
/// statement by itself, random insertions by themselves and random transactions of several: where
/// `bounds::keeps_record` takes a change, over a base with nothing left out or with a part of it,
/// the reader reads every changed statement as an assertion or an annotation, all else it says of
/// the pending state is what it says of the base, whether the ontology has keys too, and the
/// status is what a full read tells. `NRESE_FUZZ_SEED` (default 0) varies the stores; each run
/// prints how many it judged, how many of them hold each statement of [`SCHEMA`], and how many
/// changes were taken, how many refused changes do alter the reading, and how many don't.
#[test]
fn a_plain_change_leaves_the_rest_of_the_ontology_as_it_was_read() {
    const STORES: usize = 60;
    let fuzz: u64 = (std::env::var("NRESE_FUZZ_SEED").ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x706c_6169);
    let (mut wrong, mut drawn, mut judged, mut partly) = (Vec::new(), 0, 0, 0);
    let (mut counts, mut holding) = (Counts::default(), [0usize; SCHEMA.len()]);
    // Sixty with a clean record to take; those with a part left out, met on the way, too.
    while judged < STORES && drawn < 20 * STORES {
        drawn += 1;
        let two_kinds_bare = match judged % 2 {
            0 => nrese_owl::Treatment::Counted,
            _ => nrese_owl::Treatment::Fatal,
        };
        let store = StoreService::new(crate::StoreConfig {
            dl: crate::DlConfig {
                consistency: crate::DlConsistency::Off,
                treatments: nrese_owl::Treatments {
                    two_kinds_bare,
                    ..nrese_owl::Treatments::default()
                },
                ..crate::DlConfig::default()
            },
            ..crate::StoreConfig::in_memory()
        });
        let store = Arc::new(store.unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
        let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        // One store in six types nothing by a name: `rdf:type` has a literal alone.
        let untyped = r.below(6) == 0;
        let mut data = String::from(match untyped {
            true => UNTYPED,
            false => ":A a owl:Class . :p a owl:ObjectProperty . :d a owl:DatatypeProperty . ",
        });
        let types = |statement: &str| statement.contains(" a ");
        let held: Vec<bool> = (SCHEMA.iter())
            .map(|statement| r.below(5) == 0 && !(untyped && types(statement)))
            .collect();
        for (statement, _) in SCHEMA.iter().zip(&held).filter(|(_, held)| **held) {
            data += statement;
            data += " ";
        }
        // Three stores in four use a property with values of one kind.
        let (mut literals, mut nodes) = (vec!["d"], vec!["p"]);
        if r.below(4) > 0 {
            for name in ["n", "q", "u", "r", "s", "t"] {
                match r.below(2) {
                    0 => literals.push(name),
                    _ => nodes.push(name),
                }
            }
        }
        let some: Vec<Quad> = (0..4 + r.below(8)).map(|_| statement(&mut r)).collect();
        let stays = |q: &&Quad| {
            well_formed(q, &literals, &nodes) && !(untyped && q.predicate.as_str() == RDF_TYPE)
        };
        for q in some.iter().filter(stays) {
            data += &format!("{} {} {} . ", q.subject, q.predicate, q.object);
        }
        let insert = crate::SparqlUpdateRequest::new(format!("{PREFIXES}INSERT DATA {{ {data} }}"));
        let committed = pipeline.apply(
            crate::MutationCommand::Update(insert),
            &crate::Requester::all(),
            &crate::MutationTicket::new(),
        );
        if committed.is_err() {
            continue;
        }
        let base = store.engine().snapshot();
        let before = reading(&store, &base).unwrap();
        match before.clean {
            true => judged += 1,
            false => partly += 1,
        }
        for (times, held) in holding.iter_mut().zip(held) {
            *times += usize::from(held);
        }
        let stated = statements(&base);
        let judge = Judge {
            store: &store,
            base,
            before,
        };
        // (the kind of change, inserted, deleted)
        let mut changes: Vec<(usize, Vec<Quad>, Vec<Quad>)> = Vec::new();
        changes.extend(stated.iter().map(|q| (0, vec![], vec![q.clone()])));
        changes.extend((0..16).map(|_| (1, vec![statement(&mut r)], vec![])));
        for _ in 0..16 {
            let inserted = (0..1 + r.below(3)).map(|_| statement(&mut r)).collect();
            let deleted = (0..r.below(3)).map(|_| r.pick(&stated)).collect();
            changes.push((2, inserted, deleted));
        }
        for (kind, inserted, deleted) in changes {
            let found = judge.change(&inserted, &deleted, true).unwrap();
            count(&mut counts, kind, &found);
            let told = |how| format!("store {drawn}, {two_kinds_bare:?}: {how}\n  data: {data}");
            wrong.extend(found.wrong.map(told));
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: judged {judged} of {drawn} stores, and {partly} with a part left out; [taken, refused and altering, \
         refused and not] by deletion, insertion, several: {counts:?}; holding each statement of \
         the schema: {holding:?}"
    );
    none_wrong(&wrong);
    assert_eq!(judged, STORES, "of {drawn} stores drawn");
    for [taken, altering, _] in counts {
        assert!(taken > 20 && altering > 5, "too few of a kind: {counts:?}");
    }
}

/// Spec (*Mapping to RDF*: a restriction on itself needs an object property, and the reader types
/// a property without a declaration by its uses, `rdf:type` too): where `rdf:type` has a literal
/// alone, the first member of a class new to the data gives it a name as a value, and with it
/// another reading to an axiom on `rdf:type`; deleting that member takes it back. The reader's
/// findings differ, and neither change is plain. Beside another member's typing nothing turns,
/// and the insertion is plain.
#[test]
fn a_first_typing_by_a_name_that_turns_an_axiom_on_rdf_type_is_not_plain() {
    let ex = |local: &str| NamedNode::new_unchecked(format!("urn:test:{local}"));
    let typed = NamedNode::new_unchecked(RDF_TYPE);
    let member = Quad::new(ex("y"), typed, ex("Fresh"), GraphName::DefaultGraph);
    // (the case, what the base has beside, whether the member is inserted, taken, altering)
    let cases = [
        ("inserted", "", true, false, true),
        ("deleted", ":y a :Fresh .", false, false, true),
        ("inserted beside another", ":w a :Old .", true, true, false),
    ];
    let mut wrong = Vec::new();
    for (case, beside, inserting, taken, altering) in cases {
        let store = StoreService::new(crate::StoreConfig {
            dl: crate::DlConfig {
                consistency: crate::DlConsistency::Off,
                ..crate::DlConfig::default()
            },
            ..crate::StoreConfig::in_memory()
        });
        let store = Arc::new(store.unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
        let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        let insert = format!("{PREFIXES}INSERT DATA {{ {UNTYPED}{beside} }}");
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(insert)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .unwrap();
        let base = store.engine().snapshot();
        let before = reading(&store, &base).unwrap();
        let judge = Judge {
            store: &store,
            base,
            before,
        };
        let member = std::slice::from_ref(&member);
        let (inserted, deleted) = if inserting {
            (member, &[][..])
        } else {
            (&[][..], member)
        };
        let judged = judge.change(inserted, deleted, true).unwrap();
        if (judged.taken, judged.altering) != (taken, altering) || judged.wrong.is_some() {
            wrong.push(format!(
                "{case}: taken for plain {}, {taken} due; altering {}, {altering} due; {:?}",
                judged.taken, judged.altering, judged.wrong
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn statements(snapshot: &Snapshot) -> Vec<Quad> {
    let all = QuadPattern::all();
    let asserted = snapshot.quads_for_pattern_in(ReadModel::Asserted, &all);
    (asserted.map(|q| snapshot.decode_quad(q).unwrap())).collect()
}

fn none_wrong(wrong: &[String]) {
    let shown = &wrong[..wrong.len().min(3)];
    assert!(
        wrong.is_empty(),
        "{} changes: {}",
        wrong.len(),
        shown.join("\n")
    );
}

/// Spec (the judge of the comparisons here): a finding that names the same axiom at another
/// position is the same, and one that names another axiom is another. `:x`, a blank node with
/// two named neighbours, is found with the two assertions that link it; an assertion before
/// them moves both; and the same finding with `:c :p :d` for one of them is told apart. `:D`,
/// a datatype defined twice, is found with its second definition; the finding on its first,
/// an axiom of the same kind about the same name, is told apart too.
#[test]
fn a_finding_is_told_by_the_axiom_it_names_not_by_its_position() {
    use nrese_owl::Diagnostic::AnonymousIndividual;
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let data = ":p a owl:ObjectProperty . :a :p _:x . :b :p _:x . :c :p :d .";
    super::cancellation_tests::commit(&pipeline, &format!("INSERT DATA {{ {data} }}"));
    let base = store.engine().snapshot();
    let mut tx = store.engine().speculative(unlimited());
    let ex = |local: &str| NamedNode::new_unchecked(format!("urn:test:{local}"));
    let typed = NamedNode::new_unchecked(RDF_TYPE);
    let member = Quad::new(ex("c"), typed, ex("A"), GraphName::DefaultGraph);
    tx.try_insert(member.as_ref()).unwrap();
    let pending = tx.pending_snapshot().unwrap();
    let [before, after] = [&base, &pending].map(|at| read_ontology(&store, at, &|| false).unwrap());
    let positions = |ontology: &Ontology| -> Vec<usize> {
        let found = ontology.diagnostics.iter().filter_map(|d| match d {
            AnonymousIndividual { axioms, .. } => Some(axioms.iter().flatten().copied()),
            _ => None,
        });
        found.flatten().collect()
    };
    let (at, moved) = (positions(before.value()), positions(after.value()));
    assert_eq!(
        (at.len(), moved.len()),
        (2, 2),
        "setup: one finding, two axioms"
    );
    assert_ne!(at, moved, "setup: the new assertion moves them");
    assert_eq!(
        findings(before.value()),
        findings(after.value()),
        "the same axioms at other positions"
    );
    let mut wrong = Ontology::clone(before.value());
    let assertion = |axiom: &Axiom| matches!(axiom, Axiom::ObjectPropertyAssertion(..));
    let other = (wrong.axioms.iter().enumerate())
        .position(|(position, axiom)| assertion(axiom) && !at.contains(&position))
        .expect("the third link");
    for finding in &mut wrong.diagnostics {
        if let AnonymousIndividual { axioms, .. } = finding {
            axioms[0] = Some(other);
        }
    }
    assert_ne!(
        findings(before.value()),
        findings(&wrong),
        "a finding on another axiom passed for the same"
    );

    let store = StoreService::new(crate::StoreConfig {
        dl: crate::DlConfig {
            consistency: crate::DlConsistency::Off,
            ..crate::DlConfig::default()
        },
        ..crate::StoreConfig::in_memory()
    });
    let store = Arc::new(store.unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let data = ":D a rdfs:Datatype . :D owl:equivalentClass :R , :S .";
    super::cancellation_tests::commit(&pipeline, &format!("INSERT DATA {{ {data} }}"));
    let twice = read_ontology(&store, &store.engine().snapshot(), &|| false).unwrap();
    let definitions: Vec<usize> = (twice.value().axioms.iter().enumerate())
        .filter(|(_, axiom)| matches!(axiom, Axiom::DatatypeDefinition(..)))
        .map(|(position, _)| position)
        .collect();
    let mut wrong = Ontology::clone(twice.value());
    let mut moved = 0;
    for finding in &mut wrong.diagnostics {
        if let nrese_owl::Diagnostic::GlobalRestriction { axiom, what, .. } = finding
            && what.contains("multiple definitions")
        {
            assert_eq!(definitions[1..], [*axiom], "setup: on the second of two");
            *axiom = definitions[0];
            moved += 1;
        }
    }
    assert_eq!(moved, 1, "setup: one finding");
    assert_ne!(
        findings(twice.value()),
        findings(&wrong),
        "a finding on the other definition passed for the same"
    );
}

#[path = "../../tests/w3c_owl2_suite/mod.rs"]
#[allow(dead_code)]
mod suite;

/// Spec (the same): of a kept ontology, every statement whose deletion is taken for plain is one
/// the reader took as an assertion or an annotation; and random deletions of its statements, and
/// insertions of a statement's property and value about another's subject, change nothing else
/// the reader says where they are taken. `NRESE_PLAIN_CORPUS` names the W3C's OWL 2 test cases
/// (`all.rdf`, scripts/fetch-w3c-tests.sh) or one N-Triples file. A line for each ontology says
/// what was judged, and whether the reader leaves a part of it out; one too large for the
/// store's memory isn't read, which is said. A statement a load sets
/// aside (`InvalidStatements::Quarantine`) is skipped, and said.
#[test]
#[ignore = "reads ontologies kept outside the repository: NRESE_PLAIN_CORPUS"]
fn a_plain_change_of_a_kept_ontology_leaves_the_rest_as_it_was_read() {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    /// Statements of one ontology asked one by one; of a larger one, as many evenly spread.
    const ASKED: usize = 20_000;
    let path = std::path::PathBuf::from(std::env::var_os("NRESE_PLAIN_CORPUS").expect("a path"));
    let mut ontologies: Vec<(String, Vec<Triple>)> = Vec::new();
    if path.extension().is_some_and(|e| e == "nt") {
        let file = std::io::BufReader::new(std::fs::File::open(&path).unwrap());
        let parser = RdfParser::from_format(RdfFormat::NTriples).for_reader(file);
        let name = path.file_stem().unwrap().display().to_string();
        let (mut triples, mut skipped) = (Vec::new(), 0);
        for quad in parser {
            match quad {
                Ok(quad) => triples.push(Triple::from(quad)),
                // A load by default sets such a statement aside and keeps the others.
                Err(error) if !error.ends_document() => skipped += 1,
                Err(error) => panic!("{name}: {error}"),
            }
        }
        if skipped > 0 {
            eprintln!("SKIPPED {name}: {skipped} statements that are no N-Triples");
        }
        ontologies.push((name, triples));
    } else {
        let all = suite::parse_rdf_xml(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for (name, case) in suite::cases(&all) {
            let parts = [
                ("premise", case.premise),
                ("conclusion", case.conclusion),
                ("non-conclusion", case.non_conclusion),
            ];
            for (part, text) in parts {
                if let Some(Ok(triples)) = text.map(|text| suite::parse_rdf_xml(&text)) {
                    ontologies.push((format!("{name}/{part}"), triples));
                }
            }
        }
    }
    let mut r = Draw(0x6b65_7074);
    let (mut wrong, mut judged) = (Vec::new(), 0);
    for (name, triples) in ontologies {
        let store = StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let mut tx = store.engine().transaction();
        source::intern_vocabulary(&tx);
        for t in &triples {
            let quad = Quad::new(
                t.subject.clone(),
                t.predicate.clone(),
                t.object.clone(),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let base = store.engine().snapshot();
        let Some(before) = reading(&store, &base) else {
            eprintln!("KEPT {name}: not read, {} statements", triples.len());
            continue;
        };
        let partly = if before.clean {
            ""
        } else {
            " (a part left out)"
        };
        judged += 1;
        let stated = statements(&base);
        let judge = Judge {
            store: &store,
            base,
            before,
        };
        let id = |term: nrese_rdf::TermRef<'_>| judge.base.lookup(term).unwrap().raw();
        let (mut asked, mut taken, mut declined) = (0, 0, 0);
        for q in stated.iter().step_by(stated.len().div_ceil(ASKED).max(1)) {
            asked += 1;
            let triple = [
                id(q.subject.as_ref().into()),
                id(q.predicate.as_ref().into()),
                id(q.object.as_ref()),
            ];
            let read = judge.before.takes(&triple);
            let deleting = judge.transaction(&[], std::slice::from_ref(q));
            match transaction_keeps_record(&deleting) {
                true if read => taken += 1,
                true => wrong.push(format!("{name}: {q} is taken, and not read as one")),
                false => declined += usize::from(read),
            }
        }
        let mut counts = Counts::default();
        let changes = match stated.len() {
            0 => 0,
            1..50_000 => 24,
            _ => 4,
        };
        for change in 0..changes {
            let (one, other) = (r.pick(&stated), r.pick(&stated));
            let mixed = Quad::new(
                one.subject,
                other.predicate.clone(),
                other.object.clone(),
                GraphName::DefaultGraph,
            );
            let (kind, inserted, deleted) = match change % 3 {
                0 => (0, vec![], vec![other]),
                1 => (1, vec![mixed], vec![]),
                _ => (2, vec![mixed], vec![r.pick(&stated)]),
            };
            let Some(found) = judge.change(&inserted, &deleted, false) else {
                continue;
            };
            count(&mut counts, kind, &found);
            wrong.extend(found.wrong.map(|how| format!("{name}: {how}")));
        }
        eprintln!(
            "KEPT {name}: judged, {} statements, {asked} asked, {taken} taken, {declined} \
             assertions or annotations declined, changes {counts:?}{partly}",
            stated.len()
        );
    }
    eprintln!("KEPT in all: {judged} judged, {} wrong", wrong.len());
    none_wrong(&wrong);
}
