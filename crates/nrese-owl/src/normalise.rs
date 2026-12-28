//! Normalisation into DL-clauses (docs/design/owl2-dl.md §3), in the order of Motik,
//! Shearer and Horrocks (JAIR 2009):
//!
//! 1. **Axioms to general concept inclusions** `⊤ ⊑ L₁ ⊔ … ⊔ Lₙ` in negation normal form
//!    (an exact cardinality as a minimum and a maximum, a value restriction as an
//!    existential to a nominal), with extra body atoms where an axiom is about a role
//!    (domains, disjoint and asymmetric properties).
//! 2. **Structural transformation:** a disjunct that isn't a literal, and a filler that
//!    isn't atomic, gets a fresh name by its polarity: `Q ⊑ E` for a positive occurrence,
//!    `E ⊑ Q` for a negative one (only what is needed, so Horn structure survives).
//! 3. **Clausification** of the literals: `¬A` into the body, `A` into the head, `∀R.A`
//!    as a body edge and a head atom on the successor, `≥ n R.A` as an at-least atom,
//!    `≤ n R.A` as `n + 1` successors whose head says two are equal, nominals as nominal
//!    atoms. Negative literals land in the body: what binary and role absorption do.
//! 4. **Non-simple roles** (transitivity, chains) under a universal restriction become an
//!    automaton (Horrocks and Sattler, AIJ 2004): a fresh name per state, a clause per
//!    transition along explicit edges. The chains themselves are left out, so that every
//!    edge an engine sees is explicit (equisatisfiable; exact on interpretations closed
//!    under the role inclusions).
//! 5. **The ABox** as facts, a complex class assertion through a fresh name.
//! 6. **Built-in properties:** the bottom properties relate nothing (`⊤ ⊑ ∀R.⊥`, through
//!    R's automaton where chains reach it); the universal object property goes through a
//!    hub individual (`universal.rs`); an axiom that mentions the universal data property
//!    is reported unsupported, never read as one over an ordinary property.
//!
//! Every clause keeps the axioms it came from.

use std::collections::{HashMap, HashSet};

use nrese_exec::Stop;

use crate::automata::Nfa;
use crate::clauses::{
    BodyAtom, Clause, Concept, Filler, FreshOf, HeadAtom, Normalised, NormalisedData, SafeRule, Var,
};
use crate::mapping::{AssertionEvidence, Ontology, OntologyData};
use crate::model::{
    Axiom, Characteristic, ClassExpr, DataRange, ExprId, Interner, ObjProp, RangeId, Term,
};
use crate::poll::Poll;
use crate::properties::{BOTTOM_DATA, BOTTOM_OBJECT, Mentions, TOP_DATA, TOP_OBJECT};
use crate::unsupported::Unsupported;

/// How the normalisation encodes what has more than one encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// `≤ n R.C` up to this `n` is spelled out as `n + 1` successors whose head says two
    /// are equal (quadratic in `n`, but plain resolution for the engines); above it, an
    /// at-most atom. At most [`Options::MAX_EXPANSION`].
    pub expand_at_most_up_to: u32,
    /// Unfold a class's only, acyclic definition `A ≡ D` lazily (`definitions.rs`): `A ⊑ D`
    /// and `¬D` for each `¬A`, not `D ⊑ A` everywhere. Equisatisfiable, but a model of the
    /// clauses under-approximates such classes. Off by default.
    pub lazy_definitions: bool,
    /// Two definitions by complementary restrictions (`A ≡ ≥ 1 P`, `B ≡ ≤ 0 P`) become one
    /// class and its negation, and a property only they mention is left out
    /// (`complements.rs`). Equisatisfiable; a model of the clauses says nothing of what is
    /// left out. Off by default.
    pub complements: bool,
    /// Every clause names exactly the axioms it needs (for proofs and justifications), a
    /// shared name's definition a set per axiom that takes the name. Off, the automata of
    /// non-simple roles are minimised (`automata.rs`): far fewer clauses over large role
    /// hierarchies, with sources that may name more than needed, and a shared definition
    /// names only the axiom that first made it. On by default.
    pub exact_provenance: bool,
    /// The most variables an engine compiles into one clause. A universal disjunct whose
    /// successor would pass it stands for a fresh name `Q ⊑ ∀R.C`, whose clause has one
    /// successor: structural naming of a positive occurrence, which keeps satisfiability
    /// (Motik, Shearer and Horrocks, JAIR 2009, Lemma 2). Unbounded by default.
    pub max_clause_variables: usize,
}

impl Options {
    pub const MAX_EXPANSION: u32 = 8;
}

impl Default for Options {
    fn default() -> Self {
        Self {
            expand_at_most_up_to: 2,
            lazy_definitions: false,
            complements: false,
            exact_provenance: true,
            max_clause_variables: usize::MAX,
        }
    }
}

/// The clauses and facts of `ontology`, with the default [`Options`].
pub fn normalise(ontology: &Ontology) -> Normalised {
    normalise_with(ontology, Options::default())
}

/// The clauses and facts of `ontology`.
pub fn normalise_with(ontology: &Ontology, options: Options) -> Normalised {
    normalise_within(ontology, options, &mut Poll::unstopped()).expect("never stops")
}

/// The clauses and facts of `ontology` within a task's limits: `poll`'s stop is polled
/// every [`nrese_exec::POLL_UNITS`] units of work ([`nrese_exec::POLL_UNITS`] says what
/// may lie between two polls). Stopped, it is that stop, never a partial normalisation.
pub fn normalise_within<A: AssertionEvidence + Default>(
    ontology: &OntologyData<A>,
    options: Options,
    poll: &mut Poll<'_>,
) -> Result<NormalisedData<A>, Stop> {
    let rewritten = rewrite_universal(ontology, poll)?;
    let ontology = rewritten.as_ref().map_or(ontology, |r| &r.ontology);
    let complemented = match options.complements {
        true => crate::complements::rewrite(ontology, poll)?,
        false => None,
    };
    let ontology = complemented.as_ref().unwrap_or(ontology);
    // `u ∘ u⁻ ⊑ R` for each role an axiom makes universal beyond its rewritten form.
    let universal: Vec<(Vec<ObjProp>, ObjProp, usize)> =
        rewritten.as_ref().map_or_else(Vec::new, |r| {
            let hub = [ObjProp::Named(r.hub), ObjProp::Inverse(r.hub)];
            r.universal
                .iter()
                .map(|&(role, index)| (hub.to_vec(), role, index))
                .collect()
        });
    let mentions = Mentions::of(ontology, poll)?;
    let copies = (
        ontology.classes.cloned_within(poll)?,
        ontology.ranges.cloned_within(poll)?,
    );
    let mut n = Normaliser::<A>::new(ontology, &universal, poll, mentions, copies);
    n.expand_up_to = options.expand_at_most_up_to.min(Options::MAX_EXPANSION);
    n.exact_provenance = options.exact_provenance;
    n.hub = rewritten.as_ref().map(|r| r.hub);
    n.max_clause_variables = options.max_clause_variables;
    if options.lazy_definitions {
        match crate::definitions::unfolded(ontology, n.poll) {
            Ok(unfolded) => {
                n.out.unfolded = unfolded.by_axiom.len();
                n.unfolded = unfolded;
            }
            Err(stop) => n.stopped = Some(stop),
        }
    }
    if let Some(r) = &rewritten {
        for &index in &r.unsupported {
            n.leave_out(index, Unsupported::UniversalObjectProperty);
        }
    }
    for (index, axiom) in ontology.axioms.iter().enumerate() {
        if !n.work(1) {
            break;
        }
        if n.tautology(axiom) {
            continue;
        }
        if n.uses_top(axiom) {
            n.leave_out(index, Unsupported::UniversalDataProperty);
            continue;
        }
        n.axiom(index, axiom);
    }
    // Stopped in an axiom (a key's reach names, say): nothing after it is made.
    if let Some(stop) = n.stopped {
        return Err(stop);
    }
    if let Some(r) = &rewritten {
        // ⊤ ⊑ ∃u.{h}, from every axiom whose encoding goes through the hub.
        let hub = n.e(ClassExpr::OneOf(vec![r.hub]));
        let to_hub = n.e(ClassExpr::Some(ObjProp::Named(r.hub), hub));
        for &index in &r.uses {
            n.gci(Vec::new(), vec![Item::Expr(to_hub)], index);
        }
    }
    n.bottom_properties();
    n.drain();
    // No clause is made any more. What made each once, a copy of every clause with it, goes
    // before the shared sources take their room.
    n.queue = Vec::new();
    n.split = HashSet::new();
    n.clause_index = HashMap::default();
    if n.stopped.is_none() {
        n.shared_sources();
    }
    match n.stopped {
        Some(stop) => Err(stop),
        None => Ok(n.finish()),
    }
}

/// The universal object property through a hub (`universal.rs`), axiom for axiom: `None`
/// where no axiom mentions it (each axiom a unit of `poll`'s, its expressions asked of one
/// pass over them), else the rewrite.
fn rewrite_universal<A: AssertionEvidence>(
    ontology: &OntologyData<A>,
    poll: &mut Poll<'_>,
) -> Result<Option<crate::universal::Rewritten<A>>, Stop> {
    let Some(top) = ontology.builtin.top_object else {
        return Ok(None);
    };
    let mentions = Mentions::of(ontology, poll)?;
    let mut used = false;
    for axiom in &ontology.axioms {
        poll.tick(1)?;
        if mentions.in_axiom(axiom, TOP_OBJECT) {
            used = true;
            break;
        }
    }
    if !used {
        return Ok(None);
    }
    let mut r = crate::universal::rewrite(ontology, top, &mentions, poll)?;
    r.ontology.builtin.top_object = None;
    Ok(Some(r))
}

/// The most GCIs one GCI is distributed into over its conjunctions.
const MAX_DISTRIBUTED: usize = 16;

/// The most GCIs one axiom's conjunctions are split into, over every GCI split from it in
/// turn: a GCI distributed into [`MAX_DISTRIBUTED`] at most splits into fewer than twice
/// as many on its way; past them, a conjunction takes a fresh name, whose definition is
/// split on its own.
const MAX_DESCENT: usize = 2 * MAX_DISTRIBUTED;

/// `count` clause variables numbered from `*next` on; `next` moves past them. `None` where
/// a `u16` doesn't number them all: two would be one.
fn variables(next: &mut u32, count: usize) -> Option<Vec<u16>> {
    let end = next.checked_add(u32::try_from(count).ok()?)?;
    let numbers = (*next..end)
        .map(u16::try_from)
        .collect::<Result<_, _>>()
        .ok()?;
    *next = end;
    Some(numbers)
}

/// The roles equivalent to one, each with the inclusions that make it a subrole of it.
type Members = Vec<(ObjProp, Vec<usize>)>;

/// No negation normal form recorded yet ([`Normaliser::forms`]).
const NO_FORM: u32 = u32::MAX;

/// A GCI split from a conjunction: its body, disjuncts, axiom and taker.
type SplitKey = (Vec<BodyAtom>, Vec<Item>, usize, Taker);

/// A disjunct of a GCI being clausified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Item {
    Expr(ExprId),
    /// A fresh name (positive) or its complement.
    Fresh(u32),
    NotFresh(u32),
}

/// What takes a shared name from the caches (a fresh name, or an automaton's start state):
/// an axiom, or the definition of another shared name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Taker {
    Axiom(usize),
    Name(u32),
}

/// A GCI waiting to be clausified: extra body atoms and its disjuncts.
struct Gci {
    body: Vec<BodyAtom>,
    items: Vec<Item>,
    source: usize,
    /// Its axiom's, or the shared name's it defines.
    taker: Taker,
}

/// A step of [`Normaliser::normal_form`].
enum Step {
    /// The form, interned.
    Done(ExprId),
    /// The form is that of an expression (negated, or not): nothing waits for it.
    Then(ExprId, bool),
    /// An operand's form (negated, or not) is needed first, for what waits.
    Operand(ExprId, bool, Waiting),
}

/// What an expression of [`Normaliser::normal_form`] builds once its operand's form is known.
enum Waiting {
    /// An intersection (`or`: a union) of the forms of the operands of `of`, all negated or
    /// none; those from `next` on still to normalise, each read in place.
    Set {
        negated: bool,
        or: bool,
        of: ExprId,
        next: usize,
        done: Vec<ExprId>,
    },
    Wrap(fn(ObjProp, ExprId) -> ClassExpr, ObjProp),
    Count(fn(u32, ObjProp, ExprId) -> ClassExpr, u32, ObjProp),
    /// `= n R.C`: `≥ n R.C ⊓ ≤ n R.C`.
    Exact(u32, ObjProp),
    /// `¬= n R.C`: `≤ n-1 R.C ⊔ ≥ n+1 R.C`.
    NotExact(u32, ObjProp),
}

impl Step {
    fn wrap(x: ExprId, negated: bool, make: fn(ObjProp, ExprId) -> ClassExpr, r: ObjProp) -> Self {
        Self::Operand(x, negated, Waiting::Wrap(make, r))
    }

    fn count(
        x: ExprId,
        negated: bool,
        make: fn(u32, ObjProp, ExprId) -> ClassExpr,
        n: u32,
        r: ObjProp,
    ) -> Self {
        Self::Operand(x, negated, Waiting::Count(make, n, r))
    }
}

