//! What a version's statements tell a reader of a given set of graphs: the questions a read's
//! status asks of the data, each asked once for the version and the reader, of the graphs they
//! read.
//!
//! One [`ReaderFacts`] stands beside what it is about and is never looked up from a snapshot: one
//! beside each limited reader's view ([`crate::support`]) and with a session's pending view, one
//! for readers of every graph ([`ReaderFacts::of_every_graph`]). A new version starts with none
//! known.

use std::sync::{Arc, OnceLock};

use nrese_engine::{Admission, Snapshot, SnapshotIdentity, TermId};

use crate::dl::query::Spelled;
use crate::reasoning::Program;
use crate::service::PublicationBasis;

/// The answer `slot` keeps, or what `ask` says, kept from then on. Nothing is held while it is
/// asked: two readers may ask at once, and the first answer stands.
pub(crate) fn once<T: Clone>(slot: &OnceLock<T>, ask: impl FnOnce() -> T) -> T {
    if let Some(known) = slot.get() {
        return known.clone();
    }
    let found = ask();
    slot.get_or_init(|| found).clone()
}

/// The answers to the first questions of one kind that had one: each has a place, written once,
/// so reading takes no lock. Any further one is asked anew.
#[derive(Debug)]
pub(crate) struct Asked<Q, A>([OnceLock<(Q, A)>; 32]);

impl<Q, A> Default for Asked<Q, A> {
    fn default() -> Self {
        Self(std::array::from_fn(|_| OnceLock::new()))
    }
}

impl<Q: PartialEq, A: Copy> Asked<Q, A> {
    /// The answer kept for `question`, or what `ask` says, kept if there is a place. `None`, a
    /// question that could not be answered, is never kept.
    pub(crate) fn or_ask(&self, question: Q, ask: impl FnOnce() -> Option<A>) -> Option<A> {
        for place in &self.0 {
            match place.get() {
                Some((of, answer)) if *of == question => return Some(*answer),
                Some(_) => {}
                None => {
                    let answer = ask()?;
                    // Another read may have taken the place meanwhile: then it isn't kept.
                    let _ = place.set((question, answer));
                    return Some(answer);
                }
            }
        }
        ask()
    }
}

/// Where a version keeps what it tells a reader of every graph.
pub(crate) type EveryGraphs = OnceLock<Arc<ReaderFacts>>;

/// What one version tells one reader (the module's).
#[derive(Debug, Default)]
pub(crate) struct ReaderFacts {
    /// The version, as its reader reads it; `None` where they are kept nowhere.
    at: Option<SnapshotIdentity>,
    /// The `owl:imports` they are told of, one no loaded ontology answers.
    pub(crate) unread_import: OnceLock<Option<String>>,
    /// Whether two different terms are equal in their view.
    pub(crate) equal_terms: OnceLock<bool>,
    /// Whether their graphs assert a triple term, and whether one is inferred.
    pub(crate) triple_terms: OnceLock<bool>,
    pub(crate) inferred_triple_terms: OnceLock<bool>,
    /// What is told of a key without a property.
    pub(crate) key_without_property: OnceLock<Option<String>>,
    /// Whether the closure leaves out a list axiom, of any graph.
    pub(crate) list_left_out: OnceLock<bool>,
    /// Whether the graphs a reader by support reads may equate two literals.
    pub(crate) equates_literals: OnceLock<bool>,
    /// The properties of their ontologies' headers, once walked to the end.
    pub(crate) headers: OnceLock<Arc<[TermId]>>,
    /// Whether a statement with the property (any, where `None`) has a literal object.
    pub(crate) literals: Asked<Option<TermId>, bool>,
    /// Under which predicates a reader of every graph finds a literal that may have a second
    /// spelling.
    pub(crate) spelled: Spelled,
}

impl ReaderFacts {
    /// None known yet of what `snapshot` tells its reader.
    pub(crate) fn of(snapshot: &Snapshot) -> Arc<Self> {
        Arc::new(Self {
            at: Some(snapshot.identity()),
            ..Self::default()
        })
    }

    /// These, where they are about `snapshot`; else some of which none is known, kept nowhere.
    pub(crate) fn if_of(self: Arc<Self>, snapshot: &Snapshot) -> Arc<Self> {
        match self.at == Some(snapshot.identity()) {
            true => self,
            false => Arc::default(),
        }
    }

    /// Whether the closure `snapshot` is read with, whose facts these are, leaves out a list axiom
    /// (a list the rules can't build), by a scan of its own statements.
    pub(crate) fn leaves_out_a_list(&self, snapshot: &Snapshot) -> bool {
        once(&self.list_left_out, || Program::leaves_out_a_list(snapshot))
    }

    /// What `snapshot` tells a reader of every graph, kept with its publication, or, where it is
    /// unpublished (a transaction's pending state), with its version. A snapshot with a read
    /// budget, which may cut its reads off, neither leaves nor takes an answer.
    pub(crate) fn of_every_graph(snapshot: &Snapshot) -> Arc<Self> {
        let kept = match snapshot.admission() {
            _ if snapshot.has_read_budget() => None,
            Admission::Own(own) => Some(own.get_or_insert_with(EveryGraphs::default)),
            Admission::Shared(_) => PublicationBasis::of(snapshot).map(|b| Arc::clone(&b.facts)),
        };
        // Another view of the version, by another equality, reads other statements.
        kept.map(|kept| Arc::clone(kept.get_or_init(|| Self::of(snapshot))).if_of(snapshot))
            .unwrap_or_default()
    }
}
