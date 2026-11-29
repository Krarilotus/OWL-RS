//! The ontology the DL engines reason over: the store's asserted statements of every
//! graph, read by `nrese-owl`'s reverse RDF mapping over the store's term ids (no string
//! is decoded but the literals the data axioms need).

use std::collections::{HashMap, HashSet};

use nrese_engine::{
    CountedSnapshot, EncodedQuad, GraphSelector, PendingWrite, QuadPattern, ReadModel, Snapshot,
    TermId, Transaction,
};
use nrese_exec::Stop;

use crate::StoreResult;
use nrese_owl::{FoldedRead, Ontology, Statement, TermKind, Terms, Treatments};
use nrese_rdf::{NamedNodeRef, Term};

/// The individuals entailment tests add to an ontology (`¬(C ⊑ D)` as `(C ⊓ ¬D)(x)`):
/// apart from every term the data can hold (`nrese_dl::internal`), the same in every store.
pub(crate) const FRESH: usize = 8;

/// The text of the `i`th of the [`FRESH`] individuals.
pub(crate) fn fresh_iri(i: usize) -> String {
    nrese_dl::internal::individual(i)
}

/// The OWL vocabulary's IRIs, the built-in annotation properties (so the RL route's kinds
/// know one before its first use: `bounds::Kinds`) and the fresh individuals of
/// entailment tests.
fn vocabulary() -> impl Iterator<Item = String> {
    nrese_owl::Vocabulary::iris()
        .into_iter()
        .map(|(_, iri)| iri)
        .chain(nrese_owl::BUILTIN_ANNOTATIONS.map(str::to_owned))
        .chain((0..FRESH).map(fresh_iri))
}

/// The OWL vocabulary's IRIs, interned so the reader finds every term it looks for
/// (`rdfs:Literal` in a data cardinality, which the data may not name: without its id the
/// axiom would be lost), and the fresh individuals of entailment tests. Interned in the
/// commits of a primary, so its replicas, which intern nothing, find them in the records.
pub(crate) fn intern_vocabulary(tx: &Transaction<'_>) {
    for iri in vocabulary() {
        tx.intern(NamedNodeRef::new_unchecked(&iri).into());
    }
}

/// [`intern_vocabulary`] outside a writer, for a read: system vocabulary (fixed names),
/// appended to the dictionary so the ids are every later
/// reader's. A primary's only; a replica interns nothing.
pub(crate) fn intern_system_vocabulary(engine: &nrese_engine::Engine) -> StoreResult<()> {
    let iris: Vec<String> = vocabulary().collect();
    #[allow(clippy::disallowed_methods)]
    engine.intern_system_vocabulary(
        iris.iter()
            .map(|iri| NamedNodeRef::new_unchecked(iri).into()),
    )?;
    Ok(())
}

/// The id of one of U1's own terms (fresh classes, Skolem constants, the clash: generated
/// from the published ontology and fixed names, never from a request), which the bounds keep
/// for later reads: appended as system vocabulary on a primary, looked up on a read replica
/// in `latest`, the latest snapshot ([`resolve`]'s rule). `None` for a term no record has
/// brought the replica yet. The append is never refused today; if it were, the term would
/// be missing, which U1 reports as it reports a replica's ([`super::upper::Interner`]).
pub(crate) fn resolve_system(
    replica: bool,
    engine: &nrese_engine::Engine,
    latest: &Snapshot,
    term: nrese_rdf::TermRef<'_>,
) -> Option<TermId> {
    match replica {
        true => latest.lookup(term),
        #[allow(clippy::disallowed_methods)]
        false => engine
            .intern_system_vocabulary([term])
            .ok()
            .and_then(|ids| ids.first().copied()),
    }
}

