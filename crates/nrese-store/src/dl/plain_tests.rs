//! Spec: a change `nrese_owl::all_plain` takes leaves the ontology as its base's was read, but
//! for the assertions and annotations changed: the reader itself is the judge, over every
//! statement of random stores and over random transactions.

use super::cancellation_tests::Draw;
use super::*;
use nrese_rdf::vocab::xsd;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term, Triple};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::collections::BTreeSet;

const PREFIXES: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// What a store may say beside its data, each drawn for one store in five: all that makes the
/// kind of a name, or of a statement, hang on something else.
const SCHEMA: [&str; 24] = [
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
    "rdfs:label a owl:FunctionalProperty .",
    ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :u ; owl:someValuesFrom :C ] .",
    ":A owl:hasKey ( :u ) .",
    ":a :q :b . [ a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty :q ; \
     owl:annotatedTarget :b ; :u \"why\" ] .",
    "[ a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ; owl:assertionProperty :u ; \
     owl:targetValue \"v\" ] .",
    ":S sh:path :q .",
    ":a :s <<( :a :u :b )>> .",
    "_:x :q :b ; a :C .",
    ":a owl:sameAs :c .",
];

/// What the reader made of one state: its assertions, and everything else it says of it. An
/// expression's id follows the order its class came in, so an axiom is told by its kind and the
/// properties it names; that a property needs a declaration is no finding any status tells.
struct Reading {
    assertions: BTreeSet<[u64; 3]>,
    annotated: BTreeSet<u64>,
    rest: Vec<String>,
    clean: bool,
}

fn reading(store: &StoreService, snapshot: &Snapshot) -> Reading {
    let kept = read_ontology(store, snapshot, &|| false).unwrap();
    let ontology = kept.value();
    let rdf_type = snapshot.lookup(NamedNodeRef::new_unchecked(RDF_TYPE).into());
    let (mut assertions, mut rest) = (BTreeSet::new(), Vec::new());
    for axiom in &ontology.axioms {
        let kind = std::mem::discriminant(axiom);
        rest.push(match axiom {
            Axiom::ObjectPropertyAssertion(p, s, o) | Axiom::DataPropertyAssertion(p, s, o) => {
                assertions.insert([*s, *p, *o]);
                continue;
            }
            Axiom::ClassAssertion(class, s) => match ontology.class(*class) {
                ClassExpr::Class(c) => {
                    assertions.insert([*s, rdf_type.unwrap().raw(), *c]);
                    continue;
                }
                _ => format!("{kind:?} {s}"),
            },
            Axiom::SubClassOf(..)
            | Axiom::EquivalentClasses(_)
            | Axiom::DisjointClasses(_)
            | Axiom::DisjointUnion(..) => format!("{kind:?}"),
            Axiom::ObjectPropertyDomain(p, _) | Axiom::ObjectPropertyRange(p, _) => {
                format!("{kind:?} {p:?}")
            }
            Axiom::DataPropertyDomain(p, _)
            | Axiom::DataPropertyRange(p, _)
            | Axiom::DatatypeDefinition(p, _) => format!("{kind:?} {p}"),
            Axiom::HasKey(_, objects, data) => format!("{kind:?} {objects:?} {data:?}"),
            other => format!("{other:?}"),
        });
    }
    let told = (ontology.diagnostics.iter())
        .filter(|d| !matches!(d, nrese_owl::Diagnostic::UndeclaredProperty { .. }));
    rest.extend(told.map(|d| format!("{d:?}")));
    rest.push(format!(
        "{:?} {:?}",
        ontology.annotation_schema, ontology.shacl
    ));
    rest.sort();
    Reading {
        assertions,
        annotated: ontology.annotation_uses.iter().copied().collect(),
        rest,
        clean: left_out(ontology, &consistency::nameless).is_none(),
    }
}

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
        n if n < 9 => ex(r.pick(&["a", "b", "c", "h", "A", "q"])).into(),
        _ => literal,
    };
    Quad::new(subject, predicate, object, GraphName::DefaultGraph)
}

/// Whether a base may state it with nothing left out for it alone.
fn well_formed(q: &Quad) -> bool {
    let own = |iri: &NamedNode| iri.as_str().starts_with("urn:test:");
    let object = match &q.object {
        Term::NamedNode(object) => own(object) && q.predicate.as_str() != "urn:test:d",
        Term::Literal(_) => q.predicate.as_str() != "urn:test:p",
        _ => false,
    };
    q.subject.to_string().starts_with("<urn:test:") && object
}