struct Normaliser<'a, 's, A> {
    ontology: &'a OntologyData<A>,
    /// The task's stop, polled by units of work.
    poll: &'a mut Poll<'s>,
    /// Why the normalisation stopped, once it has: every walk then ends at its next step.
    stopped: Option<Stop>,
    /// Each expression's negation normal form, by its id and polarity (`true`: of its
    /// complement), within the unfolding context, which is fixed before the axioms are read.
    /// By id, dense: `[of it, of its complement]`, [`NO_FORM`] where not yet normalised.
    forms: Vec<[u32; 2]>,
    /// The unions `flatten` has expanded in its current call: each is expanded once.
    flattened: HashSet<ExprId, foldhash::fast::RandomState>,
    /// The GCIs split from a conjunction so far, with their provenance: an equal split
    /// (the same body, disjuncts, axiom and taker) gives the same clause, and is queued once.
    split: HashSet<SplitKey>,
    /// The GCIs split from each axiom's conjunctions so far, across its whole descent: at
    /// most [`MAX_DESCENT`], so splitting stops however often a flattening exposes a
    /// shared conjunction again.
    distributed: HashMap<usize, usize>,
    classes: Interner<ClassExpr>,
    ranges: Interner<DataRange>,
    out: NormalisedData<A>,
    queue: Vec<Gci>,
    positive: HashMap<ExprId, u32>,
    negative: HashMap<ExprId, u32>,
    /// Role inclusions `chain ⊑ named role`, normalised to a named superrole, with the
    /// axiom each comes from.
    rias: Vec<(Vec<ObjProp>, Term, usize)>,
    non_simple: HashSet<Term>,
    automata: HashMap<(ObjProp, Item), u32>,
    /// Each non-simple role expression's automaton (`None`: irregular), built once.
    nfas: HashMap<ObjProp, Option<std::rc::Rc<Nfa>>>,
    /// Each named non-simple role's automaton as spliced into others (minimal where
    /// provenance needn't be exact); `None`: irregular.
    base_nfas: std::cell::RefCell<HashMap<Term, Option<std::rc::Rc<Nfa>>>>,
    /// Transitions name exactly the inclusions they need (`Options::exact_provenance`).
    exact_provenance: bool,
    /// The hub's role, where the universal property is encoded (`universal.rs`).
    hub: Option<Term>,
    /// The single-role inclusions as edges between role expressions, both ways (`R ⊑ S`
    /// gives `R → S` and `R⁻ → S⁻`), with the axiom of each.
    up: HashMap<ObjProp, Vec<(ObjProp, usize)>>,
    down: HashMap<ObjProp, Vec<(ObjProp, usize)>>,
    /// The roles equivalent to a role, as [`Normaliser::equivalents`] computes them.
    equivalent: std::cell::RefCell<HashMap<ObjProp, Members>>,
    /// The classes of roles equivalent by the single-role inclusions ([`role_classes`]),
    /// made at the first automaton: `None` before it, and after a stop in it.
    role_classes: Option<RoleClasses>,
    /// The named roles whose automata are outside the regular class ([`irregular_roles`]),
    /// made with the role classes.
    irregular_roles: Option<HashSet<Term>>,
    clause_index: HashMap<(Vec<BodyAtom>, Vec<HeadAtom>), usize, foldhash::fast::RandomState>,
    expand_up_to: u32,
    /// [`Options::max_clause_variables`].
    max_clause_variables: usize,
    /// Definitions unfolded lazily (`Options::lazy_definitions`).
    unfolded: crate::definitions::Unfolded,
    /// What is being read (an axiom, or a queued GCI's taker): what takes a shared name now.
    taker: Taker,
    /// Per shared name, what took it.
    takers: HashMap<u32, Vec<Taker>>,
    /// The shared names whose definitions can't be read in full, with each cause.
    failed: HashMap<u32, Vec<Unsupported>>,
    /// The pairs on the output's unsupported list, so `leave_out` asks whether a pair is
    /// listed in expected constant time (amortised over the set's growth), however long the
    /// list.
    listed: HashSet<(usize, Unsupported), foldhash::fast::RandomState>,
    /// With exact provenance: each clause of a shared name's definition, with the name and
    /// what else the clause needs besides the definition's axiom (a transition's role
    /// inclusions). `finish` gives it a source set per axiom that takes the name.
    defined: Vec<(usize, u32, Vec<usize>)>,
    /// Which built-in properties each of the ontology's expressions mentions.
    mentions: Mentions,
}

impl<'a, 's, A: AssertionEvidence + Default> Normaliser<'a, 's, A> {
    /// `extra`: role inclusions beside the ontology's, each with its axiom; `mentions`: the
    /// ontology's; `copies`: its classes and ranges, copied to intern into.
    fn new(
        ontology: &'a OntologyData<A>,
        extra: &[(Vec<ObjProp>, ObjProp, usize)],
        poll: &'a mut Poll<'s>,
        mentions: Mentions,
        copies: (Interner<ClassExpr>, Interner<DataRange>),
    ) -> Self {
        let mut n = Self {
            ontology,
            mentions,
            poll,
            stopped: None,
            forms: Vec::new(),
            flattened: HashSet::default(),
            split: HashSet::new(),
            distributed: HashMap::new(),
            classes: copies.0,
            ranges: copies.1,
            out: NormalisedData::default(),
            queue: Vec::new(),
            positive: HashMap::new(),
            negative: HashMap::new(),
            rias: Vec::new(),
            non_simple: HashSet::new(),
            automata: HashMap::new(),
            nfas: HashMap::new(),
            base_nfas: Default::default(),
            exact_provenance: true,
            hub: None,
            up: HashMap::new(),
            down: HashMap::new(),
            equivalent: std::cell::RefCell::new(HashMap::new()),
            role_classes: None,
            irregular_roles: None,
            clause_index: HashMap::default(),
            expand_up_to: Options::default().expand_at_most_up_to,
            max_clause_variables: Options::default().max_clause_variables,
            unfolded: Default::default(),
            taker: Taker::Axiom(0),
            takers: HashMap::new(),
            failed: HashMap::new(),
            listed: HashSet::default(),
            defined: Vec::new(),
        };
        n.role_inclusions(extra);
        n
    }

    /// Counts `units` of work: false once the task is stopped (the stop kept for the
    /// result), and every walk then ends at its next step.
    fn work(&mut self, units: usize) -> bool {
        if self.stopped.is_none()
            && let Err(stop) = self.poll.tick(units)
        {
            self.stopped = Some(stop);
        }
        self.stopped.is_none()
    }

    /// The negation normal form of `e` (`true`: of its complement), if it is made.
    fn form(&self, (e, negated): (ExprId, bool)) -> Option<ExprId> {
        let form = self.forms.get(e.0 as usize)?[usize::from(negated)];
        (form != NO_FORM).then_some(ExprId(form))
    }

    /// Records `form` as the negation normal form of each of `keys`, the table grown to the
    /// next power of two of the interner, so it grows rarely.
    fn set_forms(&mut self, keys: impl IntoIterator<Item = (ExprId, bool)>, form: ExprId) {
        for (e, negated) in keys {
            let at = e.0 as usize;
            if at >= self.forms.len() {
                let len = (at + 1).max(self.classes.len()).next_power_of_two();
                self.forms.resize(len, [NO_FORM; 2]);
            }
            self.forms[at][usize::from(negated)] = form.0;
        }
    }

    /// `item` onto one of the output's lists.
    fn put<T>(&mut self, list: fn(&mut NormalisedData<A>) -> &mut Vec<T>, item: T) {
        list(&mut self.out).push(item);
    }

    /// Axiom `index` onto the output's unsupported list for `why`, once per pair, in the
    /// order first left out.
    fn leave_out(&mut self, index: usize, why: Unsupported) {
        if self.listed.insert((index, why)) {
            self.out.unsupported.push((index, why));
        }
    }

    /// `expr` interned: hashed (and, new, cloned) as one unit per element.
    fn e(&mut self, expr: ClassExpr) -> ExprId {
        self.work(expr.units());
        ExprId(self.classes.intern(expr))
    }

    /// `id`'s expression, read in place: a wide one is never copied to be looked at.
    fn get(&self, id: ExprId) -> &ClassExpr {
        self.classes.get(id.0)
    }

    /// The operands of `id`'s intersection or union (none for any other expression).
    fn operands(&self, id: ExprId) -> &[ExprId] {
        match self.get(id) {
            ClassExpr::And(xs) | ClassExpr::Or(xs) => xs,
            _ => &[],
        }
    }

    /// Keeps the stop of bulk work done on the task's poll: false once stopped.
    fn keep(&mut self, done: Result<(), Stop>) -> bool {
        if let Err(stop) = done {
            self.stopped.get_or_insert(stop);
        }
        self.stopped.is_none()
    }

    /// `items` sorted and deduplicated ([`Poll::canonical`]): false once stopped.
    fn canonical<T: Ord + Copy>(&mut self, items: &mut Vec<T>) -> bool {
        if self.stopped.is_some() {
            return false;
        }
        let done = self.poll.canonical(items);
        self.keep(done)
    }

    fn range_not(&mut self, r: RangeId) -> RangeId {
        self.range(DataRange::Not(r))
    }

    /// `range` interned, as [`Self::e`] interns an expression.
    fn range(&mut self, range: DataRange) -> RangeId {
        self.work(range.units());
        RangeId(self.ranges.intern(range))
    }

    /// The negation normal form of `id`; `None` where it needs `≥ n + 1` past a `u32`
    /// count (`nnf_not`).
    fn nnf(&mut self, id: ExprId) -> Option<ExprId> {
        self.normal_form(id, false)
    }

    /// The negation normal form of `¬id`; `None` where it needs `≥ n + 1` for `≤ n` or
    /// `= n` past a `u32` count, which nothing can stand for: the caller emits nothing of
    /// it, and its axiom is unsupported.
    fn nnf_not(&mut self, id: ExprId) -> Option<ExprId> {
        self.normal_form(id, true)
    }

    /// The negation normal form of `id`, or of `¬id` where `negated`, with its own stack:
    /// the nesting depth of an expression is no call depth. Operands are normalised in
    /// order and each expression is interned once its operands are, as a recursive
    /// descent would; the first `None` ends the whole form, interning nothing more. Each
    /// (expression, polarity) is normalised once ([`Self::forms`]): a shared operand's form
    /// is looked up, so the walk is linear in the expressions, not in their paths. A stop
    /// also ends it with `None`; the normalisation then answers the stop, never this `None`.
    fn normal_form(&mut self, id: ExprId, negated: bool) -> Option<ExprId> {
        // The (expression, polarity) pairs met, one stack: from `start`, those whose form is
        // that of `next`; below it, each waiting step's from where it was pushed.
        let mut pairs: Vec<(ExprId, bool)> = Vec::new();
        let mut start = 0;
        let mut waiting: Vec<(usize, Waiting)> = Vec::new();
        let mut next = (id, negated);
        loop {
            let mut found = loop {
                if !self.work(1) {
                    return None;
                }
                if let Some(form) = self.form(next) {
                    break form;
                }
                pairs.push(next);
                match self.nnf_step(next.0, next.1)? {
                    Step::Done(x) => break x,
                    Step::Then(x, negated) => next = (x, negated),
                    Step::Operand(x, negated, then) => {
                        waiting.push((start, then));
                        start = pairs.len();
                        next = (x, negated);
                    }
                }
            };
            self.set_forms(pairs.drain(start..), found);
            loop {
                let Some((from, then)) = waiting.pop() else {
                    return Some(found);
                };
                match self.nnf_resume(then, found)? {
                    Step::Done(x) => {
                        found = x;
                        self.set_forms(pairs.drain(from..), x);
                    }
                    Step::Then(x, negated) => {
                        start = from;
                        next = (x, negated);
                        break;
                    }
                    Step::Operand(x, negated, then) => {
                        waiting.push((from, then));
                        start = pairs.len();
                        next = (x, negated);
                        break;
                    }
                }
            }
        }
    }

    /// One expression of [`Self::normal_form`]: its form, or the operand to normalise first.
    fn nnf_step(&mut self, id: ExprId, negated: bool) -> Option<Step> {
        if !self.work(1) {
            return None;
        }
        // An intersection or a union is read in place, an operand a step: its operands are
        // never copied whole. `¬(A ⊓ B)` is `¬A ⊔ ¬B`.
        let set = match self.get(id) {
            ClassExpr::And(xs) => Some((false, xs.first().copied())),
            ClassExpr::Or(xs) => Some((true, xs.first().copied())),
            _ => None,
        };
        if let Some((or, first)) = set {
            return Some(self.nnf_set(id, first, negated, or != negated));
        }
        if negated {
            return self.nnf_not_step(id);
        }
        let out = match *self.get(id) {
            ClassExpr::Not(x) => return Some(Step::Then(x, true)),
            ClassExpr::Some(r, x) => return Some(Step::wrap(x, false, ClassExpr::Some, r)),
            ClassExpr::All(r, x) => return Some(Step::wrap(x, false, ClassExpr::All, r)),
            ClassExpr::Min(n, r, x) => return Some(Step::count(x, false, ClassExpr::Min, n, r)),
            ClassExpr::Max(n, r, x) => return Some(Step::count(x, false, ClassExpr::Max, n, r)),
            ClassExpr::Exact(n, r, x) => {
                return Some(Step::Operand(x, false, Waiting::Exact(n, r)));
            }
            ClassExpr::HasValue(r, a) => {
                let nominal = self.e(ClassExpr::OneOf(vec![a]));
                ClassExpr::Some(r, nominal)
            }
            ClassExpr::DataExact(n, d, r) => {
                let min = self.e(ClassExpr::DataMin(n, d, r));
                let max = self.e(ClassExpr::DataMax(n, d, r));
                ClassExpr::And(crate::model::canonical(vec![min, max]))
            }
            ClassExpr::DataHasValue(d, v) => {
                let r = self.range(DataRange::OneOf(vec![v]));
                ClassExpr::DataSome(d, r)
            }
            // In negation normal form already: its own form.
            _ => return Some(Step::Done(id)),
        };
        Some(Step::Done(self.e(out)))
    }

