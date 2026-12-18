//! The typing check's work on a stop's poll ([`crate::poll`]): a unit for each axiom read and
//! one for each name it marked, so the same input reaches its polls at the same units.

use std::cell::Cell;
use std::collections::HashMap;

use crate::Poll;
use crate::mapping::{TermKind, Terms};
use crate::model::Term;
use crate::ofn::{Intern, read_functional};

/// Term ids for IRIs, literals (`"…"`) and blank nodes (`_:…`).
#[derive(Default)]
struct Table {
    ids: HashMap<String, Term>,
    names: Vec<String>,
}

impl Table {
    fn id(&mut self, key: String) -> Term {
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        let id = self.names.len() as Term;
        self.names.push(key.clone());
        self.ids.insert(key, id);
        id
    }
}

impl Terms for Table {
    fn kind(&self, term: Term) -> TermKind {
        match self.names[term as usize].as_bytes()[0] {
            b'_' => TermKind::Blank,
            b'"' => TermKind::Literal,
            _ => TermKind::Iri,
        }
    }

    fn lexical(&self, term: Term) -> Option<String> {
        Some(self.names[term as usize].trim_matches('"').to_owned())
    }

    fn iri(&self, iri: &str) -> Option<Term> {
        self.ids.get(iri).copied()
    }

    fn datatype(&self, _: Term) -> Option<String> {
        None
    }

    fn iri_text(&self, term: Term) -> Option<String> {
        (self.kind(term) == TermKind::Iri).then(|| self.names[term as usize].clone())
    }
}

impl Intern for Table {
    fn iri_id(&mut self, iri: &str) -> Term {
        self.id(iri.to_owned())
    }

    fn literal_id(&mut self, lexical: &str, _: &str, _: Option<&str>) -> Term {
        self.id(format!("\"{lexical}\""))
    }

    fn blank_id(&mut self, label: &str, _: u32) -> Term {
        self.id(format!("_:{label}"))
    }
}

/// Spec ([`crate::poll`]: a unit is work done, and the stop is polled every
/// [`nrese_exec::POLL_UNITS`] units; the typing check counts each axiom and each name it
/// marked). Over a read with no folded assertions: 3,000 object assertions of `:p` and 3,000
/// class assertions of `:C`, each name declared once.
/// - Unstopped, with membership off and on: one unit an axiom and one for each of the two
///   names, however often a name repeats.
/// - Under a stop that holds from its second poll: the check stops at the axiom that brings it
///   to `POLL_UNITS` units, the first poll after the one at its start, and no later.
#[test]
fn the_typing_check_counts_a_unit_an_axiom_and_a_name() {
    let assertions: String = (0..3000)
        .map(|i| format!("ObjectPropertyAssertion(:p :a{i} :b{i}) ClassAssertion(:C :a{i})\n"))
        .collect();
    let text = format!(
        "Prefix(:=<http://e/>)\nOntology(<http://e/o>\n\
         Declaration(ObjectProperty(:p)) Declaration(Class(:C))\n{assertions})"
    );
    let mut table = Table::default();
    let (ontology, _) = read_functional(&text, &mut table);
    let axioms = ontology.axioms.len() as u64;
    assert!(
        axioms > u64::from(nrese_exec::POLL_UNITS),
        "setup: {axioms}"
    );
    for terms in [None, Some(&table as &dyn Terms)] {
        let mut poll = Poll::unstopped();
        let (found, _) = super::check(&ontology, terms, &mut poll).expect("never stops");
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(poll.units(), axioms + 2, "membership {}", terms.is_some());
    }
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 1
    };
    let mut poll = Poll::new(&stop).expect("the first poll passes");
    let stopped = super::check(&ontology, None, &mut poll).map(|_| ());
    assert_eq!(stopped, Err(nrese_exec::Stop::Cancelled));
    assert_eq!(poll.units(), u64::from(nrese_exec::POLL_UNITS));
}
