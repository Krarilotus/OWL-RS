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

/// A store term's kind as the mapper reads it.
pub(crate) fn mapper_kind(term: nrese_owl::Term) -> TermKind {
    match TermId::from_raw(term).kind() {
        nrese_engine::TermKind::Iri => TermKind::Iri,
        nrese_engine::TermKind::BlankNode => TermKind::Blank,
        _ => TermKind::Literal,
    }
}

impl Terms for StoreTerms<'_> {
    fn kind(&self, term: nrese_owl::Term) -> TermKind {
        mapper_kind(term)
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

/// A snapshot's asserted statements plus any pending changes, in transaction read order.
/// Reified mains seek the base index and a pending SPO index built on the first probe.
struct PendingAssertions<'view, 'engine> {
    tx: Option<&'view Transaction<'engine>>,
    snapshot: &'view Snapshot,
    base: CountedSnapshot,
    deletes: HashSet<EncodedQuad>,
    inserts: std::cell::OnceCell<Result<HashSet<[TermId; 3]>, Stop>>,
}

impl<'view, 'engine> PendingAssertions<'view, 'engine> {
    fn snapshot(snapshot: &'view Snapshot) -> Self {
        Self {
            tx: None,
            snapshot,
            base: snapshot.counted(),
            deletes: HashSet::new(),
            inserts: std::cell::OnceCell::new(),
        }
    }

    fn pending(tx: &'view Transaction<'engine>, stop: &dyn Fn() -> bool) -> Result<Self, Stop> {
        let mut view = Self::snapshot(tx.base());
        view.tx = Some(tx);
        view.deletes = nrese_owl::Poll::new(stop)?.collect(tx.deleted())?;
        Ok(view)
    }

    fn decode(&self, id: TermId) -> Option<Term> {
        match self.tx {
            Some(tx) => tx.decode(id),
            None => self.snapshot.decode(id),
        }
    }

    fn lookup(&self, iri: &str) -> Option<TermId> {
        let term = NamedNodeRef::new_unchecked(iri).into();
        match self.tx {
            Some(tx) => tx.lookup(term),
            None => self.snapshot.lookup(term),
        }
    }

    fn inserted(&self) -> impl Iterator<Item = EncodedQuad> + '_ {
        self.tx.into_iter().flat_map(|tx| tx.inserted())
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
            .chain(
                self.inserted()
                    .map(move |q| visit(1).then_some(q).ok_or(Stop::Cancelled)),
            )
    }

    fn contains(
        &self,
        spo: [TermId; 3],
        visit: nrese_engine::visit::Visitor<'_>,
    ) -> Result<bool, Stop> {
        let inserts = self.inserts.get_or_init(|| {
            self.inserted()
                .map(|q| {
                    visit(1)
                        .then_some([q.subject, q.predicate, q.object])
                        .ok_or(Stop::Cancelled)
                })
                .collect()
        });
        if inserts.as_ref().map_err(|&stop| stop)?.contains(&spo) {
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

pub(crate) type LiteralJudge = fn(TermId, &dyn Fn(TermId) -> Option<Term>) -> bool;

fn folded(
    view: PendingAssertions<'_, '_>,
    treatments: &Treatments,
    judge: Option<LiteralJudge>,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop> {
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let decode = |id| view.decode(id);
    let lookup = |iri: &str| view.lookup(iri);
    let judge = judge.map(|is_ill_typed| {
        let mut judged = HashMap::new();
        move |raw| {
            let id = TermId::from_raw(raw);
            id.kind().is_dictionary_literal()
                && *judged
                    .entry(id)
                    .or_insert_with(|| is_ill_typed(id, &decode))
        }
    });
    let mut read = nrese_owl::read_folded(
        || view.scan(&visit).map(|quad| quad.map(statement)),
        |spo| view.contains(spo.map(TermId::from_raw), &visit),
        judge,
        &StoreTerms {
            decode: &decode,
            lookup: &lookup,
        },
        stop,
    )?;
    read.ontology.treat(treatments);
    Ok(read)
}

/// The pending asserted union, with the plain assertions folded into evidence.
pub(crate) fn fold_pending(
    tx: &Transaction<'_>,
    treatments: &Treatments,
    judge: Option<LiteralJudge>,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop> {
    folded(
        PendingAssertions::pending(tx, stop)?,
        treatments,
        judge,
        stop,
    )
}

/// The asserted union of a snapshot, with the plain assertions folded into evidence.
pub(crate) fn fold_snapshot(
    snapshot: &Snapshot,
    treatments: &Treatments,
    judge: Option<LiteralJudge>,
    stop: &dyn Fn() -> bool,
) -> Result<FoldedRead, Stop> {
    folded(
        PendingAssertions::snapshot(snapshot),
        treatments,
        judge,
        stop,
    )
}

/// The folded asserted union together with the context for its assertion classifier, as the
/// OWL 2 QL consistency assessment reads it: without the statements that declare a property
/// an annotation property (`owl:AnnotationProperty`, or OWL 1's `owl:OntologyProperty`, which
/// the mapping reads alike). The `owl2-ql` rules read an annotation property's statements as
/// any property's, and so does the assessment, so a declaration in any graph, one a writer
/// can't read included, changes none of its verdicts. The built-in annotation properties are
/// the vocabulary's and stay annotations.
pub(crate) fn fold_snapshot_with_context(
    snapshot: &Snapshot,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<(FoldedRead, nrese_owl::mapping::ReadingContext), Stop> {
    let view = PendingAssertions::snapshot(snapshot);
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    let rdf_type = view.lookup(nrese_rdf::vocab::rdf::TYPE.as_str());
    let declarations = [
        view.lookup("http://www.w3.org/2002/07/owl#AnnotationProperty"),
        view.lookup("http://www.w3.org/2002/07/owl#OntologyProperty"),
    ];
    let declares_annotation =
        |[_, p, o]: [TermId; 3]| Some(p) == rdf_type && declarations.contains(&Some(o));
    let (mut read, context) = nrese_owl::mapping::read_folded_with_context(
        || {
            view.scan(&visit)
                .filter(|quad| {
                    !quad
                        .as_ref()
                        .is_ok_and(|q| declares_annotation([q.subject, q.predicate, q.object]))
                })
                .map(|quad| quad.map(statement))
        },
        |spo| {
            let spo = spo.map(TermId::from_raw);
            if declares_annotation(spo) {
                return Ok(false);
            }
            view.contains(spo, &visit)
        },
        None::<fn(u64) -> bool>,
        &StoreTerms {
            decode: &|id| view.decode(id),
            lookup: &|iri| view.lookup(iri),
        },
        stop,
    )?;
    read.ontology.treat(treatments);
    Ok((read, context))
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
    readable: impl Fn(TermId) -> bool,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> Result<Ontology, Stop> {
    stored(
        PendingAssertions::pending(tx, stop)?,
        readable,
        treatments,
        true,
        Vec::new(),
        push_statement,
        stop,
    )
    .map(|read| read.0)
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
    stored(
        PendingAssertions::snapshot(snapshot),
        |_| true,
        treatments,
        membership,
        Vec::new(),
        push_statement,
        stop,
    )
}

fn push_statement(rows: &mut Vec<Statement>, statement: Statement) -> Result<(), Stop> {
    rows.push(statement);
    Ok(())
}

/// QL's full premise and its charged statements, until admission uses the folded reader.
#[cfg(test)]
pub(crate) fn read_ql_premise<'a>(
    snapshot: &Snapshot,
    budget: &'a nrese_exec::Budget,
    treatments: &Treatments,
    stop: &dyn Fn() -> bool,
) -> StoreResult<(
    Ontology,
    nrese_exec::ChargedVec<Statement, &'a nrese_exec::Budget>,
)> {
    stored(
        PendingAssertions::snapshot(snapshot),
        |_| true,
        treatments,
        true,
        nrese_exec::ChargedVec::new(budget),
        |rows, statement| rows.push(statement).map_err(Stop::from),
        stop,
    )
    .map_err(|stop| match stop {
        Stop::Memory(error) => error.into(),
        _ => crate::StoreError::MaterialisationCancelled,
    })
}

fn stored<S: std::ops::Deref<Target = [Statement]>>(
    view: PendingAssertions<'_, '_>,
    readable: impl Fn(TermId) -> bool,
    treatments: &Treatments,
    membership: bool,
    mut statements: S,
    push: impl Fn(&mut S, Statement) -> Result<(), Stop>,
    stop: &dyn Fn() -> bool,
) -> Result<(Ontology, S), Stop> {
    let poll = super::query::polled(stop);
    let visit = |units| !poll.spend(units);
    for quad in view.scan(&visit) {
        let quad = quad?;
        if readable(quad.graph) {
            push(&mut statements, statement(quad))?;
        }
    }
    let terms = StoreTerms {
        decode: &|id| view.decode(id),
        lookup: &|iri| view.lookup(iri),
    };
    let mut ontology = nrese_owl::read_within(
        &statements,
        &[],
        &terms,
        membership,
        nrese_owl::DisjointReading::Canonical,
        stop,
    )?;
    ontology.treat(treatments);
    Ok((ontology, statements))
}

/// Why an ontology wasn't read: its statements didn't fit `budget`'s memory.
pub(crate) fn refused(what: &str) -> String {
    nrese_dl::limits::Limit::Envelope.reached(format!("reading {what}'s statements"))
}

/// A stopped read leaves the task undecided.
pub(crate) fn stopped(what: &str, task: &crate::service::DlStop) -> String {
    stopped_on(what, task.deadline, &task.memory)
}

/// [`stopped`] with a caller-supplied deadline and shared process-memory watch.
pub(crate) fn stopped_on(
    what: &str,
    deadline: nrese_dl::limits::Deadline,
    memory: &crate::service::MemoryStop,
) -> String {
    if let Some(error) = memory.error(Default::default()) {
        format!("reading {what}'s statements stopped at the memory watch: {error}")
    } else if deadline.passed() {
        nrese_dl::limits::Limit::Time.reached(format!("reading {what}'s statements"))
    } else {
        format!("reading {what}'s statements was stopped")
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