    /// [`Self::nnf_step`] of `¬id`, `id` no intersection or union.
    fn nnf_not_step(&mut self, id: ExprId) -> Option<Step> {
        let out = match *self.get(id) {
            ClassExpr::Class(a) if self.unfolded.by_class.contains_key(&a) => {
                return Some(Step::Then(self.unfolded.by_class[&a], true));
            }
            ClassExpr::Class(_) | ClassExpr::HasSelf(_) => ClassExpr::Not(id),
            ClassExpr::OneOf(ref xs) => {
                // ¬{a, b} = ¬{a} ⊓ ¬{b}: each a literal of its own, its members read in place.
                let n = xs.len();
                let mut parts = Vec::with_capacity(n);
                for at in 0..n {
                    let ClassExpr::OneOf(xs) = self.get(id) else {
                        unreachable!("an enumeration")
                    };
                    let a = xs[at];
                    let one = self.e(ClassExpr::OneOf(vec![a]));
                    parts.push(self.e(ClassExpr::Not(one)));
                    if self.stopped.is_some() {
                        return None;
                    }
                }
                if parts.len() == 1 {
                    return Some(Step::Done(parts[0]));
                }
                if !self.canonical(&mut parts) {
                    return None;
                }
                ClassExpr::And(parts)
            }
            ClassExpr::Thing => ClassExpr::Nothing,
            ClassExpr::Nothing => ClassExpr::Thing,
            ClassExpr::Not(x) => return Some(Step::Then(x, false)),
            ClassExpr::And(_) | ClassExpr::Or(_) => unreachable!("read in place"),
            ClassExpr::Some(r, x) => return Some(Step::wrap(x, true, ClassExpr::All, r)),
            ClassExpr::All(r, x) => return Some(Step::wrap(x, true, ClassExpr::Some, r)),
            ClassExpr::Min(0, _, _) => ClassExpr::Nothing,
            ClassExpr::Min(n, r, x) => {
                return Some(Step::count(x, false, ClassExpr::Max, n - 1, r));
            }
            ClassExpr::Max(n, r, x) => {
                let n = n.checked_add(1)?;
                return Some(Step::count(x, false, ClassExpr::Min, n, r));
            }
            ClassExpr::Exact(n, r, x) => {
                return Some(Step::Operand(x, false, Waiting::NotExact(n, r)));
            }
            ClassExpr::HasValue(r, a) => {
                let nominal = self.e(ClassExpr::OneOf(vec![a]));
                // A nominal's complement is read at once: no operand to wait for.
                let not = self.nnf_not(nominal)?;
                ClassExpr::All(r, not)
            }
            ClassExpr::DataSome(d, r) => ClassExpr::DataAll(d, self.range_not(r)),
            ClassExpr::DataAll(d, r) => ClassExpr::DataSome(d, self.range_not(r)),
            ClassExpr::DataMin(0, _, _) => ClassExpr::Nothing,
            ClassExpr::DataMin(n, d, r) => ClassExpr::DataMax(n - 1, d, r),
            ClassExpr::DataMax(n, d, r) => ClassExpr::DataMin(n.checked_add(1)?, d, r),
            ClassExpr::DataExact(n, d, r) => {
                let more = self.e(ClassExpr::DataMin(n.checked_add(1)?, d, r));
                if n == 0 {
                    return Some(Step::Done(more));
                }
                let fewer = self.e(ClassExpr::DataMax(n - 1, d, r));
                ClassExpr::Or(crate::model::canonical(vec![fewer, more]))
            }
            ClassExpr::DataHasValue(d, v) => {
                let one = self.range(DataRange::OneOf(vec![v]));
                ClassExpr::DataAll(d, self.range_not(one))
            }
        };
        Some(Step::Done(self.e(out)))
    }

    /// The intersection (`or`: the union) of the forms of the operands of `of`, `first` the
    /// first, each negated or none: its first operand to normalise, or the empty one.
    fn nnf_set(&mut self, of: ExprId, first: Option<ExprId>, negated: bool, or: bool) -> Step {
        let Some(first) = first else {
            return Step::Done(self.e(if or {
                ClassExpr::Or(Vec::new())
            } else {
                ClassExpr::And(Vec::new())
            }));
        };
        let then = Waiting::Set {
            negated,
            or,
            of,
            next: 1,
            done: Vec::new(),
        };
        Step::Operand(first, negated, then)
    }

    /// What `then` builds of its operand's form `x`.
    fn nnf_resume(&mut self, then: Waiting, x: ExprId) -> Option<Step> {
        let out = match then {
            Waiting::Set {
                negated,
                or,
                of,
                next,
                mut done,
            } => {
                done.push(x);
                if let Some(&operand) = self.operands(of).get(next) {
                    let then = Waiting::Set {
                        negated,
                        or,
                        of,
                        next: next + 1,
                        done,
                    };
                    return Some(Step::Operand(operand, negated, then));
                }
                if !self.canonical(&mut done) {
                    return None;
                }
                if or {
                    ClassExpr::Or(done)
                } else {
                    ClassExpr::And(done)
                }
            }
            Waiting::Wrap(make, r) => make(r, x),
            Waiting::Count(make, n, r) => make(n, r, x),
            Waiting::Exact(n, r) => {
                let min = self.e(ClassExpr::Min(n, r, x));
                let max = self.e(ClassExpr::Max(n, r, x));
                ClassExpr::And(crate::model::canonical(vec![min, max]))
            }
            Waiting::NotExact(n, r) => {
                let more = self.e(ClassExpr::Min(n.checked_add(1)?, r, x));
                if n == 0 {
                    return Some(Step::Done(more));
                }
                let fewer = self.e(ClassExpr::Max(n - 1, r, x));
                ClassExpr::Or(crate::model::canonical(vec![fewer, more]))
            }
        };
        Some(Step::Done(self.e(out)))
    }

    fn gci(&mut self, body: Vec<BodyAtom>, items: Vec<Item>, source: usize) {
        self.queue.push(Gci {
            body,
            items,
            source,
            taker: Taker::Axiom(source),
        });
    }

    /// The definition of the shared name `name` (a fresh name, or an automaton's start
    /// state for its end state's).
    fn define(&mut self, name: u32, body: Vec<BodyAtom>, items: Vec<Item>, source: usize) {
        self.queue.push(Gci {
            body,
            items,
            source,
            taker: Taker::Name(name),
        });
    }

    fn sub(&mut self, mut sub: ExprId, mut sup: ExprId, source: usize) {
        // `∃R.D ⊑ E` over a non-simple R as the equivalent `D ⊑ ∀R⁻.E`, as `fresh_negative`
        // does for nested occurrences: Horn through R⁻'s automaton where E is a literal.
        // Read as `∀R.¬D ⊔ E`, R's start state stands beside E in a head with an empty
        // body, a disjunction at every node (ore_ont_10212: definitions `C ≡ ∃has_part.D`
        // over the transitive has_part grew the model without end; HermiT 0.2 s).
        // Only the shape is read here: `sub` itself goes in negated, below. Each such
        // existential in turn, in a loop (their nesting depth is no call depth).
        while let Some(nnf_sub) = self.nnf(sub)
            && let ClassExpr::Some(r, d) = *self.get(nnf_sub)
            && self.non_simple.contains(&r.named())
        {
            sup = self.e(ClassExpr::All(r.inverse(), sup));
            sub = d;
        }
        let (Some(a), Some(b)) = (self.nnf_not(sub), self.nnf(sup)) else {
            return self.uncounted(source);
        };
        self.gci(Vec::new(), vec![Item::Expr(a), Item::Expr(b)], source);
    }

    /// Axiom `source` needs `≥ n + 1` past a `u32` count (`nnf_not`): what it gave until
    /// then holds, the rest is left out, and the axiom is unsupported.
    fn uncounted(&mut self, source: usize) {
        self.fail(Taker::Axiom(source), Unsupported::UncountedNegation);
    }

    /// The current taker takes the shared name `name` from the caches; if `name`'s
    /// definition can't be read in full, neither can the taker, for each of its causes.
    fn take(&mut self, name: u32) {
        self.takers.entry(name).or_default().push(self.taker);
        if let Some(causes) = self.failed.get(&name) {
            for why in causes.clone() {
                self.fail(self.taker, why);
            }
        }
    }

    /// `taker` can't be read in full (`why`): what it gave until then holds, the rest is
    /// left out. An axiom is unsupported; a shared name's definition fails, and so does
    /// everything that took the name, then or later (`take`): each is weaker without it.
    /// Each cause of a name's goes to its takers once, so every taker has every cause,
    /// whatever order the names were taken and failed in. Once the task is stopped nothing
    /// is recorded: the normalisation ends with that stop.
    fn fail(&mut self, taker: Taker, why: Unsupported) {
        if self.stopped.is_some() {
            return;
        }
        let mut todo = vec![taker];
        while let Some(taker) = todo.pop() {
            match taker {
                Taker::Axiom(index) => self.leave_out(index, why),
                Taker::Name(name) => {
                    let causes = self.failed.entry(name).or_default();
                    if !causes.contains(&why) {
                        causes.push(why);
                        todo.extend(self.takers.get(&name).into_iter().flatten());
                    }
                }
            }
        }
    }

    /// `role(x, y)` as a body atom.
    fn edge(role: ObjProp, from: Var, to: Var) -> BodyAtom {
        match role {
            ObjProp::Named(p) => BodyAtom::Role(p, from, to),
            ObjProp::Inverse(p) => BodyAtom::Role(p, to, from),
        }
    }

    fn head_edge(role: ObjProp, from: Var, to: Var) -> HeadAtom {
        match role {
            ObjProp::Named(p) => HeadAtom::Role(p, from, to),
            ObjProp::Inverse(p) => HeadAtom::Role(p, to, from),
        }
    }

    /// Whether `axiom` holds in every interpretation by the meaning of the universal data
    /// property: `SubDataPropertyOf(p, owl:topDataProperty)`. Nothing to encode, so it is
    /// neither a clause nor unsupported (ontologies declare their data properties so).
    fn tautology(&self, axiom: &Axiom) -> bool {
        matches!(axiom, Axiom::SubDataPropertyOf(_, sup)
            if Some(*sup) == self.ontology.builtin.top_data)
    }

    /// Whether `axiom` mentions the universal data property (the object one is encoded
    /// before: `universal.rs`).
    fn uses_top(&self, axiom: &Axiom) -> bool {
        self.mentions.in_axiom(axiom, TOP_DATA)
    }

    /// The bottom properties relate nothing: `⊤ ⊑ ∀R.⊥` for the object property (a GCI,
    /// so that a chain reaching it passes R's automaton), `R(x, v) → ⊥` for the data
    /// property; from each axiom that mentions them, a unit each. Without either, no pass.
    fn bottom_properties(&mut self) {
        let builtin = self.ontology.builtin;
        if builtin.bottom_object.is_none() && builtin.bottom_data.is_none() {
            return;
        }
        let ontology = self.ontology;
        for (index, axiom) in ontology.axioms.iter().enumerate() {
            if !self.work(1) {
                return;
            }
            if let Some(bottom) = builtin.bottom_object
                && self.mentions.in_axiom(axiom, BOTTOM_OBJECT)
            {
                let nothing = self.e(ClassExpr::Nothing);
                let none = self.e(ClassExpr::All(ObjProp::Named(bottom), nothing));
                self.gci(Vec::new(), vec![Item::Expr(none)], index);
            }
            if let Some(bottom) = builtin.bottom_data
                && self.mentions.in_axiom(axiom, BOTTOM_DATA)
            {
                self.add(
                    vec![BodyAtom::Data(bottom, Var::X, Var::V(0))],
                    Vec::new(),
                    index,
                );
            }
        }
    }

