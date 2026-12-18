//! A term table for the unit tests that read the functional syntax: term ids for IRIs,
//! literals (`"…"`) and blank nodes (`_:…`), numbered in the order they are first met.

use std::collections::HashMap;

use crate::mapping::{TermKind, Terms};
use crate::model::Term;
use crate::ofn::Intern;

#[derive(Default)]
pub(crate) struct Table {
    ids: HashMap<String, Term>,
    pub(crate) names: Vec<String>,
}

impl Table {
    pub(crate) fn id(&mut self, key: String) -> Term {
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

    // The table keys a literal by its lexical form alone: it keeps no datatype.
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