/// A private transaction for one request's own terms, charged to `budget`, whose ids are
/// compared by number with `published`'s (the DL tests' fresh names and conclusions): opened
/// over the latest snapshot, which must extend `published`
/// ([`nrese_engine::PrivateTransaction::extends`]; checked in debug builds).
pub(crate) fn private_over<'e>(
    engine: &'e nrese_engine::Engine,
    published: &Snapshot,
    budget: std::sync::Arc<nrese_exec::Budget>,
) -> nrese_engine::PrivateTransaction<'e> {
    let tx = engine.speculative(budget);
    debug_assert!(
        tx.extends(published),
        "a published input compared with a private transaction's ids is a prefix of its vocabulary"
    );
    tx
}

/// The id of `term` for the DL engines' own use in one request, in `tx`'s vocabulary:
/// interned on a primary, looked up on a read replica, whose dictionary must continue its
/// primary's (it interns nothing; `nrese_engine`'s replication). `Ok(None)` there for a term
/// no record has brought yet; `Err` where `tx`'s budget refused the term, apart from that.
pub(crate) fn resolve<T: PendingWrite>(
    replica: bool,
    tx: &T,
    term: nrese_rdf::TermRef<'_>,
) -> StoreResult<Option<TermId>> {
    match replica {
        true => Ok(tx.lookup(term)),
        false => Ok(Some(tx.try_intern(term)?)),
    }
}

/// The store's terms as `nrese-owl` reads them.
pub(crate) struct StoreTerms<'a> {
    pub decode: &'a dyn Fn(TermId) -> Option<Term>,
    pub lookup: &'a dyn Fn(&str) -> Option<TermId>,
}

impl Terms for StoreTerms<'_> {
    fn kind(&self, term: nrese_owl::Term) -> TermKind {
        match TermId::from_raw(term).kind() {
            nrese_engine::TermKind::Iri => TermKind::Iri,
            nrese_engine::TermKind::BlankNode => TermKind::Blank,
            _ => TermKind::Literal,
        }
    }

    fn is_literal(&self, term: nrese_owl::Term) -> bool {
        TermId::from_raw(term).kind().is_literal()
    }

    fn lexical(&self, term: nrese_owl::Term) -> Option<String> {
        match (self.decode)(TermId::from_raw(term))? {
            Term::Literal(l) => Some(l.value().to_owned()),
            _ => None,
        }
    }

    fn iri(&self, iri: &str) -> Option<nrese_owl::Term> {
        (self.lookup)(iri).map(TermId::raw)
    }

    fn datatype(&self, term: nrese_owl::Term) -> Option<String> {
        match (self.decode)(TermId::from_raw(term))? {
            Term::Literal(l) => Some(l.datatype().as_str().to_owned()),
            _ => None,
        }
    }

    fn language(&self, term: nrese_owl::Term) -> Option<String> {
        match (self.decode)(TermId::from_raw(term))? {
            Term::Literal(l) => l.language().map(str::to_owned),
            _ => None,
        }
    }

    fn iri_text(&self, term: nrese_owl::Term) -> Option<String> {
        match (self.decode)(TermId::from_raw(term))? {
            Term::NamedNode(n) => Some(n.into_string()),
            _ => None,
        }
    }
}

pub(super) const ANY: QuadPattern = QuadPattern {
    subject: None,
    predicate: None,
    object: None,
    graph: GraphSelector::Any,
};

fn statement(q: nrese_engine::EncodedQuad) -> Statement {
    Statement {
        triple: [q.subject.raw(), q.predicate.raw(), q.object.raw()],
        graph: q.graph.raw(),
    }
}

/// A view over the base and the pending asserted changes. Base order and pending
/// insertion order match the ordinary transaction read. Reified mains seek the base
/// index and the pending SPO index, checking the pending deletions in either scan.
struct PendingAssertions<'tx, 'e> {
    tx: &'tx Transaction<'e>,
    base: CountedSnapshot,
    deletes: HashSet<EncodedQuad>,
    inserts: HashSet<[TermId; 3]>,
}

impl<'tx, 'e> PendingAssertions<'tx, 'e> {
    fn new(tx: &'tx Transaction<'e>, stop: &dyn Fn() -> bool) -> Result<Self, Stop> {
        let mut poll = nrese_owl::Poll::new(stop)?;
        let deletes = poll.collect(tx.deleted())?;
        let inserts = poll.collect(tx.inserted().map(|q| [q.subject, q.predicate, q.object]))?;
        Ok(Self {
            tx,
            base: tx.base().counted(),
            deletes,
            inserts,
        })
    }