    fn axiom(&mut self, index: usize, axiom: &Axiom) {
        self.taker = Taker::Axiom(index);
        let (x, y) = (Var::X, Var::Y(0));
        match axiom {
            Axiom::Declaration(..) => {}
            Axiom::SubClassOf(a, b) => self.sub(*a, *b, index),
            Axiom::EquivalentClasses(_) if self.unfolded.by_axiom.contains_key(&index) => {
                // `A ⊑ D` only, with `¬A` as a literal (elsewhere it unfolds to `¬D`).
                let (a, d) = self.unfolded.by_axiom[&index];
                let not_a = self.e(ClassExpr::Not(a));
                let Some(d) = self.nnf(d) else {
                    return self.uncounted(index);
                };
                self.gci(Vec::new(), vec![Item::Expr(not_a), Item::Expr(d)], index);
            }
            Axiom::EquivalentClasses(xs) => {
                for pair in xs.windows(2) {
                    self.sub(pair[0], pair[1], index);
                    self.sub(pair[1], pair[0], index);
                }
            }
            Axiom::DisjointClasses(xs) => {
                for (i, &a) in xs.iter().enumerate() {
                    for &b in &xs[i + 1..] {
                        let (Some(na), Some(nb)) = (self.nnf_not(a), self.nnf_not(b)) else {
                            return self.uncounted(index);
                        };
                        self.gci(Vec::new(), vec![Item::Expr(na), Item::Expr(nb)], index);
                    }
                }
            }
            Axiom::DisjointUnion(class, xs) => {
                // The class as read: a named class, `⊤` or `⊥`.
                let union = self.e(ClassExpr::Or(xs.clone()));
                self.sub(*class, union, index);
                self.sub(union, *class, index);
                for (i, &a) in xs.iter().enumerate() {
                    for &b in &xs[i + 1..] {
                        let (Some(na), Some(nb)) = (self.nnf_not(a), self.nnf_not(b)) else {
                            return self.uncounted(index);
                        };
                        self.gci(Vec::new(), vec![Item::Expr(na), Item::Expr(nb)], index);
                    }
                }
            }
            Axiom::ObjectPropertyDomain(r, c) => {
                // The range of the inverse, `⊤ ⊑ ∀R⁻.C`, as a range goes: a non-simple R then
                // passes its (inverse) automaton, so an edge a chain or transitivity implies
                // fires the domain too, and the clauses stay Horn. A raw `R(x, y) → C(x)`
                // saw asserted edges only (found by the context core's EL gate); the form
                // `⊤ ⊑ C ⊔ ∀R.⊥` made every such domain disjunctive (found by the U1 bound,
                // whose split turned the disjunction into typing everything C: LUBM's
                // transitive subOrganizationOf; 3 October 2026).
                let Some(c) = self.nnf(*c) else {
                    return self.uncounted(index);
                };
                let all = self.e(ClassExpr::All(r.inverse(), c));
                self.gci(Vec::new(), vec![Item::Expr(all)], index);
            }
            Axiom::ObjectPropertyRange(r, c) => {
                let Some(c) = self.nnf(*c) else {
                    return self.uncounted(index);
                };
                let all = self.e(ClassExpr::All(*r, c));
                self.gci(Vec::new(), vec![Item::Expr(all)], index);
            }
            Axiom::ObjectCharacteristic(kind, r) => match kind {
                Characteristic::Functional | Characteristic::InverseFunctional => {
                    let role = match kind {
                        Characteristic::Functional => *r,
                        _ => r.inverse(),
                    };
                    let thing = self.e(ClassExpr::Thing);
                    let max = self.e(ClassExpr::Max(1, role, thing));
                    self.gci(Vec::new(), vec![Item::Expr(max)], index);
                }
                Characteristic::Reflexive => {
                    self.add(Vec::new(), vec![Self::head_edge(*r, x, x)], index);
                }
                Characteristic::Irreflexive => {
                    self.add(vec![Self::edge(*r, x, x)], Vec::new(), index);
                }
                Characteristic::Asymmetric => {
                    self.add(
                        vec![Self::edge(*r, x, y), Self::edge(*r, y, x)],
                        Vec::new(),
                        index,
                    );
                }
                Characteristic::Symmetric => {
                    self.add(
                        vec![Self::edge(*r, x, y)],
                        vec![Self::head_edge(*r, y, x)],
                        index,
                    );
                }
                // Through the automata.
                Characteristic::Transitive => {}
            },
            Axiom::SubObjectPropertyOf(chain, sup) => {
                if let [sub] = chain[..] {
                    self.add(
                        vec![Self::edge(sub, x, y)],
                        vec![Self::head_edge(*sup, x, y)],
                        index,
                    );
                }
            }
            Axiom::EquivalentObjectProperties(ps) => {
                for pair in ps.windows(2) {
                    let (a, b) = (pair[0], pair[1]);
                    self.add(
                        vec![Self::edge(a, x, y)],
                        vec![Self::head_edge(b, x, y)],
                        index,
                    );
                    self.add(
                        vec![Self::edge(b, x, y)],
                        vec![Self::head_edge(a, x, y)],
                        index,
                    );
                }
            }
            Axiom::InverseObjectProperties(a, b) => {
                self.add(
                    vec![Self::edge(*a, x, y)],
                    vec![Self::head_edge(*b, y, x)],
                    index,
                );
                self.add(
                    vec![Self::edge(*b, x, y)],
                    vec![Self::head_edge(*a, y, x)],
                    index,
                );
            }
            Axiom::DisjointObjectProperties(ps) => {
                for (i, &a) in ps.iter().enumerate() {
                    for &b in &ps[i + 1..] {
                        self.add(
                            vec![Self::edge(a, x, y), Self::edge(b, x, y)],
                            Vec::new(),
                            index,
                        );
                    }
                }
            }
            Axiom::SubDataPropertyOf(a, b) => {
                let v = Var::V(0);
                self.add(
                    vec![BodyAtom::Data(*a, x, v)],
                    vec![HeadAtom::DataRole(*b, x, v)],
                    index,
                );
            }
            Axiom::EquivalentDataProperties(ps) => {
                let v = Var::V(0);
                for pair in ps.windows(2) {
                    self.add(
                        vec![BodyAtom::Data(pair[0], x, v)],
                        vec![HeadAtom::DataRole(pair[1], x, v)],
                        index,
                    );
                    self.add(
                        vec![BodyAtom::Data(pair[1], x, v)],
                        vec![HeadAtom::DataRole(pair[0], x, v)],
                        index,
                    );
                }
            }
            Axiom::DisjointDataProperties(ps) => {
                // Two data variables and their inequality, decided by the datatype theory:
                // one shared variable matched only values on one data node, and missed a
                // literal and an equal value made for an existential (W3C "Inconsistent
                // Disjoint Dataproperties" answered consistent, 5 October 2026).
                let (v, w) = (Var::V(0), Var::V(1));
                for (i, &a) in ps.iter().enumerate() {
                    for &b in &ps[i + 1..] {
                        self.add(
                            vec![BodyAtom::Data(a, x, v), BodyAtom::Data(b, x, w)],
                            vec![HeadAtom::DataUnequal(v, w)],
                            index,
                        );
                    }
                }
            }
            Axiom::DataPropertyDomain(d, c) => {
                let Some(c) = self.nnf(*c) else {
                    return self.uncounted(index);
                };
                self.gci(
                    vec![BodyAtom::Data(*d, x, Var::V(0))],
                    vec![Item::Expr(c)],
                    index,
                );
            }
            Axiom::DataPropertyRange(d, r) => {
                let v = Var::V(0);
                self.add(
                    vec![BodyAtom::Data(*d, x, v)],
                    vec![HeadAtom::DataIn(*r, v)],
                    index,
                );
            }
            Axiom::FunctionalDataProperty(d) => {
                let (v, w) = (Var::V(0), Var::V(1));
                self.add(
                    vec![BodyAtom::Data(*d, x, v), BodyAtom::Data(*d, x, w)],
                    vec![HeadAtom::DataEqual(v, w)],
                    index,
                );
            }
            Axiom::DatatypeDefinition(t, r) => {
                self.leave_out(index, Unsupported::DatatypeDefinitions);
                self.put(|o| &mut o.definitions, (*t, *r));
            }
            Axiom::HasKey(c, objects, data) => {
                self.leave_out(index, Unsupported::Keys);
                self.key(index, *c, objects, data);
            }
            Axiom::ClassAssertion(c, a) => {
                // A positive atomic class is its own normal form: no walk, no memo entry.
                let c = match *self.get(*c) {
                    ClassExpr::Class(_) | ClassExpr::Thing | ClassExpr::Nothing => *c,
                    _ => match self.nnf(*c) {
                        Some(c) => c,
                        None => return self.uncounted(index),
                    },
                };
                let concept = match *self.get(c) {
                    ClassExpr::Class(name) => Concept::Named(name),
                    ClassExpr::Thing => return,
                    _ => Concept::Fresh(self.fresh_positive(c, index)),
                };
                self.put(|o| &mut o.facts.concepts, (concept, *a, index));
            }
            Axiom::ObjectPropertyAssertion(p, a, b) => {
                self.put(|o| &mut o.facts.roles, (*p, *a, *b, index))
            }
            Axiom::NegativeObjectPropertyAssertion(p, a, b) => {
                self.put(|o| &mut o.facts.not_roles, (*p, *a, *b, index))
            }
            Axiom::DataPropertyAssertion(p, a, v) => {
                self.put(|o| &mut o.facts.data, (*p, *a, *v, index))
            }
            Axiom::NegativeDataPropertyAssertion(p, a, v) => {
                self.put(|o| &mut o.facts.not_data, (*p, *a, *v, index))
            }
            Axiom::SameIndividual(xs) => {
                for pair in xs.windows(2) {
                    self.put(|o| &mut o.facts.same, (pair[0], pair[1], index));
                }
            }
            Axiom::DifferentIndividuals(xs) => {
                for (i, &a) in xs.iter().enumerate() {
                    for &b in &xs[i + 1..] {
                        self.put(|o| &mut o.facts.different, (a, b, index));
                    }
                }
            }
        }
    }

    /// A key as DL-safe rules (`SafeRule`).
    ///
    /// The key's pairs are the property's whole extension (OWL 2 Direct Semantics: `(x, z)
    /// ∈ (OPE)^OP`), which for a non-simple property includes what its chains and
    /// transitivity compose, not only its edges. So for a non-simple property `P` the rule
    /// reads, for each named individual `z`, the fresh name `Q` of `∃P.{z} ⊑ Q`, derived
    /// through `P`'s automaton (`{z} ⊑ ∀P⁻.Q`, deterministic: `Q` holds exactly where a
    /// `P`-path reaches `z`), O(individuals × the automaton) per non-simple key property.
    /// The names are the rule's `reach`, a group per property: one rule per key (a rule per
    /// combination of individuals was their number to the power of the properties, review
    /// A-1205). An edge alone missed `r(a, c)` from `r(a, b)`, `r(b, c)` with `r`
    /// transitive (HermiT reads edges too; Openllet doesn't).
    fn key(&mut self, index: usize, class: ExprId, objects: &[ObjProp], data: &[Term]) {
        // A value per data property; a shared target per object property, after `y`.
        let (Some(values), Some(targets)) = (
            variables(&mut 0, data.len()),
            variables(&mut 1, objects.len()),
        ) else {
            self.leave_out(index, Unsupported::TooWide);
            return;
        };
        // A non-simple property with no named individual to reach: no pair the key merges,
        // no rule, and no name taken.
        if objects.iter().any(|p| self.non_simple.contains(&p.named()))
            && self.ontology.named_individuals().is_empty()
        {
            return;
        }
        let (x, y) = (Var::X, Var::Y(0));
        let mut body = Vec::new();
        let Some(c) = self.nnf(class) else {
            return self.uncounted(index);
        };
        let concept = match *self.get(c) {
            ClassExpr::Thing => None,
            ClassExpr::Class(a) => Some(Concept::Named(a)),
            _ => match self.fresh_negative(c, index) {
                Some(q) => Some(Concept::Fresh(q)),
                None => return self.uncounted(index),
            },
        };
        if let Some(concept) = concept {
            body.push(BodyAtom::Concept(concept, x));
            body.push(BodyAtom::Concept(concept, y));
        }
        for (&d, v) in data.iter().zip(values) {
            let v = Var::V(v);
            body.push(BodyAtom::Data(d, x, v));
            body.push(BodyAtom::Data(d, y, v));
        }
        // Each object property: its edges to a shared target, or a reach name per named
        // individual.
        let mut reach = Vec::new();
        for (&p, target) in objects.iter().zip(targets) {
            if self.non_simple.contains(&p.named()) {
                let mut group = Vec::new();
                for z in self.ontology.named_individuals() {
                    let one = self.e(ClassExpr::OneOf(vec![z]));
                    let some = self.e(ClassExpr::Some(p, one));
                    let Some(q) = self.fresh_negative(some, index) else {
                        return self.uncounted(index);
                    };
                    group.push(Concept::Fresh(q));
                }
                reach.push(group);
            } else {
                let z = Var::Y(target);
                body.push(Self::edge(p, x, z));
                body.push(Self::edge(p, y, z));
            }
        }
        self.put(
            |o| &mut o.rules,
            SafeRule {
                body,
                head: vec![HeadAtom::Equal(x, y)],
                source: index,
                reach,
            },
        );
    }

    fn new_fresh(&mut self, of: FreshOf) -> u32 {
        let name = self.out.fresh.len() as u32;
        self.put(|o| &mut o.fresh, of);
        name
    }

    /// A fresh `Q ⊑ e` (`e` in negation normal form).
    fn fresh_positive(&mut self, e: ExprId, source: usize) -> u32 {
        if let Some(&q) = self.positive.get(&e) {
            self.take(q);
            return q;
        }
        let q = self.new_fresh(FreshOf::Expr {
            expr: e,
            positive: true,
        });
        self.positive.insert(e, q);
        self.take(q);
        self.define(
            q,
            Vec::new(),
            vec![Item::NotFresh(q), Item::Expr(e)],
            source,
        );
        q
    }

    /// A fresh `e ⊑ Q` (`e` in negation normal form); `None` where `¬e` needs `≥ n + 1`
    /// past a `u32` count (`nnf_not`), and then no name is made.
    fn fresh_negative(&mut self, e: ExprId, source: usize) -> Option<u32> {
        if let Some(&q) = self.negative.get(&e) {
            self.take(q);
            return Some(q);
        }
        let through = match *self.get(e) {
            ClassExpr::Some(r, d) if self.non_simple.contains(&r.named()) => Some((r, d)),
            _ => None,
        };
        // The negation first: a name is made, and kept for `e`, only with its definition.
        let not = self.nnf_not(through.map_or(e, |(_, d)| d))?;
        let q = self.new_fresh(FreshOf::Expr {
            expr: e,
            positive: false,
        });
        self.negative.insert(e, q);
        self.take(q);
        if let Some((r, _)) = through {
            // `∃R.D ⊑ Q` as `D ⊑ ∀R⁻.Q`: Horn through R⁻'s automaton where D is a
            // literal (`∀R.¬D ⊔ Q` would put R's start state beside Q in a head). Q's
            // definition takes the automaton; with `¬D` a tautology (`D` is `⊥`) it holds
            // as it is, and takes nothing.
            if self.flatten(vec![Item::Expr(not)]).is_none() {
                return Some(q);
            }
            let outer = std::mem::replace(&mut self.taker, Taker::Name(q));
            let start = self.automaton(r.inverse(), Item::Fresh(q), source);
            self.taker = outer;
            // Stopped: the normalisation ends with that stop, so nothing more is made.
            let start = start?;
            self.define(
                q,
                Vec::new(),
                vec![Item::Expr(not), Item::Fresh(start)],
                source,
            );
            return Some(q);
        }
        self.define(q, Vec::new(), vec![Item::Expr(not), Item::Fresh(q)], source);
        Some(q)
    }