/// Spec (design 5b, K5.6 and K5.7, with the rules of a standing kind): over random stores with
/// ontology headers, undeclared properties under characteristics, domains and keys, names of two
/// kinds, reifiers, triple terms and SHACL content, with a bare second kind counted and fatal,
/// the deletion of every statement by itself, random insertions by themselves and random
/// transactions of several: where `bounds::keeps_record` takes a change over a clean base, the
/// reader reads every changed statement as an assertion or an annotation, all else it says of
/// the pending state is what it says of the base, whether the ontology has keys too, and the
/// status is what a full read tells. `NRESE_FUZZ_SEED` (default 0) varies the stores; each run
/// prints how many changes were taken, how many refused changes do alter the reading, and how
/// many don't.
#[test]
fn a_plain_change_leaves_the_rest_of_the_ontology_as_it_was_read() {
    const STORES: usize = 120;
    let fuzz: u64 = (std::env::var("NRESE_FUZZ_SEED").ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x706c_6169);
    let budget = || Arc::new(nrese_exec::Budget::unlimited());
    let (mut wrong, mut refused, mut unclean) = (Vec::new(), 0, 0);
    // By kind of change (a deletion, an insertion, several): taken; refused, and altering the
    // reading; refused, and leaving it.
    let mut counts = [[0usize; 3]; 3];
    for case in 0..STORES {
        let two_kinds_bare = match case % 2 {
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
        let mut data =
            String::from(":A a owl:Class . :p a owl:ObjectProperty . :d a owl:DatatypeProperty . ");
        for text in SCHEMA {
            if r.below(5) == 0 {
                data += text;
                data += " ";
            }
        }
        let drawn: Vec<Quad> = (0..4 + r.below(8)).map(|_| statement(&mut r)).collect();
        for q in drawn.iter().filter(|q| well_formed(q)) {
            data += &format!("{} {} {} . ", q.subject, q.predicate, q.object);
        }
        let insert = crate::SparqlUpdateRequest::new(format!("{PREFIXES}INSERT DATA {{ {data} }}"));
        let committed = pipeline.apply(
            crate::MutationCommand::Update(insert),
            &crate::Requester::all(),
            &crate::MutationTicket::new(),
        );
        if committed.is_err() {
            refused += 1;
            continue;
        }
        let base = store.engine().snapshot();
        let before = reading(&store, &base);
        if !before.clean {
            unclean += 1;
            continue;
        }
        let stated: Vec<Quad> = (base
            .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all()))
        .map(|q| base.decode_quad(q).unwrap())
        .collect();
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
            let mut tx = store.engine().speculative(budget());
            for q in &deleted {
                tx.remove(q.as_ref()).unwrap();
            }
            for q in &inserted {
                tx.try_insert(q.as_ref()).unwrap();
            }
            let triples = |quads: Vec<nrese_engine::EncodedQuad>| -> BTreeSet<[u64; 3]> {
                (quads.iter())
                    .map(|q| [q.subject.raw(), q.predicate.raw(), q.object.raw()])
                    .collect()
            };
            let (added, removed) = (
                triples(tx.inserted().collect()),
                triples(tx.deleted().collect()),
            );
            let keeps_record = crate::dl::bounds::keeps_record(&tx, &budget(), &|| false);
            let pending = tx.pending_snapshot().unwrap();
            let after = reading(&store, &pending);
            let same = before.rest == after.rest;
            counts[kind][match (keeps_record, same) {
                (true, _) => 0,
                (false, false) => 1,
                (false, true) => 2,
            }] += 1;
            if !keeps_record {
                continue;
            }
            let stayed = before.assertions.difference(&removed);
            let taken =
                |t: &[u64; 3]| after.assertions.contains(t) || after.annotated.contains(&t[1]);
            let at = |keeps_record| Revision::Pending {
                base: &base,
                snapshot: &pending,
                deletes: !deleted.is_empty(),
                keeps_record,
            };
            let (told, own) = (
                reads_differently(&store, at(true)),
                reads_differently(&store, at(false)),
            );
            if !same
                || !stayed.eq(after.assertions.difference(&added))
                || !added.iter().all(taken)
                || told != own
            {
                wrong.push(format!(
                    "store {case}, {two_kinds_bare:?}: + {inserted:?} - {deleted:?}: told {told:?}, \
                     its own ontology {own:?}\n  data: {data}\n  read before: {:#?}\n  after: {:#?}",
                    before.rest, after.rest
                ));
            }
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: {STORES} stores, {refused} refused, {unclean} with a part left \
         out; [taken, refused and altering, refused and not] by deletion, insertion, several: \
         {counts:?}"
    );
    let shown = wrong.len().min(3);
    assert!(
        wrong.is_empty(),
        "{} changes: {}",
        wrong.len(),
        wrong[..shown].join("\n")
    );
    assert!(
        STORES - refused - unclean >= 15,
        "{refused} refused, {unclean} with a part left out, of {STORES}"
    );
    for [taken, altering, _] in counts {
        assert!(taken > 20 && altering > 5, "too few of a kind: {counts:?}");
    }
}