    fn scan<'a>(
        &'a self,
        visit: nrese_engine::visit::Visitor<'a>,
    ) -> impl Iterator<Item = Result<EncodedQuad, Stop>> + 'a {
        self.base
            .quads(ReadModel::Asserted, &ANY, visit)
            .filter_map(|quad| match quad {
                Ok(q) if self.deletes.contains(&q) => None,
                other => Some(other.map_err(|_| Stop::Cancelled)),
            })
            .chain(self.tx.inserted().map(move |q| {
                if visit(1) {
                    Ok(q)
                } else {
                    Err(Stop::Cancelled)
                }
            }))
    }

    fn contains(
        &self,
        spo: [TermId; 3],
        visit: nrese_engine::visit::Visitor<'_>,
    ) -> Result<bool, Stop> {
        if self.inserts.contains(&spo) {
            return Ok(true);
        }
        let [s, p, o] = spo;
        let pattern = QuadPattern {
            subject: Some(s),
            predicate: Some(p),
            object: Some(o),
            graph: GraphSelector::Any,
        };
        for quad in self.base.quads(ReadModel::Asserted, &pattern, visit) {
            if !self.deletes.contains(&quad.map_err(|_| Stop::Cancelled)?) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn folded<I>(
    scan: impl Fn() -> I,
    present: impl Fn([nrese_owl::Term; 3]) -> Result<bool, Stop>,
    terms: &StoreTerms<'_>,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop>
where
    I: Iterator<Item = Result<EncodedQuad, Stop>>,
{
    let mut judged = HashMap::new();
    let ill_typed = |raw| {
        let id = TermId::from_raw(raw);
        id.kind().is_dictionary_literal()
            && *judged
                .entry(id)
                .or_insert_with(|| super::query::is_ill_typed(id, terms.decode))
    };
    let mut read = nrese_owl::read_folded(
        || scan().map(|quad| quad.map(statement)),
        present,
        ill_typed,
        terms,
        stop,
    )?;
    read.ontology.treat(treatments);
    Ok(read)
}

/// The pending asserted union, with the plain assertions folded into evidence.
pub(crate) fn fold_pending(
    tx: &Transaction<'_>,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop> {
    let pending = PendingAssertions::new(tx, stop)?;
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let decode = |id| tx.decode(id);
    let lookup = |iri: &str| tx.lookup(NamedNodeRef::new_unchecked(iri).into());
    folded(
        || pending.scan(&visit),
        |spo| pending.contains(spo.map(TermId::from_raw), &visit),
        &StoreTerms {
            decode: &decode,
            lookup: &lookup,
        },
        treatments,
        stop,
    )
}

/// The asserted union of a snapshot, with the plain assertions folded into evidence.
pub(crate) fn fold_snapshot(
    snapshot: &Snapshot,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop> {
    let snapshot_index = snapshot.counted();
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let decode = |id| snapshot.decode(id);
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    folded(
        || {
            snapshot_index
                .quads(ReadModel::Asserted, &ANY, &visit)
                .map(|quad| quad.map_err(|_| Stop::Cancelled))
        },
        |spo| {
            let [s, p, o] = spo.map(TermId::from_raw);
            let pattern = QuadPattern {
                subject: Some(s),
                predicate: Some(p),
                object: Some(o),
                graph: GraphSelector::Any,
            };
            match snapshot_index
                .quads(ReadModel::Asserted, &pattern, &visit)
                .next()
            {
                Some(Ok(_)) => Ok(true),
                Some(Err(_)) => Err(Stop::Cancelled),
                None => Ok(false),
            }
        },
        &StoreTerms {
            decode: &decode,
            lookup: &lookup,
        },
        treatments,
        stop,
    )
}

/// The stored ontology of a transaction's asserted union, for exact reasoning.
pub(crate) fn read_pending(
    tx: &Transaction<'_>,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<Ontology, Stop> {
    read_pending_where(tx, |_| true, treatments, stop)
}

/// The stored ontology of the pending asserted graphs `readable` allows.
pub(crate) fn read_pending_where(
    tx: &Transaction<'_>,
    readable: impl Fn(nrese_engine::TermId) -> bool,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<Ontology, Stop> {
    let pending = PendingAssertions::new(tx, stop)?;
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let mut statements = Vec::new();
    for quad in pending.scan(&visit) {
        let quad = quad?;
        if readable(quad.graph) {
            statements.push(statement(quad));
        }
    }
    let decode = |id| tx.decode(id);
    let lookup = |iri: &str| tx.lookup(NamedNodeRef::new_unchecked(iri).into());
    let terms = StoreTerms {
        decode: &decode,
        lookup: &lookup,
    };
    stored(&statements, &terms, treatments, true, stop)
}

/// The stored ontology of a snapshot's asserted statements, for exact reasoning.
pub(crate) fn read_snapshot(
    snapshot: &Snapshot,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<Ontology, Stop> {
    Ok(read_premise(snapshot, treatments, true, stop)?.0)
}

/// [`read_snapshot`], with the statements it read, which a conclusion is read beside
/// (`nrese_owl::read_beside`).
pub(crate) fn read_premise(
    snapshot: &Snapshot,
    treatments: &Treatments,
    membership: bool,
    stop: &dyn Fn() -> bool,
) -> Result<(Ontology, Vec<Statement>), Stop> {
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let statements = snapshot
        .counted()
        .quads(ReadModel::Asserted, &ANY, &visit)
        .map(|quad| quad.map(statement).map_err(|_| Stop::Cancelled))
        .collect::<Result<Vec<_>, _>>()?;
    let decode = |id| snapshot.decode(id);
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let terms = StoreTerms {
        decode: &decode,
        lookup: &lookup,
    };
    Ok((
        stored(&statements, &terms, treatments, membership, stop)?,
        statements,
    ))
}

/// QL's existing full premise and its charged statements, until its admission moves to
/// the folded interface.
pub(crate) fn read_ql_premise<'a>(
    snapshot: &Snapshot,
    budget: &'a nrese_exec::Budget,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> StoreResult<(
    Ontology,
    nrese_exec::ChargedVec<Statement, &'a nrese_exec::Budget>,
)> {
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let mut statements = nrese_exec::ChargedVec::new(budget);
    for quad in snapshot.counted().quads(ReadModel::Asserted, &ANY, &visit) {
        statements.push(statement(
            quad.map_err(|_| crate::StoreError::MaterialisationCancelled)?,
        ))?;
    }
    let decode = |id| snapshot.decode(id);
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let terms = StoreTerms {
        decode: &decode,
        lookup: &lookup,
    };
    let ontology = stored(&statements, &terms, treatments, true, stop)
        .map_err(|_| crate::StoreError::MaterialisationCancelled)?;
    Ok((ontology, statements))
}

fn stored(
    statements: &[Statement],
    terms: &dyn Terms,
    treatments: &Treatments,
    membership: bool,
    stop: &dyn Fn() -> bool,
) -> Result<Ontology, Stop> {
    let mut ontology = nrese_owl::read_within(
        statements,
        &[],
        terms,
        membership,
        nrese_owl::DisjointReading::Canonical,
        stop,
    )?;
    ontology.treat(treatments);
    Ok(ontology)
}

/// Why an ontology wasn't read: its statements didn't fit `budget`'s memory.
pub(crate) fn refused(what: &str) -> String {
    nrese_dl::limits::Limit::Envelope.reached(format!("reading {what}'s statements"))
}

/// A stopped read leaves the task undecided.
pub(crate) fn stopped(what: &str, deadline: nrese_dl::limits::Deadline) -> String {
    if deadline.passed() {
        nrese_dl::limits::Limit::Time.reached(format!("reading {what}'s statements"))
    } else {
        format!("reading {what}'s statements was stopped")
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