    /// Whether `c` (in negation normal form) clausifies into body atoms only: a negated
    /// name or nominal, or `⊥`.
    fn negative_filler(&self, c: ExprId) -> bool {
        match *self.get(c) {
            ClassExpr::Nothing => true,
            ClassExpr::Not(inner) => match self.get(inner) {
                ClassExpr::Class(_) => true,
                ClassExpr::OneOf(xs) => xs.len() == 1,
                _ => false,
            },
            _ => false,
        }
    }

    fn drain(&mut self) {
        while self.work(1)
            && let Some(gci) = self.queue.pop()
        {
            self.taker = gci.taker;
            if let Err(why) = self.clausify(gci) {
                self.fail(self.taker, why);
            }
        }
    }

    /// The disjuncts of `items`, flattened; `None` if one is `⊤` (a tautology): `⊤`, `∀R.⊤`,
    /// `≥ 0 R.C`. Before `clausify` takes any shared name, so a tautology takes none. Each
    /// expression is expanded once per call, deduplicated before it is descended into: a
    /// union shared along many paths costs its size, not the number of paths.
    fn flatten(&mut self, items: Vec<Item>) -> Option<Vec<Item>> {
        let mut seen = std::mem::take(&mut self.flattened);
        let out = self.flatten_seen(items, &mut seen);
        seen.clear();
        self.flattened = seen;
        out
    }

    fn flatten_seen(
        &mut self,
        items: Vec<Item>,
        seen: &mut HashSet<ExprId, foldhash::fast::RandomState>,
    ) -> Option<Vec<Item>> {
        let mut out = Vec::new();
        let mut stack = items;
        while let Some(item) = stack.pop() {
            if !self.work(1) {
                return None;
            }
            let Item::Expr(e) = item else {
                out.push(item);
                continue;
            };
            // Read in place: a union is copied onto the stack only the first time.
            match self.classes.get(e.0) {
                ClassExpr::Thing | ClassExpr::Min(0, ..) | ClassExpr::DataMin(0, ..) => {
                    return None;
                }
                ClassExpr::All(_, c) if matches!(self.get(*c), ClassExpr::Thing) => return None,
                ClassExpr::Nothing => {}
                // A union reached again adds nothing: the rest are deduplicated below.
                ClassExpr::Or(_) if !seen.insert(e) => {}
                ClassExpr::Or(xs) => {
                    let done = self.poll.extend(&mut stack, xs, Item::Expr);
                    if !self.keep(done) {
                        return None;
                    }
                }
                _ => out.push(item),
            }
        }
        self.canonical(&mut out).then_some(out)
    }

