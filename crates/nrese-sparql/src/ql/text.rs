//! The one text a QL reason tells of a term, and by which the schema read chooses among terms
//! ([`nrese_owl::QlTerms::text`]): every implementation of that trait and every reason that
//! names a term writes [`reader_text`], so a tie between terms is a tie in what a reader is told.

use nrese_rdf::{NamedOrBlankNode, TermRef};

/// How a reader is told a triple term nested more than [`TEXT_DEPTH`] levels deep.
pub const DEEPER: &str = "a deeper triple term";

/// The levels of triple terms [`reader_text`] writes, as many as the Turtle parser reads.
pub const TEXT_DEPTH: usize = 64;

/// `term` as a QL reason tells it: its N-Triples 1.2 text, every blank node in it, at any depth,
/// [`nrese_owl::BLANK_NODE`], and a triple term below [`TEXT_DEPTH`] levels [`DEEPER`].
pub fn reader_text(term: TermRef<'_>) -> String {
    let mut out = String::new();
    write(term, TEXT_DEPTH, &mut out);
    out
}

/// [`reader_text`] into `out`, `depth` levels of triple terms left. Only a triple term's object
/// nests, so the recursion is at most [`TEXT_DEPTH`] deep.
fn write(term: TermRef<'_>, depth: usize, out: &mut String) {
    use std::fmt::Write as _;
    match term {
        TermRef::BlankNode(_) => out.push_str(nrese_owl::BLANK_NODE),
        TermRef::Triple(_) if depth == 0 => out.push_str(DEEPER),
        TermRef::Triple(t) => {
            out.push_str("<<( ");
            match &t.subject {
                NamedOrBlankNode::NamedNode(n) => {
                    let _ = write!(out, "{n}");
                }
                NamedOrBlankNode::BlankNode(_) => out.push_str(nrese_owl::BLANK_NODE),
            }
            let _ = write!(out, " {} ", t.predicate);
            write(t.object.as_ref(), depth - 1, out);
            out.push_str(" )>>");
        }
        term => {
            let _ = write!(out, "{term}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nrese_engine::{Engine, EngineConfig, QuadPattern, TermId, TermKind};
    use nrese_owl::{QlTerms, Statement};
    use nrese_rdf::{BlankNode, Literal, NamedNode, NamedNodeRef, Term, Triple};
    use nrese_rdf_io::{RdfFormat, RdfParser};
    use nrese_sparql_syntax::SparqlParser;

    use super::{DEEPER, TEXT_DEPTH, reader_text};
    use crate::ql::{
        Closure, Limits, OWL, QlRewriting, SnapshotTerms, compile, iri, is_stand_in, read_schema,
        schema_statements,
    };
    use crate::{QueryOptions, plan_query};

    /// Spec (the renderer's depth bound): a triple term is told whole to `TEXT_DEPTH` levels,
    /// every blank node in it as `BLANK_NODE`, and below them as `DEEPER`: two that differ
    /// only below the bound are told alike.
    #[test]
    fn a_triple_term_is_told_to_its_depth_bound() {
        let nested = |depth: usize, inner: &str| {
            let mut term = Term::Literal(Literal::new_simple_literal(inner));
            for level in 0..depth {
                let subject = BlankNode::new_unchecked(format!("b{level}"));
                let triple = Triple::new(subject, NamedNode::new_unchecked("urn:p"), term);
                term = Term::from(triple);
            }
            term
        };
        let at = reader_text(nested(TEXT_DEPTH, "x").as_ref());
        let closed = format!("\"x\"{}", " )>>".repeat(TEXT_DEPTH));
        assert!(at.ends_with(&closed), "{at}");
        assert!(!at.contains(DEEPER) && !at.contains("_:"), "{at}");
        assert_eq!(at.matches(nrese_owl::BLANK_NODE).count(), TEXT_DEPTH);
        let below = |inner| reader_text(nested(TEXT_DEPTH + 2, inner).as_ref());
        assert!(below("x").contains(DEEPER), "{}", below("x"));
        assert_eq!(below("x"), below("y"), "differing only below the bound");
    }

    /// Spec (one text in two crates): for each kind of term a reason can name, the key the QL
    /// read records for it (through `QlTerms::text`, a blank node as `BLANK_NODE`) is the text
    /// the reason prints of it. A term the store can't give back is `UNREADABLE` on both sides:
    /// `QlTerms::text` gives none for it, which the read records as `UNREADABLE`, and the
    /// reasons write that constant for a term they can't decode.
    #[test]
    fn the_key_a_term_is_chosen_by_is_the_text_its_reason_prints() {
        let kinds = [
            ("IRI", "<http://example.org/q>"),
            ("plain literal", "\"plain\""),
            ("language-tagged literal", "\"tagged\"@en"),
            ("directional literal", "\"directed\"@en--rtl"),
            (
                "typed literal",
                "\"7\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            ),
            ("blank node", "_:b"),
            (
                "nested triple term",
                "<<( _:s <http://example.org/p> <<( _:t <http://example.org/r> \"x\" )>> )>>",
            ),
        ];
        let options = QueryOptions {
            ql: Some(Arc::new(QlRewriting::new(Closure { lists: true }))),
            ..QueryOptions::default()
        };
        let query = SparqlParser::new()
            .parse_query("SELECT ?x WHERE { ?x a <http://example.org/C> }")
            .unwrap();
        let mut wrong = Vec::new();
        for (kind, object) in kinds {
            let data = format!(
                "<http://example.org/a> <http://www.w3.org/2002/07/owl#onProperty> {object} .\n\
                 <http://example.org/x> a <http://example.org/C> ."
            );
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let mut tx = engine.transaction();
            for quad in RdfParser::from_format(RdfFormat::Turtle).for_slice(data.as_bytes()) {
                tx.insert(quad.unwrap().as_ref());
            }
            tx.commit().unwrap();
            let snapshot = engine.snapshot();
            let on_property =
                NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#onProperty");
            let pattern = QuadPattern {
                predicate: snapshot.lookup(on_property.into()),
                ..QuadPattern::all()
            };
            let id = snapshot
                .quads_for_pattern(&pattern)
                .next()
                .unwrap()
                .object
                .raw();
            let statements = schema_statements(&snapshot, &|_| true);
            let ontology = read_schema(&snapshot, &statements, Closure { lists: true });
            let key = (ontology.values.as_ref().unwrap().get(&id).cloned())
                .unwrap_or_else(|| nrese_owl::BLANK_NODE.to_owned());
            let report = plan_query(&snapshot, &query, &options).unwrap().ql.unwrap();
            let printed: Vec<&str> = (report.completeness.reasons.iter())
                .map(|r| r.text.as_str())
                .filter(|text| text.contains("leaves out or alters"))
                .collect();
            if printed.is_empty() || !printed.iter().all(|text| text.contains(&key)) {
                wrong.push(format!("{kind}: key {key:?}, printed {printed:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let snapshot = engine.snapshot();
        // Tag 15 is no term's kind: no store holds this id.
        assert_eq!(
            SnapshotTerms(&snapshot).text(u64::MAX - 1),
            None,
            "an unknown id"
        );
    }

    /// Spec (one text in two crates): a term the store can't give back is told as `UNREADABLE`
    /// both where the read keys it and where a reason prints it, whatever kind its id is
    /// tagged with; so which of two tied diagnostics a reason names, and its text, doesn't
    /// follow the order of the terms' ids. Two lists without a rest, one headed by a blank
    /// node of the store and one by an id tagged as a blank node that the store can't decode,
    /// in both placements: a query's reasons are the same text.
    #[test]
    fn a_term_the_store_cant_give_back_is_told_alike_in_every_id_order() {
        let data = "<http://example.org/U1> <http://www.w3.org/2002/07/owl#unionOf> _:h1 .\n\
             _:h1 <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> <http://example.org/A> .\n\
             <http://example.org/U2> <http://www.w3.org/2002/07/owl#unionOf> _:h2 .\n\
             _:h2 <http://www.w3.org/1999/02/22-rdf-syntax-ns#first> <http://example.org/B> .\n\
             <http://example.org/x> a <http://example.org/C> .";
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_slice(data.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let statements = schema_statements(&snapshot, &|_| true);
        let union_of = iri(&snapshot, OWL, "unionOf").unwrap().raw();
        let head = |class: &str| {
            let class = snapshot
                .lookup(NamedNodeRef::new_unchecked(class).into())
                .unwrap()
                .raw();
            (statements.iter())
                .find(|s| s.triple[0] == class && s.triple[1] == union_of)
                .unwrap()
                .triple[2]
        };
        let heads = [head("http://example.org/U1"), head("http://example.org/U2")];
        // Tagged as a blank node, past every term the dictionary holds and below the
        // stand-in individuals' ids: no term of the store.
        let unreadable = TermId::kind_range(TermKind::BlankNode).1.raw() - (1 << 33);
        assert!(snapshot.decode(TermId::from_raw(unreadable)).is_none());
        assert!(!is_stand_in(unreadable));
        let thing = iri(&snapshot, OWL, "Thing").map(TermId::raw);
        let query = SparqlParser::new()
            .parse_query("SELECT ?x WHERE { ?x a <http://example.org/C> }")
            .unwrap();
        let nrese_sparql_syntax::Query::Select { pattern, .. } = query else {
            unreachable!("a SELECT")
        };
        let reasons = |replaced: u64| {
            let statements: Vec<Statement> = (statements.iter())
                .map(|&s| {
                    let mut s = s;
                    for t in &mut s.triple {
                        if *t == replaced {
                            *t = unreadable;
                        }
                    }
                    s
                })
                .collect();
            let tbox = compile(
                &snapshot,
                &statements,
                Closure { lists: true },
                thing,
                false,
            );
            let (_, report) = crate::native::ql::rewrite_query(
                &pattern,
                &tbox,
                &snapshot,
                &Limits::default(),
                None,
                false,
                None,
                None,
                None,
            );
            (report.completeness.reasons.iter())
                .map(|r| r.text.clone())
                .collect::<Vec<_>>()
        };
        let [first, second] = heads.map(reasons);
        assert_eq!(first, second);
        assert!(
            (first.iter())
                .any(|r| r.contains(nrese_owl::UNREADABLE) || r.contains(nrese_owl::BLANK_NODE)),
            "no reason names a list's head: {first:?}"
        );
    }
}