    /// The clause of `gci`, or why it can't be read in full (`drain` fails its taker).
    fn clausify(&mut self, gci: Gci) -> Result<(), Unsupported> {
        let Some(items) = self.flatten(gci.items) else {
            return Ok(());
        };
        // A conjunction among the disjuncts: a GCI per conjunct, `(A ⊓ B) ⊔ R` as
        // `A ⊔ R` and `B ⊔ R`, so that `A ⊔ B ⊑ C` gives the Horn clauses `A → C` and
        // `B → C` (a fresh name for `¬A ⊓ ¬B` made it `⊤ → C ∨ Q`: found by the U1
        // bound, which then typed everything C on OWL2Bench; 4 October 2026). Up to
        // `MAX_DISTRIBUTED` GCIs from one; past that, fresh names.
        let conjuncts: Vec<(ExprId, usize)> = items
            .iter()
            .filter_map(|i| match i {
                Item::Expr(e) => match self.get(*e) {
                    ClassExpr::And(xs) => Some((*e, xs.len())),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let product = conjuncts
            .iter()
            .try_fold(1usize, |acc, &(_, n)| acc.checked_mul(n))
            .unwrap_or(usize::MAX);
        // A fresh name's definition of one conjunction, `Q ⊑ C₁ ⊓ … ⊓ Cₙ`, is split whatever
        // n is: n GCIs of two disjuncts, nothing distributed, where a name for the
        // conjunction would make a definition `Q ⊑ Q`. Any other split spends the axiom's
        // descent ([`MAX_DESCENT`]): past it, the conjunction takes its name, one
        // definition shared by every use (n inclusions `Aᵢ ⊑ W` of one wide `W` give n
        // clauses and W's n, never n²).
        let alone = items.len() == 2 && conjuncts.len() == 1 && matches!(gci.taker, Taker::Name(_));
        // Looked up only where a conjunction would split.
        let spent = |me: &Self| me.distributed.get(&gci.source).copied().unwrap_or(0);
        if let Some(&(e, n)) = conjuncts.first()
            && (alone || product <= MAX_DISTRIBUTED && spent(self) + n <= MAX_DESCENT)
        {
            if !alone {
                self.distributed.insert(gci.source, spent(self) + n);
            }
            for at in 0..n {
                if !self.work(items.len()) {
                    break;
                }
                let x = self.operands(e)[at];
                let mut split: Vec<Item> = items
                    .iter()
                    .copied()
                    .filter(|i| *i != Item::Expr(e))
                    .collect();
                // A conjunct that is itself a conjunction keeps its sharing: its fresh name,
                // whose definition is split once however many GCIs reach it.
                split.push(match self.classes.get(x.0) {
                    ClassExpr::And(_) => Item::Fresh(self.fresh_positive(x, gci.source)),
                    _ => Item::Expr(x),
                });
                if !self.canonical(&mut split) {
                    break;
                }
                // A shared conjunction splits into equal GCIs along many paths: each is
                // queued once, with the provenance that makes its clause.
                let key = (gci.body.clone(), split.clone(), gci.source, gci.taker);
                if self.split.insert(key) {
                    self.queue.push(Gci {
                        body: gci.body.clone(),
                        items: split,
                        source: gci.source,
                        taker: gci.taker,
                    });
                }
            }
            return Ok(());
        }
        let mut body = gci.body;
        let mut head = Vec::new();
        let mut next_y = body
            .iter()
            .filter_map(|b| match b {
                BodyAtom::Role(_, a, b) => Some([*a, *b]),
                _ => None,
            })
            .flatten()
            .filter_map(|v| match v {
                Var::Y(i) => Some(u32::from(i) + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let mut next_v = body
            .iter()
            .filter_map(|b| match b {
                BodyAtom::Data(_, _, Var::V(i)) => Some(u32::from(*i) + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let many = items.len() > 1;
        for item in items {
            let e = match item {
                Item::Fresh(q) => {
                    head.push(HeadAtom::Concept(Concept::Fresh(q), Var::X));
                    continue;
                }
                Item::NotFresh(q) => {
                    body.push(BodyAtom::Concept(Concept::Fresh(q), Var::X));
                    continue;
                }
                Item::Expr(e) => e,
            };
            if !self.work(1) {
                return Ok(());
            }
            match *self.get(e) {
                ClassExpr::Class(a) => head.push(HeadAtom::Concept(Concept::Named(a), Var::X)),
                ClassExpr::Not(inner) => match *self.get(inner) {
                    ClassExpr::Class(a) => body.push(BodyAtom::Concept(Concept::Named(a), Var::X)),
                    ClassExpr::OneOf(ref xs) if xs.len() == 1 => {
                        body.push(BodyAtom::Nominal(xs[0], Var::X))
                    }
                    ClassExpr::HasSelf(r) => body.push(Self::edge(r, Var::X, Var::X)),
                    _ => unreachable!("negation normal form"),
                },
                ClassExpr::OneOf(_) => {
                    let ClassExpr::OneOf(xs) = self.classes.get(e.0) else {
                        unreachable!("an enumeration")
                    };
                    let done = self
                        .poll
                        .extend(&mut head, xs, |a| HeadAtom::Nominal(a, Var::X));
                    if !self.keep(done) {
                        return Ok(());
                    }
                }
                ClassExpr::HasSelf(r) => head.push(Self::head_edge(r, Var::X, Var::X)),
                ClassExpr::And(_) => {
                    let q = self.fresh_positive(e, gci.source);
                    head.push(HeadAtom::Concept(Concept::Fresh(q), Var::X));
                }
                ClassExpr::Some(r, c) => {
                    let filler = self.filler(c, gci.source);
                    head.push(HeadAtom::AtLeast {
                        n: 1,
                        role: r,
                        filler,
                        var: Var::X,
                    });
                }
                ClassExpr::Min(n, r, c) => {
                    let filler = self.filler(c, gci.source);
                    head.push(HeadAtom::AtLeast {
                        n,
                        role: r,
                        filler,
                        var: Var::X,
                    });
                }
                ClassExpr::All(r, c) => {
                    if self.non_simple.contains(&r.named()) {
                        // `∀R.¬D` beside other disjuncts: `¬P` for a name `∃R.D ⊑ P`, which
                        // goes through R⁻'s automaton as `D ⊑ ∀R⁻.P` and stays Horn (the
                        // start state of R's own automaton made `A ⊓ ∃R.D ⊑ B` the
                        // disjunction `A → B ∨ Q`; 4 October 2026).
                        if many && self.negative_filler(c) {
                            let Some(d) = self.nnf_not(c) else {
                                return Err(Unsupported::UncountedNegation);
                            };
                            let some = self.e(ClassExpr::Some(r, d));
                            let Some(p) = self.fresh_negative(some, gci.source) else {
                                return Err(Unsupported::UncountedNegation);
                            };
                            body.push(BodyAtom::Concept(Concept::Fresh(p), Var::X));
                            continue;
                        }
                        // Along the automaton of r: its start state at x. Stopped, the
                        // normalisation ends with that stop: the clause is dropped.
                        let Some(start) = self.automaton(r, Item::Expr(c), gci.source) else {
                            return Ok(());
                        };
                        head.push(HeadAtom::Concept(Concept::Fresh(start), Var::X));
                        continue;
                    }
                    // `x`, the successors and data values so far, and this successor: past
                    // the engines' width, the universal stands for its fresh name.
                    let width = 2 + next_y as usize + next_v as usize;
                    if many && width > self.max_clause_variables {
                        let q = self.fresh_positive(e, gci.source);
                        head.push(HeadAtom::Concept(Concept::Fresh(q), Var::X));
                        continue;
                    }
                    let Some(ys) = variables(&mut next_y, 1) else {
                        return Err(Unsupported::TooWide);
                    };
                    let y = Var::Y(ys[0]);
                    body.push(Self::edge(r, Var::X, y));
                    self.at(c, y, &mut body, &mut head, gci.source);
                }
                ClassExpr::Max(n, r, c) => {
                    let filler = match *self.get(c) {
                        ClassExpr::Thing => None,
                        ClassExpr::Class(a) => Some(Concept::Named(a)),
                        _ => match self.fresh_negative(c, gci.source) {
                            Some(q) => Some(Concept::Fresh(q)),
                            None => return Err(Unsupported::UncountedNegation),
                        },
                    };
                    if n > self.expand_up_to {
                        head.push(HeadAtom::AtMost {
                            n,
                            role: r,
                            filler: filler.map_or(Filler::Top, Filler::Is),
                            var: Var::X,
                        });
                        continue;
                    }
                    let Some(ys) = variables(&mut next_y, n as usize + 1) else {
                        return Err(Unsupported::TooWide);
                    };
                    let ys: Vec<Var> = ys.into_iter().map(Var::Y).collect();
                    for &y in &ys {
                        body.push(Self::edge(r, Var::X, y));
                        if let Some(concept) = filler {
                            body.push(BodyAtom::Concept(concept, y));
                        }
                    }
                    for (i, &a) in ys.iter().enumerate() {
                        for &b in &ys[i + 1..] {
                            head.push(HeadAtom::Equal(a, b));
                        }
                    }
                }
                ClassExpr::DataSome(d, r) => head.push(HeadAtom::DataAtLeast {
                    n: 1,
                    property: d,
                    range: r,
                    var: Var::X,
                }),
                ClassExpr::DataMin(n, d, r) => head.push(HeadAtom::DataAtLeast {
                    n,
                    property: d,
                    range: r,
                    var: Var::X,
                }),
                ClassExpr::DataAll(d, r) => {
                    let Some(vs) = variables(&mut next_v, 1) else {
                        return Err(Unsupported::TooWide);
                    };
                    let v = Var::V(vs[0]);
                    body.push(BodyAtom::Data(d, Var::X, v));
                    head.push(HeadAtom::DataIn(r, v));
                }
                ClassExpr::DataMax(n, d, r) if n > self.expand_up_to => {
                    head.push(HeadAtom::DataAtMost {
                        n,
                        property: d,
                        range: r,
                        var: Var::X,
                    })
                }
                ClassExpr::DataMax(n, d, r) => {
                    let Some(vs) = variables(&mut next_v, n as usize + 1) else {
                        return Err(Unsupported::TooWide);
                    };
                    let vs: Vec<Var> = vs.into_iter().map(Var::V).collect();
                    let outside = self.range_not(r);
                    for &v in &vs {
                        body.push(BodyAtom::Data(d, Var::X, v));
                        head.push(HeadAtom::DataIn(outside, v));
                    }
                    for (i, &a) in vs.iter().enumerate() {
                        for &b in &vs[i + 1..] {
                            head.push(HeadAtom::DataEqual(a, b));
                        }
                    }
                }
                ClassExpr::Thing | ClassExpr::Nothing | ClassExpr::Or(_) => {
                    unreachable!("flattened")
                }
                ref other => unreachable!("not in negation normal form: {other:?}"),
            }
        }
        self.add(body, head, gci.source);
        Ok(())
    }

    /// The filler of an at-least atom for `c`.
    fn filler(&mut self, c: ExprId, source: usize) -> Filler {
        match *self.get(c) {
            ClassExpr::Thing => Filler::Top,
            ClassExpr::Class(a) => Filler::Is(Concept::Named(a)),
            ClassExpr::Not(inner) if matches!(self.get(inner), ClassExpr::Class(_)) => {
                let ClassExpr::Class(a) = *self.get(inner) else {
                    unreachable!()
                };
                Filler::Not(Concept::Named(a))
            }
            _ => Filler::Is(Concept::Fresh(self.fresh_positive(c, source))),
        }
    }

    /// `c` (positive) at the successor `y`, into the clause's body or head.
    fn at(
        &mut self,
        c: ExprId,
        y: Var,
        body: &mut Vec<BodyAtom>,
        head: &mut Vec<HeadAtom>,
        source: usize,
    ) {
        match *self.get(c) {
            ClassExpr::Nothing => {}
            ClassExpr::Class(a) => head.push(HeadAtom::Concept(Concept::Named(a), y)),
            ClassExpr::Not(inner) => match *self.get(inner) {
                ClassExpr::Class(a) => body.push(BodyAtom::Concept(Concept::Named(a), y)),
                ClassExpr::OneOf(ref xs) if xs.len() == 1 => body.push(BodyAtom::Nominal(xs[0], y)),
                _ => {
                    let q = self.fresh_positive(c, source);
                    head.push(HeadAtom::Concept(Concept::Fresh(q), y));
                }
            },
            ClassExpr::OneOf(_) => {
                let ClassExpr::OneOf(xs) = self.classes.get(c.0) else {
                    unreachable!("an enumeration")
                };
                let done = self.poll.extend(head, xs, |a| HeadAtom::Nominal(a, y));
                self.keep(done);
            }
            _ => {
                let q = self.fresh_positive(c, source);
                head.push(HeadAtom::Concept(Concept::Fresh(q), y));
            }
        }
    }

    fn add(&mut self, body: Vec<BodyAtom>, head: Vec<HeadAtom>, source: usize) {
        self.add_needing(body, head, source, Vec::new());
    }

    /// Adds the clause that axiom `source` and the axioms `with` give together; a clause
    /// already there gets them as another way to it. Read for the current taker: of a
    /// shared name's definition, the clause is noted for the name's other axioms
    /// ([`Self::shared_sources`]).
    fn add_needing(
        &mut self,
        body: Vec<BodyAtom>,
        head: Vec<HeadAtom>,
        source: usize,
        with: Vec<usize>,
    ) -> usize {
        let mut needed = with.clone();
        needed.push(source);
        needed.sort_unstable();
        needed.dedup();
        let clause = Clause::new(body, head, needed.clone());
        let key = (clause.body.clone(), clause.head.clone());
        let at = match self.clause_index.get(&key) {
            Some(&at) => {
                let sources = &mut self.out.clauses[at].sources;
                if !sources.contains(&needed) {
                    sources.push(needed);
                }
                at
            }
            None => {
                let at = self.out.clauses.len();
                self.clause_index.insert(key, at);
                self.put(|o| &mut o.clauses, clause);
                at
            }
        };
        if self.exact_provenance
            && let Taker::Name(name) = self.taker
        {
            self.defined.push((at, name, with));
        }
        at
    }

    /// Each clause of a shared name's definition, given by every axiom that takes the name
    /// (directly, or through a definition that takes it), not only by the one that made it:
    /// a cache hit returns the name, and the clauses stay one (review A-1204: `(A ⊓ B)(a)`,
    /// `(A ⊓ B)(b)` share `Q ⊑ A ⊓ B`, and `A(b)` needs the second assertion alone). A
    /// clause gets a source set per such axiom, with what else it needs; a unit a clause and
    /// a set, each set's elements one more.
    fn shared_sources(&mut self) {
        let mut by_clause: HashMap<usize, Vec<(u32, Vec<usize>)>> = HashMap::new();
        for (clause, name, with) in std::mem::take(&mut self.defined) {
            if !self.work(1) {
                return;
            }
            by_clause.entry(clause).or_default().push((name, with));
        }
        // Each name's axioms, the names in the order they were made: one made inside
        // another's definition comes after it, so a walk ends at a name walked already, and a
        // chain of names is walked once, not once a name.
        let mut names: Vec<u32> = by_clause.values().flatten().map(|&(n, _)| n).collect();
        let mut taking: HashMap<u32, Vec<usize>> = HashMap::new();
        let walked = self.poll.canonical(&mut names).and_then(|()| {
            names.iter().try_for_each(|&name| {
                let axioms = taking_axioms(&self.takers, name, &taking, self.poll)?;
                taking.insert(name, axioms);
                Ok(())
            })
        });
        if let Err(stop) = walked {
            self.stopped.get_or_insert(stop);
            return;
        }
        for (clause, mut uses) in by_clause {
            uses.sort_unstable();
            uses.dedup();
            let mut sources = std::mem::take(&mut self.out.clauses[clause].sources);
            let mut seen: HashSet<Vec<usize>> = sources.iter().cloned().collect();
            'uses: for (name, with) in uses {
                for &axiom in &taking[&name] {
                    if !self.work(2 + with.len()) {
                        break 'uses;
                    }
                    let mut set = with.clone();
                    set.push(axiom);
                    set.sort_unstable();
                    set.dedup();
                    if seen.insert(set.clone()) {
                        sources.push(set);
                    }
                }
            }
            self.out.clauses[clause].sources = sources;
            if self.stopped.is_some() {
                return;
            }
        }
    }

    /// The role inclusions of the RBox, each over a named superrole, and the non-simple
    /// roles.
    fn role_inclusions(&mut self, extra: &[(Vec<ObjProp>, ObjProp, usize)]) {
        let mut rias: Vec<(Vec<ObjProp>, ObjProp, usize)> = extra.to_vec();
        for (index, axiom) in self.ontology.axioms.iter().enumerate() {
            if self.uses_top(axiom) {
                continue;
            }
            match axiom {
                Axiom::SubObjectPropertyOf(chain, sup) => rias.push((chain.clone(), *sup, index)),
                Axiom::EquivalentObjectProperties(ps) => {
                    for &a in ps {
                        for &b in ps {
                            if a != b {
                                rias.push((vec![a], b, index));
                            }
                        }
                    }
                }
                Axiom::InverseObjectProperties(a, b) => {
                    rias.push((vec![*a], b.inverse(), index));
                    rias.push((vec![*b], a.inverse(), index));
                }
                Axiom::ObjectCharacteristic(Characteristic::Symmetric, r) => {
                    rias.push((vec![r.inverse()], *r, index));
                }
                Axiom::ObjectCharacteristic(Characteristic::Transitive, r) => {
                    rias.push((vec![*r, *r], *r, index));
                }
                _ => {}
            }
        }
        // Over a named superrole: w ⊑ R⁻ is w⁻ reversed ⊑ R.
        for (chain, sup, index) in rias {
            let (chain, named) = match sup {
                ObjProp::Named(p) => (chain, p),
                ObjProp::Inverse(p) => (chain.iter().rev().map(|r| r.inverse()).collect(), p),
            };
            self.rias.push((chain, named, index));
        }
        for (chain, sup, axiom) in &self.rias {
            if let [only] = chain[..] {
                for (a, b) in [
                    (only, ObjProp::Named(*sup)),
                    (only.inverse(), ObjProp::Inverse(*sup)),
                ] {
                    self.up.entry(a).or_default().push((b, *axiom));
                    self.down.entry(b).or_default().push((a, *axiom));
                }
            }
        }
        // Non-simple: the superroles of chains and transitive roles, up the hierarchy.
        let mut seeds: Vec<Term> = self
            .rias
            .iter()
            .filter(|(chain, ..)| chain.len() > 1)
            .map(|&(_, sup, _)| sup)
            .collect();
        while let Some(role) = seeds.pop() {
            if self.non_simple.insert(role) {
                for (chain, sup, _) in &self.rias {
                    if chain.len() == 1 && chain[0].named() == role {
                        seeds.push(*sup);
                    }
                }
            }
        }
    }

    /// The role expressions equivalent to `r` (`r` included), each with the role
    /// inclusions that make it a subrole of `r`: those `r` reaches by the single-role
    /// inclusions and that reach `r` back. `R ⊑ S⁻` with `S ⊑ R⁻` (an inverse pair)
    /// makes `S⁻` one of `R`'s. With the role classes made, both searches stay in `r`'s
    /// class: a role on a path from `r` to a member reaches `r` too, so the members and
    /// their first paths are the same.
    fn equivalents(&self, r: ObjProp) -> Vec<(ObjProp, Vec<usize>)> {
        if let Some(known) = self.equivalent.borrow().get(&r) {
            return known.clone();
        }
        let classes = self.role_classes.as_ref();
        let inside = |y: ObjProp| classes.is_none_or(|c| c.of(y) == c.of(r));
        // The role expressions reachable from `from` along `edges`, each with the
        // inclusions on the way (breadth first: one path each).
        let reach = |edges: &HashMap<ObjProp, Vec<(ObjProp, usize)>>| {
            let mut seen: HashMap<ObjProp, Vec<usize>> = HashMap::new();
            seen.insert(r, Vec::new());
            let mut queue = vec![r];
            let mut at = 0;
            while at < queue.len() {
                let x = queue[at];
                at += 1;
                for &(y, axiom) in edges.get(&x).into_iter().flatten() {
                    if !seen.contains_key(&y) && inside(y) {
                        let mut via = seen[&x].clone();
                        via.push(axiom);
                        seen.insert(y, via);
                        queue.push(y);
                    }
                }
            }
            seen
        };
        let above = reach(&self.up);
        let below = reach(&self.down);
        // Equivalent: above and below; a member needs the inclusions that lead it to `r`.
        let mut out: Vec<(ObjProp, Vec<usize>)> = below
            .into_iter()
            .filter(|(x, _)| above.contains_key(x))
            .map(|(x, mut via)| {
                via.sort_unstable();
                via.dedup();
                (x, via)
            })
            .collect();
        out.sort();
        self.equivalent.borrow_mut().insert(r, out.clone());
        out
    }

    /// The automaton of the non-simple role `role` (named), with the automata of the
    /// non-simple roles it builds on spliced in; `None` for an irregular RBox.
    ///
    /// Roles equivalent to `role` (up to inverse: an inverse pair, a cycle of
    /// subproperties) are one role here (Horrocks and Sattler's order is on their
    /// classes): their inclusions are read as `role`'s, and an edge of `role` matches an
    /// edge of each of them. Splicing them into each other was taken for a cycle, an
    /// irregular RBox (ore_ont_15971: `after` inverse of the transitive `before`).
    fn nfa(&self, role: Term, stack: &mut Vec<Term>) -> Option<Nfa> {
        if let Some(known) = self.base_nfas.borrow().get(&role) {
            return known.as_deref().cloned();
        }
        let built = self.nfa_uncached(role, stack).map(|nfa| {
            // Minimal before it is spliced into others: they stay small too.
            if self.exact_provenance {
                nfa
            } else {
                nfa.minimal()
            }
        });
        if built.is_some() || stack.is_empty() {
            self.base_nfas
                .borrow_mut()
                .insert(role, built.clone().map(std::rc::Rc::new));
        }
        built
    }

    fn nfa_uncached(&self, role: Term, stack: &mut Vec<Term>) -> Option<Nfa> {
        if stack.contains(&role) {
            return None;
        }
        let r = ObjProp::Named(role);
        let members = self.equivalents(r);
        let class: Vec<ObjProp> = members.iter().map(|(x, _)| *x).collect();
        let names: Vec<Term> = class.iter().map(|x| x.named()).collect();
        stack.extend(&names);
        // A label as `role` where it is one of `role`'s class.
        let canonical = |x: ObjProp| -> ObjProp {
            if class.contains(&x) {
                r
            } else if class.contains(&x.inverse()) {
                r.inverse()
            } else {
                x
            }
        };
        let mut nfa = Nfa {
            states: 2,
            start: 0,
            end: 1,
            edges: vec![(0, Some(r), 1, Vec::new())],
        };
        // A path for a role inclusion: each of its edges needs `axioms`.
        let path = |nfa: &mut Nfa, from: u32, labels: &[ObjProp], to: u32, axioms: &[usize]| {
            let mut at = from;
            for (i, &label) in labels.iter().enumerate() {
                let next = if i + 1 == labels.len() {
                    to
                } else {
                    nfa.states += 1;
                    nfa.states - 1
                };
                nfa.edges.push((at, Some(label), next, axioms.to_vec()));
                at = next;
            }
            if labels.is_empty() {
                nfa.edges.push((from, None, to, axioms.to_vec()));
            }
        };
        for (chain, sup, axiom) in &self.rias {
            // The inclusions into the class, as inclusions into `role`. `w ⊑ sup` also says
            // `Inv(w) ⊑ sup⁻` (the role language of Kazakov, KR 2008; Horrocks, Kutz and
            // Sattler, KR 2006, Proposition 10): it enters as `w` where `sup` is one of the
            // class, as `Inv(w)` where `sup⁻` is, and as both where both are (`role`
            // symmetric, or its own inverse). Each needs the inclusion and those that make
            // its superrole `role` (the member's own); equal words with other inclusions
            // are two proofs, both kept.
            let needed = |sup: ObjProp| {
                let member = members.iter().find(|(m, _)| *m == sup);
                member.map(|(_, via)| via.clone())
            };
            // A body label read as `role` (or `role⁻`) also needs the inclusions that make
            // `role` (or `role⁻`) a subrole of it: `role`'s own in the label's class.
            let read =
                |labels: Vec<ObjProp>, mut needed: Vec<usize>| -> (Vec<ObjProp>, Vec<usize>) {
                    needed.push(*axiom);
                    for &x in labels.iter().filter(|&&x| canonical(x) != x) {
                        let of = if canonical(x) == r { x } else { x.inverse() };
                        let into = self.equivalents(of).into_iter().find(|(m, _)| *m == r);
                        needed.extend(into.into_iter().flat_map(|(_, via)| via));
                    }
                    needed.sort_unstable();
                    needed.dedup();
                    (labels.into_iter().map(&canonical).collect(), needed)
                };
            let word: Option<(Vec<ObjProp>, Vec<usize>)> =
                needed(ObjProp::Named(*sup)).map(|needed| read(chain.clone(), needed));
            let inverse: Option<(Vec<ObjProp>, Vec<usize>)> = needed(ObjProp::Inverse(*sup))
                .map(|needed| read(chain.iter().rev().map(|&x| x.inverse()).collect(), needed))
                .filter(|w| word.as_ref() != Some(w));
            for (chain, needed) in word.into_iter().chain(inverse) {
                if chain[..] == [r] {
                    // Within the class: its members' edges are `role`'s (below).
                    continue;
                }
                if chain[..] == [r, r] {
                    nfa.edges.push((1, None, 0, needed));
                } else if chain.len() > 1 && chain[0] == r {
                    path(&mut nfa, 1, &chain[1..], 1, &needed);
                } else if chain.len() > 1 && chain[chain.len() - 1] == r {
                    path(&mut nfa, 0, &chain[..chain.len() - 1], 0, &needed);
                } else {
                    path(&mut nfa, 0, &chain, 1, &needed);
                }
            }
        }
        // An edge of `role` (or its inverse) matches each member of the class; the other
        // non-simple roles on the edges have their automata spliced in.
        let edges = std::mem::take(&mut nfa.edges);
        for (a, label, b, axioms) in edges {
            match label {
                Some(s) if s.named() == role => {
                    for (member, via) in &members {
                        let member = if s == r { *member } else { member.inverse() };
                        // The edge needs the inclusions that make the member `role`.
                        let mut needed = axioms.clone();
                        needed.extend(via);
                        needed.sort_unstable();
                        needed.dedup();
                        nfa.edges.push((a, Some(member), b, needed));
                    }
                }
                Some(s) if self.non_simple.contains(&s.named()) => {
                    let inner = self.nfa(s.named(), stack)?;
                    let inner = match s {
                        ObjProp::Named(_) => inner,
                        ObjProp::Inverse(_) => inner.inverse(),
                    };
                    let offset = nfa.states;
                    nfa.states += inner.states;
                    // The spliced automaton stands for the edge: it needs the edge's axioms,
                    // and its own edges theirs too.
                    nfa.edges
                        .push((a, None, inner.start + offset, axioms.clone()));
                    nfa.edges
                        .push((inner.end + offset, None, b, axioms.clone()));
                    for (p, l, q, inner_axioms) in inner.edges {
                        let mut needed = axioms.clone();
                        needed.extend(inner_axioms);
                        nfa.edges.push((p + offset, l, q + offset, needed));
                    }
                }
                _ => nfa.edges.push((a, label, b, axioms)),
            }
        }
        stack.truncate(stack.len() - names.len());
        Some(nfa)
    }

    /// The start state's fresh name of `∀ role. filler` along `role`'s automaton; `None` once
    /// the task is stopped, with nothing built or kept.
    fn automaton(&mut self, role: ObjProp, filler: Item, source: usize) -> Option<u32> {
        if self.stopped.is_some() {
            return None;
        }
        if let Some(&start) = self.automata.get(&(role, filler)) {
            self.take(start);
            return Some(start);
        }
        // The role classes and the irregular roles, each a pass over the whole role hierarchy
        // on the task's poll, made at the first automaton: a stop in either ends it here.
        if self.role_classes.is_none() {
            let made = role_classes(&self.up, self.poll).and_then(|known| {
                let top = self.ontology.builtin.top_object;
                let irregular = irregular_roles(&self.rias, top, &known, self.poll)?;
                Ok((known, irregular))
            });
            match made {
                Ok((known, irregular)) => {
                    self.role_classes = Some(known);
                    self.irregular_roles = Some(irregular);
                }
                Err(stop) => {
                    self.stopped = Some(stop);
                    return None;
                }
            }
        }
        let nfa = match self.nfas.get(&role) {
            Some(known) => known.clone(),
            None => {
                let built = self.nfa(role.named(), &mut Vec::new()).map(|nfa| {
                    let nfa = match role {
                        ObjProp::Named(_) => nfa,
                        ObjProp::Inverse(_) => nfa.inverse(),
                    };
                    // The inverse of a minimal automaton isn't deterministic.
                    let nfa = match role {
                        ObjProp::Inverse(_) if !self.exact_provenance => nfa.minimal(),
                        _ => nfa,
                    };
                    std::rc::Rc::new(self.unimplied(nfa))
                });
                self.nfas.insert(role, built.clone());
                built
            }
        };
        let Some(nfa) = nfa else {
            // A state with no clauses (sound for what it derives); what takes it is left out.
            let q = self.new_fresh(FreshOf::State { role, state: 0 });
            self.automata.insert((role, filler), q);
            self.take(q);
            self.fail(Taker::Name(q), Unsupported::IrregularRoleHierarchy);
            return Some(q);
        };
        let names: Vec<u32> = (0..nfa.states)
            .map(|state| self.new_fresh(FreshOf::State { role, state }))
            .collect();
        let start = names[nfa.start as usize];
        self.automata.insert((role, filler), start);
        self.take(start);
        if self
            .irregular_roles
            .as_ref()
            .is_some_and(|irregular| irregular.contains(&role.named()))
        {
            self.fail(
                Taker::Name(start),
                Unsupported::RoleAutomatonOutsideRegularClass,
            );
        }
        let state = |s: u32| Concept::Fresh(names[s as usize]);
        // A transition needs the universal and the role inclusions of its edge together
        // (justifications through a role hierarchy or chain name them: found by the
        // context core's proof test, 3 October 2026). They are the automaton's: what takes
        // its start state gives them too.
        let outer = std::mem::replace(&mut self.taker, Taker::Name(start));
        // Whether the steps beside the role's own only apply the ontology's role inclusions
        // (`Flags::by_inclusions`). A minimal automaton needn't have the role's own step. The
        // universal property in an inclusion is two steps through the hub, and no axiom gives
        // the edge they stand for.
        let hub = |label: &Option<ObjProp>| label.is_some_and(|l| Some(l.named()) == self.hub);
        let by_inclusions =
            self.exact_provenance && !nfa.edges.iter().any(|(_, label, ..)| hub(label));
        for (a, label, b, axioms) in &nfa.edges {
            let at = match label {
                Some(edge) => self.add_needing(
                    vec![
                        BodyAtom::Concept(state(*a), Var::X),
                        Self::edge(*edge, Var::X, Var::Y(0)),
                    ],
                    vec![HeadAtom::Concept(state(*b), Var::Y(0))],
                    source,
                    axioms.clone(),
                ),
                None => self.add_needing(
                    vec![BodyAtom::Concept(state(*a), Var::X)],
                    vec![HeadAtom::Concept(state(*b), Var::X)],
                    source,
                    axioms.clone(),
                ),
            };
            if by_inclusions
                && (label.is_none() || (*a, *b) != (nfa.start, nfa.end))
                && let Some(clause) = self.out.clauses.get_mut(at)
            {
                clause.flags.by_inclusions = true;
            }
        }
        self.taker = outer;
        // The end state: the filler holds (taken as the automaton, by its start state).
        self.define(
            start,
            Vec::new(),
            vec![Item::NotFresh(names[nfa.end as usize]), filler],
            source,
        );
        Some(start)
    }

    /// The automaton less the transitions another transition between the same states
    /// implies: an edge of a role is an edge of each role the single-role inclusions lead
    /// it to (they are clauses), so a transition on `S` beside one on `R` with `S ⊑ R`
    /// adds nothing (of roles each leading to the other, the least is kept). On a
    /// transitive role with a large hierarchy below it this is most of them (ore_ont_1066:
    /// 4,451 clauses per universal).
    fn unimplied(&self, mut nfa: Nfa) -> Nfa {
        let mut by_states: HashMap<(u32, u32), Vec<ObjProp>> = HashMap::new();
        for (a, label, b, _) in &nfa.edges {
            if let Some(l) = label {
                by_states.entry((*a, *b)).or_default().push(*l);
            }
        }
        let mut above: HashMap<ObjProp, HashSet<ObjProp>> = HashMap::new();
        for labels in by_states.values().filter(|ls| ls.len() > 1) {
            for &r in labels {
                above.entry(r).or_insert_with(|| {
                    let mut seen = HashSet::from([r]);
                    let mut queue = vec![r];
                    while let Some(x) = queue.pop() {
                        for &(y, _) in self.up.get(&x).into_iter().flatten() {
                            if seen.insert(y) {
                                queue.push(y);
                            }
                        }
                    }
                    seen
                });
            }
        }
        let mut implied: HashSet<(u32, u32, ObjProp)> = HashSet::new();
        for (&(a, b), labels) in by_states.iter().filter(|(_, ls)| ls.len() > 1) {
            for &l in labels {
                let covered = labels.iter().any(|&other| {
                    other != l
                        && above[&l].contains(&other)
                        && (!above[&other].contains(&l) || other < l)
                });
                if covered {
                    implied.insert((a, b, l));
                }
            }
        }
        nfa.edges
            .retain(|(a, label, b, _)| label.is_none_or(|l| !implied.contains(&(*a, *b, l))));
        nfa
    }

    fn finish(self) -> NormalisedData<A> {
        let mut out = self.out;
        out.classes = self.classes;
        out.ranges = self.ranges;
        out
    }
}

/// Roles equivalent by the single-role inclusions: the classes of more than one role.
#[derive(Default)]
struct RoleClasses {
    /// Each role of such a class: its least member under `ObjProp`'s order.
    least: HashMap<ObjProp, ObjProp>,
    /// Each such class's members (in no order), by its least.
    members: HashMap<ObjProp, Vec<ObjProp>>,
}

impl RoleClasses {
    /// The least member of `r`'s class: `r` itself where it is alone.
    fn of(&self, r: ObjProp) -> ObjProp {
        self.least.get(&r).copied().unwrap_or(r)
    }
}

/// The strongly connected components of `up`, the single-role inclusions: a role's class
/// is what it reaches and what reaches it back, as [`Normaliser::equivalents`] finds it.
/// Iterative Tarjan as [`irregular_role_nodes`]; each root tried, node, edge, frame
/// returned from, member popped and member named a unit of `poll`'s.
fn role_classes(
    up: &HashMap<ObjProp, Vec<(ObjProp, usize)>>,
    poll: &mut Poll<'_>,
) -> Result<RoleClasses, Stop> {
    let next = |role| up.get(&role).map_or(&[][..], Vec::as_slice);
    let mut active = HashMap::new();
    let mut closed = HashSet::new();
    let mut members = Vec::new();
    let mut classes = RoleClasses::default();
    for &root in up.keys() {
        poll.tick(1)?;
        if closed.contains(&root) {
            continue;
        }
        active.insert(root, closed.len());
        members.push(root);
        let mut calls = vec![(root, next(root).iter(), closed.len())];
        while let Some((role, edges, low)) = calls.last_mut() {
            if let Some(&(child, _)) = edges.next() {
                poll.tick(1)?;
                if let Some(&index) = active.get(&child) {
                    *low = (*low).min(index);
                } else if !closed.contains(&child) {
                    poll.tick(1)?;
                    let index = closed.len() + active.len();
                    active.insert(child, index);
                    members.push(child);
                    calls.push((child, next(child).iter(), index));
                }
                continue;
            }
            let (role, low) = (*role, *low);
            calls.pop();
            poll.tick(1)?;
            if low == active[&role] {
                let (mut class, mut least) = (Vec::new(), role);
                while let Some(p) = members.pop() {
                    poll.tick(1)?;
                    active.remove(&p);
                    closed.insert(p);
                    least = least.min(p);
                    class.push(p);
                    if p == role {
                        break;
                    }
                }
                if class.len() > 1 {
                    for &p in &class {
                        poll.tick(1)?;
                        classes.least.insert(p, least);
                    }
                    classes.members.insert(least, class);
                }
            }
            if let Some((_, _, parent_low)) = calls.last_mut() {
                *parent_low = (*parent_low).min(low);
            }
        }
    }
    Ok(classes)
}

/// Named roles whose automata depend on an impossible HKS Definition 2 order, from the role
/// inclusions `rias` (but those into `top`, the top object property) over the role classes
/// `known`: each inclusion's roles, and each member of their classes, a unit of `poll`'s.
fn irregular_roles(
    rias: &[(Vec<ObjProp>, Term, usize)],
    top: Option<Term>,
    known: &RoleClasses,
    poll: &mut Poll<'_>,
) -> Result<HashSet<Term>, Stop> {
    let node = |p: ObjProp| known.of(p).min(known.of(p.inverse()));
    // Each role of an inclusion, either way round, by its class: the least member.
    let mut mentioned = HashSet::new();
    let mut edges: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    for (chain, upper, _) in rias.iter().filter(|(_, upper, _)| Some(*upper) != top) {
        poll.tick(1 + chain.len())?;
        let upper = ObjProp::Named(*upper);
        for role in chain.iter().copied().chain([upper]) {
            mentioned.extend([known.of(role), known.of(role.inverse())]);
        }
        let root = node(upper);
        let same = |p: ObjProp| known.of(p) == known.of(upper);
        match chain.as_slice() {
            [p] if node(*p) == root => continue,
            [p, q] if same(*p) && same(*q) => continue,
            _ => {}
        }
        let start = usize::from(chain.first().copied().is_some_and(same));
        let end = usize::from(chain.last().copied().is_some_and(same));
        let down = edges.entry(root).or_default();
        if start + end == 2 {
            down.push(root);
        } else {
            down.extend(chain[start..chain.len() - end].iter().copied().map(node));
        }
    }
    let irregular = irregular_role_nodes(&edges);
    let mut out = HashSet::new();
    for least in mentioned {
        let members = known
            .members
            .get(&least)
            .map_or(std::slice::from_ref(&least), Vec::as_slice);
        // A chunk at a time, so a large class is polled within it, not once for all of it.
        for part in members.chunks(nrese_exec::POLL_UNITS as usize) {
            poll.tick(part.len())?;
            let named = part.iter().filter(|&&p| irregular.contains(&node(p)));
            out.extend(named.map(|p| p.named()));
        }
    }
    Ok(out)
}

/// Iterative Tarjan: a component is irregular if cyclic or if it reaches one already closed.
fn irregular_role_nodes(edges: &HashMap<ObjProp, Vec<ObjProp>>) -> HashSet<ObjProp> {
    let down = |role| edges.get(&role).map_or(&[][..], Vec::as_slice);
    let mut active = HashMap::new();
    let mut closed = HashMap::new();
    let mut members = Vec::new();
    for &root in edges.keys() {
        if closed.contains_key(&root) {
            continue;
        }
        active.insert(root, closed.len());
        members.push(root);
        let mut calls = vec![(root, down(root).iter(), closed.len())];
        while let Some((role, children, low)) = calls.last_mut() {
            if let Some(&child) = children.next() {
                if let Some(&index) = active.get(&child) {
                    *low = (*low).min(index);
                } else if !closed.contains_key(&child) {
                    let index = closed.len() + active.len();
                    active.insert(child, index);
                    members.push(child);
                    calls.push((child, down(child).iter(), index));
                }
                continue;
            }
            let (role, low) = (*role, *low);
            calls.pop();
            if low == active[&role] {
                let bad = members.last() != Some(&role)
                    || down(role)
                        .iter()
                        .any(|p| *p == role || closed.get(p) == Some(&true));
                while let Some(p) = members.pop() {
                    active.remove(&p);
                    closed.insert(p, bad);
                    if p == role {
                        break;
                    }
                }
            }
            if let Some((_, _, parent_low)) = calls.last_mut() {
                *parent_low = (*parent_low).min(low);
            }
        }
    }
    closed
        .into_iter()
        .filter_map(|(p, bad)| bad.then_some(p))
        .collect()
}

/// The axioms that take the shared name `name`, directly or through the definitions of
/// the names that take it (sorted), each taker a unit of `poll`'s: a name many axioms take
/// has as many. A name in `walked` adds its axioms there, a unit each, and isn't walked
/// again: what it reaches, `name` reaches too.
fn taking_axioms(
    takers: &HashMap<u32, Vec<Taker>>,
    name: u32,
    walked: &HashMap<u32, Vec<usize>>,
    poll: &mut Poll<'_>,
) -> Result<Vec<usize>, Stop> {
    let mut seen = HashSet::from([name]);
    let mut todo = vec![name];
    let mut out = Vec::new();
    while let Some(at) = todo.pop() {
        for &taker in takers.get(&at).into_iter().flatten() {
            poll.tick(1)?;
            match taker {
                Taker::Axiom(index) => out.push(index),
                Taker::Name(other) if !seen.insert(other) => {}
                Taker::Name(other) => match walked.get(&other) {
                    Some(axioms) => {
                        poll.tick(axioms.len())?;
                        out.extend_from_slice(axioms);
                    }
                    None => todo.push(other),
                },
            }
        }
    }
    poll.canonical(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{HashMap, HashSet, ObjProp, irregular_role_nodes, variables};

    /// The strict order in HKS Definition 2 cannot contain both R ≺ S and S ≺ R,
    /// so neither role is regular, even if the automaton builder succeeds.
    #[test]
    fn a_two_role_order_cycle_makes_both_automata_irregular() {
        let (r, s) = (ObjProp::Named(1), ObjProp::Named(2));
        let constraints = HashMap::from([(r, vec![s]), (s, vec![r])]);
        assert_eq!(irregular_role_nodes(&constraints), HashSet::from([r, s]));
    }

    /// Guard (review A-1203): variables are numbered up to a `u16`'s last number, never past
    /// it. A key's 65,535 shared targets after `y` fit, 65,536 don't; 65,536 values fit,
    /// 65,537 don't; after the last number nothing does.
    #[test]
    fn variables_end_at_the_last_number_of_a_u16() {
        let targets = variables(&mut 1, 65_535).expect("fits");
        assert_eq!((targets[0], targets[targets.len() - 1]), (1, u16::MAX));
        assert_eq!(variables(&mut 1, 65_536), None);
        assert_eq!(variables(&mut 0, 65_536).map(|v| v.len()), Some(65_536));
        assert_eq!(variables(&mut 0, 65_537), None);
        assert_eq!(variables(&mut 65_536, 1), None);
    }

    /// Spec (`taking_axioms`: each taker it follows a unit of the poll's): a chain of
    /// 100,000 shared names, each taken by the next and the last by an axiom, is some 24
    /// polls, and a stop at the 12th ends the walk inside the chain, with no poll after it.
    #[test]
    fn a_stop_inside_a_chain_of_shared_names_ends_their_walk_there() {
        const NAMES: u32 = 100_000;
        let mut takers: HashMap<u32, Vec<super::Taker>> = (0..NAMES)
            .map(|name| (name, vec![super::Taker::Name(name + 1)]))
            .collect();
        takers.insert(NAMES, vec![super::Taker::Axiom(7)]);
        let polls = std::cell::Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() >= 12
        };
        let answer = crate::Poll::new(&stop)
            .and_then(|mut poll| super::taking_axioms(&takers, 0, &HashMap::new(), &mut poll));
        assert_eq!(answer, Err(nrese_exec::Stop::Cancelled));
        assert_eq!(polls.get(), 12, "no poll after the stop");
    }

    /// Spec (`role_classes`: a role's class is what it reaches along the single-role
    /// inclusions and what reaches it back, named by its least member): R ⊑ S⁻ and S⁻ ⊑ R
    /// make one class, as do T ⊑ U and U ⊑ T; S⁻ ⊑ T joins nothing, and V ⊑ R leaves V alone.
    /// A class's members are a set: their order is the pass's own.
    #[test]
    fn role_classes_are_the_cycles_of_the_inclusions_named_by_their_least() {
        let [r, t, u, v] = [1, 3, 4, 5].map(ObjProp::Named);
        let s = ObjProp::Inverse(2);
        let up = HashMap::from([
            (r, vec![(s, 0)]),
            (s, vec![(r, 1), (t, 2)]),
            (t, vec![(u, 3)]),
            (u, vec![(t, 4)]),
            (v, vec![(r, 5)]),
        ]);
        let classes = super::role_classes(&up, &mut crate::Poll::unstopped()).expect("unstopped");
        let (rs, tu) = (r.min(s), t.min(u));
        assert_eq!([r, s, t, u, v].map(|p| classes.of(p)), [rs, rs, tu, tu, v]);
        let members = |least| {
            classes.members[&least]
                .iter()
                .copied()
                .collect::<HashSet<_>>()
        };
        assert_eq!(members(rs), HashSet::from([r, s]));
        assert_eq!(members(tu), HashSet::from([t, u]));
    }

    /// Spec (`role_classes`: each root tried, node, edge, frame returned from, member popped
    /// and member named a unit of the poll's): one cycle of 100,000 roles is six units a
    /// role, some 146 polls. A stop at the 130th, past the some 122 that any five of the six
    /// reach, ends the pass there, with no poll after it.
    #[test]
    fn a_stop_inside_a_long_role_cycle_ends_the_role_classes_there() {
        const ROLES: u64 = 100_000;
        let up: HashMap<ObjProp, Vec<(ObjProp, usize)>> = (0..ROLES)
            .map(|p| {
                (
                    ObjProp::Named(p),
                    vec![(ObjProp::Named((p + 1) % ROLES), 0)],
                )
            })
            .collect();
        let polls = std::cell::Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() >= 130
        };
        let answer =
            crate::Poll::new(&stop).and_then(|mut poll| super::role_classes(&up, &mut poll));
        assert!(matches!(answer, Err(nrese_exec::Stop::Cancelled)));
        assert_eq!(polls.get(), 130, "no poll after the stop");
    }

    /// Spec (`automaton`: a stop in the passes made at the first automaton ends it at once,
    /// with nothing built or kept): on a transitive R with S ⊑ R and T ⊑ S, a stop at the
    /// role classes' first poll gives no start state and keeps the stop, which the
    /// normalisation returns; no automaton, role class or irregular role set is made.
    #[test]
    fn a_stop_in_the_role_classes_ends_the_first_automaton_with_nothing_kept() {
        use crate::model::{Axiom, Characteristic, ClassExpr};
        let [r, s, t] = [1, 2, 3].map(ObjProp::Named);
        let ontology = crate::mapping::OntologyData::<()> {
            axioms: vec![
                Axiom::SubObjectPropertyOf(vec![s], r),
                Axiom::SubObjectPropertyOf(vec![t], s),
                Axiom::ObjectCharacteristic(Characteristic::Transitive, r),
            ],
            sources: vec![Vec::new(); 3],
            ..Default::default()
        };
        let mut setup = crate::Poll::unstopped();
        let mentions = crate::properties::Mentions::of(&ontology, &mut setup).expect("unstopped");
        let copies = (
            ontology
                .classes
                .cloned_within(&mut setup)
                .expect("unstopped"),
            ontology
                .ranges
                .cloned_within(&mut setup)
                .expect("unstopped"),
        );
        let armed = std::cell::Cell::new(false);
        let stop = || armed.get();
        let mut poll = crate::Poll::new(&stop).expect("not armed yet");
        let mut n = super::Normaliser::new(&ontology, &[], &mut poll, mentions, copies);
        let filler = super::Item::Expr(n.e(ClassExpr::Class(9)));
        // The next unit polls: a tick past the allowance polls (unarmed) and starts a new
        // one, all of which but a unit is then spent.
        n.poll.tick(usize::MAX).expect("not armed yet");
        n.poll
            .tick(nrese_exec::POLL_UNITS as usize - 1)
            .expect("within the allowance");
        armed.set(true);
        assert_eq!(n.automaton(r, filler, 0), None);
        assert_eq!(n.stopped, Some(nrese_exec::Stop::Cancelled));
        assert!(n.automata.is_empty(), "no automaton kept");
        assert!(n.nfas.is_empty(), "no automaton built");
        assert!(n.role_classes.is_none() && n.irregular_roles.is_none());
    }

    /// Spec (`irregular_roles`: each inclusion's roles and each class member read a unit of
    /// the poll's, a class's members a chunk at a time): a ring of 100,000 single-role
    /// inclusions, both ways round, is some 49 polls over its inclusions, then two classes of
    /// 100,000 members, some 49 more. A stop at the 70th lands inside the members and ends
    /// the pass there, with no poll after it; counted a class at a time, the pass would end
    /// after some 51 polls.
    #[test]
    fn a_stop_inside_a_large_role_class_ends_the_irregular_roles_there() {
        const ROLES: u64 = 100_000;
        let next = |p: u64| (p + 1) % ROLES;
        let rias: Vec<(Vec<ObjProp>, u64, usize)> = (0..ROLES)
            .map(|p| (vec![ObjProp::Named(p)], next(p), p as usize))
            .collect();
        let up: HashMap<ObjProp, Vec<(ObjProp, usize)>> = (0..ROLES)
            .flat_map(|p| {
                [
                    (ObjProp::Named(p), vec![(ObjProp::Named(next(p)), 0)]),
                    (ObjProp::Inverse(p), vec![(ObjProp::Inverse(next(p)), 0)]),
                ]
            })
            .collect();
        let known = super::role_classes(&up, &mut crate::Poll::unstopped()).expect("unstopped");
        let polls = std::cell::Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() >= 70
        };
        let answer = crate::Poll::new(&stop)
            .and_then(|mut poll| super::irregular_roles(&rias, None, &known, &mut poll));
        assert!(matches!(answer, Err(nrese_exec::Stop::Cancelled)));
        assert_eq!(polls.get(), 70, "no poll after the stop");
    }

    /// Spec (`fail`: once the task is stopped nothing is recorded): a failure given to a
    /// shared name and to an axiom after the stop leaves no cause on the name and no axiom
    /// left out.
    #[test]
    fn a_failure_after_the_stop_records_nothing() {
        let ontology = crate::mapping::OntologyData::<()>::default();
        let mut setup = crate::Poll::unstopped();
        let mentions = crate::properties::Mentions::of(&ontology, &mut setup).expect("unstopped");
        let copies = (
            ontology
                .classes
                .cloned_within(&mut setup)
                .expect("unstopped"),
            ontology
                .ranges
                .cloned_within(&mut setup)
                .expect("unstopped"),
        );
        let mut poll = crate::Poll::unstopped();
        let mut n = super::Normaliser::new(&ontology, &[], &mut poll, mentions, copies);
        n.stopped = Some(nrese_exec::Stop::Cancelled);
        n.fail(super::Taker::Name(3), super::Unsupported::UncountedNegation);
        n.fail(
            super::Taker::Axiom(0),
            super::Unsupported::UncountedNegation,
        );
        assert!(n.failed.is_empty(), "no cause kept for the name");
        assert!(n.out.unsupported.is_empty(), "no axiom left out");
    }
}
