//! A query printed as standard SPARQL 1.1 that answers on a store without reasoning as
//! NRESE answers it with reasoning (docs/design/ql-rewriting.md §8; benches/PROTOCOL.md,
//! "stores without reasoning, by rewriting").
//!
//! What the printed query does that the closure and the QL rewriting did:
//! - the tree witnesses of the QL rewriting, as NRESE runs them;
//! - every class atom expanded by the QL part of the schema (subclasses, equivalences,
//!   domains and ranges, existentials), and by RL rules whose left side is complex
//!   (intersections, qualified existentials, `hasValue`, enumerations, unions), unfolded
//!   into conjunctive branches;
//! - every property atom expanded into a path over its sub-properties and inverses, with
//!   `+` for transitive properties and `/` for property chains.
//!
//! Each expanded atom is a `SELECT DISTINCT` of its own, so the printed query counts rows
//! as a match over the closure does. What it can't write exactly it reports, never
//! approximates: equality (`owl:sameAs` in the data, functional and inverse functional
//! properties, keys, maximum cardinalities), `allValuesFrom`, `hasValue` and `hasSelf` on
//! the right of an axiom, recursion beyond transitivity, variable predicates and classes,
//! the schema vocabulary itself, and whatever the QL rewriting reports `sound-only` for.
//! Where several axioms each give a reason for one choice (the equality that makes every
//! query inexpressible, or the reason kept for one class or one property), the reason given
//! is the least of them by its text, the same in every load order.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use nrese_engine::{GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_owl::ql::{Basic, Closure, Limits, Role, Tbox};
use nrese_owl::{Axiom, Characteristic, ClassExpr, DataRange, ExprId, ObjProp, Ontology};
use nrese_rdf::{NamedNode, Term, Variable};
use nrese_sparql_syntax::Query;
use nrese_sparql_syntax::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression,
    PropertyPathExpression as PathExpr,
};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{GroundTerm, NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::NodeMut;

use super::{OWL, RDF, RDFS, iri, read_schema, schema_statements};
use crate::results::QueryEvaluationError;
use crate::view::ReadView;

/// How a printed query writes what reasoning adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintForm {
    /// Property paths: `rdf:type/(rdfs:subClassOf|owl:equivalentClass|^owl:equivalentClass)*`
    /// over the schema's own statements (the target store holds them), enumerated classes
    /// the path doesn't reach, alternatives of sub-properties and inverses, `+` for
    /// transitive properties, `/` for chains. The headline form.
    Paths,
    /// Enumerated `VALUES` of the classes and properties of NRESE's computed hierarchy;
    /// paths only where a closure needs them (transitivity, chains).
    Values,
}

impl PrintForm {
    pub fn name(self) -> &'static str {
        match self {
            Self::Paths => "paths",
            Self::Values => "values",
        }
    }

    /// The form named `name` (`paths`, `values`).
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Paths, Self::Values]
            .into_iter()
            .find(|f| f.name() == name)
    }
}

/// A printed query, or why it can't be printed exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Printed<C = crate::Completeness> {
    /// The query, answering exactly as NRESE does, with NRESE's completeness for it: where
    /// NRESE's answers are `sound-only` (an axiom beyond QL meets anonymous individuals),
    /// the printed query's are the same answers, and so `sound-only` too.
    Query {
        text: String,
        completeness: C,
    },
    NotExpressible(Vec<String>),
}

/// `query` printed in `form` for a store without reasoning that holds what `view` holds
/// (its schema statements included), answering as NRESE does under `owl2-rl` with the QL
/// rewriting on.
pub fn print<V: ReadView>(
    view: &V,
    query: &Query,
    form: PrintForm,
) -> Result<Printed, QueryEvaluationError> {
    let snapshot = view.evaluation_snapshot()?;
    let snapshot: &Snapshot = &snapshot;
    let statements = schema_statements(snapshot);
    let closure = Closure { lists: true };
    let ontology = read_schema(snapshot, &statements, closure);
    let thing = iri(snapshot, OWL, "Thing").map(TermId::raw);
    let tbox = Tbox::compile(&ontology, closure, thing);
    let name = |t: u64| super::name(snapshot, t);
    let rules = Rules::of(&ontology, &name);
    let mut reasons: Vec<String> = Vec::new();
    if let Some(same_as) = iri(snapshot, OWL, "sameAs") {
        let pattern = QuadPattern {
            subject: None,
            predicate: Some(same_as),
            object: None,
            graph: GraphSelector::Any,
        };
        if snapshot.exists_in(ReadModel::Asserted, &pattern) {
            reasons.push("owl:sameAs between individuals: equality isn't expressible".to_owned());
        }
    }
    reasons.extend(rules.global.iter().cloned());

    let (pattern, needed, set) = match query {
        Query::Select { pattern, .. } => (pattern, None, false),
        Query::Ask { pattern, .. } => (pattern, Some(Vec::new()), true),
        Query::Construct {
            pattern, template, ..
        } => {
            let mut vars = Vec::new();
            GraphPattern::Bgp {
                patterns: template.clone(),
            }
            .on_in_scope_variable(|v| vars.push(v.clone()));
            (pattern, Some(vars), true)
        }
        Query::Describe { pattern, .. } => (pattern, None, true),
    };
    if crate::native::search::may_hold(pattern) {
        reasons.push("a text search, which standard SPARQL 1.1 doesn't have".to_owned());
    }
    let reserved = needed.clone().unwrap_or_default();
    let (gathered, joined) = crate::native::ql::gathered(pattern, needed.as_deref(), None).unzip();
    let joined = joined.unwrap_or_default();
    let set = set
        && !matches!(query, Query::Construct { template, .. }
            if !crate::native::ql::counts_none(template, joined));
    let pattern = gathered.as_ref().unwrap_or(pattern);
    let (rewritten, report) =
        // Without the data check: the printed query holds for any data.
        crate::native::ql::rewrite_query(
            pattern,
            &tbox,
            snapshot,
            (&Limits::default(), joined),
            needed,
            set,
            None,
            None,
            None,
        );
    // NRESE's own status goes with the printed query: the same answers, so the same
    // completeness. What only the printer can't write is below.

    let mut printer = Printer {
        tbox: &tbox,
        ontology: &ontology,
        rules: &rules,
        snapshot,
        form,
        paths: SubclassPaths::of(&statements, snapshot),
        fresh: 0,
        reasons: Vec::new(),
        expanded: 0,
        marked: false,
    };
    let printed = printer.pattern(&rewritten);
    reasons.extend(printer.reasons);
    let mut seen = HashSet::new();
    reasons.retain(|r| seen.insert(r.clone()));
    if !reasons.is_empty() {
        return Ok(Printed::NotExpressible(reasons));
    }
    // A mark is refused where the writer writes it, before its made names are renamed
    // (which renames the mark too); what the writer leaves out isn't refused for it.
    if printer.marked && writes_a_mark(query, &printed) {
        return Ok(Printed::NotExpressible(vec![nested_past_the_limit()]));
    }
    // The rewriting's own variables are made names no text holds: written as names the
    // whole query doesn't use, including variables present only in its template.
    let (printed, _) = nrese_sparql_syntax::internal::printable_avoiding(printed, reserved);
    let text = with_pattern(query, printed).to_string();
    // Read back as the parser reads it: whether the text is within the parser's nesting
    // limit is the parser's to say, on the text it reads. The expansion only stops what is
    // past it on its own ([`LIMIT`]).
    #[allow(clippy::disallowed_methods)] // the printer's own text, at the default settings
    let parser = nrese_sparql_syntax::SparqlParser::new();
    if let Err(error) = parser.parse_query(&text) {
        return Ok(Printed::NotExpressible(vec![format!(
            "the printed query isn't read back by SPARQL parsers at their default settings: {error}"
        )]));
    }
    Ok(Printed::Query {
        text,
        completeness: report.completeness,
    })
}

/// Whether the writer writes a mark ([`past_the_limit`]) of `pattern` in `query`'s text. It
/// leaves out what nothing reads (an aggregate, say), so the mark is looked for as a term, not
/// as text: the query is written again with each mark the printer put in a triple renamed,
/// and the two texts differ only where a mark is written. A string that spells the mark is
/// a value, the same in both.
fn writes_a_mark(query: &Query, pattern: &GraphPattern) -> bool {
    let mark = past_the_limit();
    let renamed = NamedNode::new_unchecked(" ql-print past-the-limit, renamed");
    let mut other = pattern.clone();
    let mut pending = vec![NodeMut::Pattern(&mut other)];
    while let Some(node) = pending.pop() {
        match node {
            NodeMut::Pattern(p) => {
                if let GraphPattern::Bgp { patterns } = &mut *p {
                    for t in patterns {
                        if matches!(&t.predicate, NamedNodePattern::NamedNode(n) if *n == mark) {
                            t.predicate = renamed.clone().into();
                        }
                        if matches!(&t.object, TermPattern::NamedNode(n) if *n == mark) {
                            t.object = renamed.clone().into();
                        }
                    }
                }
                pending.extend(p.children_mut());
            }
            NodeMut::Expression(e) => pending.extend(e.children_mut()),
        }
    }
    with_pattern(query, pattern.clone()).to_string() != with_pattern(query, other).to_string()
}

/// `query` with `pattern` in place of its own.
fn with_pattern(query: &Query, pattern: GraphPattern) -> Query {
    match query.clone() {
        Query::Select {
            dataset, base_iri, ..
        } => Query::Select {
            dataset,
            pattern,
            base_iri,
        },
        Query::Ask {
            dataset, base_iri, ..
        } => Query::Ask {
            dataset,
            pattern,
            base_iri,
        },
        Query::Construct {
            template,
            dataset,
            base_iri,
            ..
        } => Query::Construct {
            template,
            dataset,
            pattern,
            base_iri,
        },
        Query::Describe {
            dataset, base_iri, ..
        } => Query::Describe {
            dataset,
            pattern,
            base_iri,
        },
    }
}

/// What the RL closure derives beyond the QL part, as the printer reads it.
#[derive(Default)]
struct Rules {
    /// Per class, left sides of axioms beyond QL whose instances are its instances.
    bodies: HashMap<u64, Vec<ExprId>>,
    /// Classes and properties an axiom the printer can't write concludes, and why.
    blocked_classes: HashMap<u64, String>,
    blocked_roles: HashMap<u64, String>,
    /// What makes every query inexpressible (equality).
    global: Option<String>,
    transitive: HashSet<u64>,
    /// `links ⊑ sup`, two or more links.
    chains: Vec<(Vec<ObjProp>, ObjProp)>,
    /// Per property, the chains whose `sup` is it or its inverse, in their order.
    chains_of: HashMap<u64, Vec<usize>>,
}

impl Rules {
    fn of(o: &Ontology, name: &dyn Fn(u64) -> String) -> Self {
        let mut r = Self::default();
        let equality =
            |what: String| format!("{what}: equality between individuals isn't expressible");
        for axiom in &o.axioms {
            match axiom {
                Axiom::SubClassOf(l, rt) => r.conclude(o, Some(*l), *rt, name),
                Axiom::EquivalentClasses(classes) => {
                    for &a in classes {
                        for &b in classes {
                            if a != b {
                                r.conclude(o, Some(a), b, name);
                            }
                        }
                    }
                }
                // Each part is in the class: on `⊤` or `⊥`, nothing derived, as on the right
                // of any axiom.
                Axiom::DisjointUnion(class, parts) => {
                    for &part in parts {
                        r.conclude(o, Some(part), *class, name);
                    }
                }
                Axiom::ObjectPropertyDomain(_, c)
                | Axiom::ObjectPropertyRange(_, c)
                | Axiom::DataPropertyDomain(_, c) => r.conclude(o, None, *c, name),
                Axiom::ClassAssertion(c, _) if !matches!(o.class(*c), ClassExpr::Class(_)) => {
                    let mut classes = Vec::new();
                    named_classes(o, *c, &mut classes);
                    for class in classes {
                        keep_least_of(
                            &mut r.blocked_classes,
                            class,
                            format!(
                                "an individual is asserted to be in a class expression over {}",
                                name(class)
                            ),
                        );
                    }
                    r.conclude(o, None, *c, name);
                }
                Axiom::SubObjectPropertyOf(chain, sup) if chain.len() > 1 => {
                    let of = r.chains_of.entry(sup.named()).or_default();
                    of.push(r.chains.len());
                    r.chains.push((chain.clone(), *sup));
                }
                Axiom::ObjectCharacteristic(Characteristic::Transitive, p) => {
                    r.transitive.insert(p.named());
                }
                Axiom::ObjectCharacteristic(
                    Characteristic::Functional | Characteristic::InverseFunctional,
                    p,
                ) => {
                    keep_least(
                        &mut r.global,
                        equality(format!("{} is functional", name(p.named()))),
                    );
                }
                Axiom::FunctionalDataProperty(p) => {
                    keep_least(
                        &mut r.global,
                        equality(format!("{} is functional", name(*p))),
                    );
                }
                Axiom::HasKey(..) => keep_least(&mut r.global, equality("a key".to_owned())),
                Axiom::SameIndividual(..) => {
                    keep_least(&mut r.global, equality("owl:sameAs".to_owned()));
                }
                Axiom::ObjectCharacteristic(Characteristic::Reflexive, p) => {
                    keep_least_of(
                        &mut r.blocked_roles,
                        p.named(),
                        format!("{} is reflexive", name(p.named())),
                    );
                }
                _ => {}
            }
        }
        r
    }

    /// `left ⊑ right` (`left` `None`: a left side the QL part reads).
    fn conclude(
        &mut self,
        o: &Ontology,
        left: Option<ExprId>,
        right: ExprId,
        name: &dyn Fn(u64) -> String,
    ) {
        let body = left.filter(|&l| !ql_left(o, l));
        self.right(o, body, right, name);
    }

    /// `body ⊑ e`: the parts of intersections are read in a loop, in order, however deep
    /// they nest.
    fn right(
        &mut self,
        o: &Ontology,
        body: Option<ExprId>,
        e: ExprId,
        name: &dyn Fn(u64) -> String,
    ) {
        let mut pending = vec![e];
        while let Some(e) = pending.pop() {
            self.right_part(o, body, e, name, &mut pending);
        }
    }

    /// One part of [`Self::right`]; an intersection's parts go on `pending`, the first last.
    fn right_part(
        &mut self,
        o: &Ontology,
        body: Option<ExprId>,
        e: ExprId,
        name: &dyn Fn(u64) -> String,
        pending: &mut Vec<ExprId>,
    ) {
        match o.class(e) {
            ClassExpr::Class(d) => {
                if let Some(b) = body {
                    self.bodies.entry(*d).or_default().push(b);
                }
            }
            ClassExpr::And(parts) => pending.extend(parts.iter().rev().copied()),
            ClassExpr::Exact(_, p, _) | ClassExpr::Max(_, p, _) => {
                let what = format!("a maximum cardinality on {}", name(p.named()));
                keep_least(
                    &mut self.global,
                    format!("{what}: equality between individuals isn't expressible"),
                );
            }
            ClassExpr::DataExact(_, p, _) | ClassExpr::DataMax(_, p, _) => {
                let what = format!("a maximum cardinality on {}", name(*p));
                keep_least(
                    &mut self.global,
                    format!("{what}: equality between individuals isn't expressible"),
                );
            }
            ClassExpr::All(p, f) => {
                let mut classes = Vec::new();
                named_classes(o, *f, &mut classes);
                for d in classes {
                    keep_least_of(
                        &mut self.blocked_classes,
                        d,
                        format!(
                            "an allValuesFrom on {} concludes {}",
                            name(p.named()),
                            name(d)
                        ),
                    );
                }
            }
            ClassExpr::DataAll(..) => {}
            ClassExpr::HasValue(p, _) | ClassExpr::HasSelf(p) => {
                keep_least_of(
                    &mut self.blocked_roles,
                    p.named(),
                    format!(
                        "a hasValue or hasSelf on {} on the right of an axiom",
                        name(p.named())
                    ),
                );
            }
            ClassExpr::DataHasValue(p, _) => {
                keep_least_of(
                    &mut self.blocked_roles,
                    *p,
                    format!("a hasValue on {} on the right of an axiom", name(*p)),
                );
            }
            // Existentials make anonymous individuals (the QL rewriting's); unions,
            // complements and enumerations on the right have no RL rule, so NRESE derives
            // nothing from them either.
            _ => {}
        }
    }
}

/// `text` kept in `slot` where it is less than the text there: of several reasons for one
/// choice, the least by its text, whichever order the axioms are read in.
fn keep_least(slot: &mut Option<String>, text: String) {
    if slot.as_ref().is_none_or(|kept| text < *kept) {
        *slot = Some(text);
    }
}

/// [`keep_least`] for the reason kept at `key` of `reasons`.
fn keep_least_of(reasons: &mut HashMap<u64, String>, key: u64, text: String) {
    let kept = reasons.entry(key).or_insert_with(|| text.clone());
    if text < *kept {
        *kept = text;
    }
}

/// Whether the QL part reads a left side as it is (a class, `∃P`, `∃P.⊤`, a union of them).
/// Unions of unions are followed in a loop, however deep they nest.
fn ql_left(o: &Ontology, e: ExprId) -> bool {
    let mut pending = vec![e];
    while let Some(e) = pending.pop() {
        let read = match o.class(e) {
            ClassExpr::Class(_) | ClassExpr::Thing => true,
            ClassExpr::Some(_, f) | ClassExpr::Min(1, _, f) => {
                matches!(o.class(*f), ClassExpr::Thing)
            }
            ClassExpr::DataSome(_, range) => matches!(o.range(*range), DataRange::Literal),
            ClassExpr::Or(parts) => {
                pending.extend(parts.iter().copied());
                true
            }
            _ => false,
        };
        if !read {
            return false;
        }
    }
    true
}

/// The named classes of an expression, in the order they are written, found in a loop
/// however deep the expression nests.
fn named_classes(o: &Ontology, e: ExprId, out: &mut Vec<u64>) {
    let mut pending = vec![e];
    while let Some(e) = pending.pop() {
        match o.class(e) {
            ClassExpr::Class(c) => out.push(*c),
            ClassExpr::And(parts) | ClassExpr::Or(parts) => {
                pending.extend(parts.iter().rev().copied());
            }
            ClassExpr::Not(inner) => pending.push(*inner),
            ClassExpr::Some(_, f)
            | ClassExpr::All(_, f)
            | ClassExpr::Min(_, _, f)
            | ClassExpr::Max(_, _, f)
            | ClassExpr::Exact(_, _, f) => pending.push(*f),
            _ => {}
        }
    }
}

/// Which terms reach a class along `rdfs:subClassOf`, `owl:equivalentClass` (either way)
/// and from an intersection to its members, in the schema's own statements: what
/// `rdf:type/(…)*` finds on a store that holds them (each step a subsumption the closure
/// draws too).
struct SubclassPaths {
    /// Per term, the terms one step below it.
    below: HashMap<u64, Vec<u64>>,
}

impl SubclassPaths {
    fn of(statements: &[nrese_owl::Statement], snapshot: &Snapshot) -> Self {
        let id = |namespace: &str, local: &str| iri(snapshot, namespace, local).map(TermId::raw);
        let (sub, equivalent, intersection) = (
            id(RDFS, "subClassOf"),
            id(OWL, "equivalentClass"),
            id(OWL, "intersectionOf"),
        );
        let (first, rest) = (id(RDF, "first"), id(RDF, "rest"));
        let mut cells: HashMap<u64, (Option<u64>, Option<u64>)> = HashMap::new();
        for s in statements {
            let [a, p, b] = s.triple;
            if Some(p) == first {
                cells.entry(a).or_default().0 = Some(b);
            } else if Some(p) == rest {
                cells.entry(a).or_default().1 = Some(b);
            }
        }
        let mut below: HashMap<u64, Vec<u64>> = HashMap::new();
        for s in statements {
            let [a, p, b] = s.triple;
            if Some(p) == sub {
                below.entry(b).or_default().push(a);
            } else if Some(p) == equivalent {
                below.entry(b).or_default().push(a);
                below.entry(a).or_default().push(b);
            } else if Some(p) == intersection {
                let mut seen = HashSet::new();
                let mut cell = Some(b);
                while let Some(c) = cell.filter(|&c| seen.insert(c)) {
                    let Some(&(member, next)) = cells.get(&c) else {
                        break;
                    };
                    if let Some(m) = member {
                        below.entry(m).or_default().push(a);
                    }
                    cell = next;
                }
            }
        }
        Self { below }
    }

    /// The terms with a path to `class`, `class` included.
    fn reaching(&self, class: u64) -> HashSet<u64> {
        let mut seen = HashSet::from([class]);
        let mut queue = VecDeque::from([class]);
        while let Some(t) = queue.pop_front() {
            for &u in self.below.get(&t).into_iter().flatten() {
                if seen.insert(u) {
                    queue.push_back(u);
                }
            }
        }
        seen
    }
}

struct Printer<'a> {
    tbox: &'a Tbox,
    ontology: &'a Ontology,
    rules: &'a Rules,
    snapshot: &'a Snapshot,
    form: PrintForm,
    paths: SubclassPaths,
    fresh: usize,
    reasons: Vec<String>,
    /// Class memberships expanded so far: what bounds the printed query's size, which RL
    /// rules unfolded into each other can make exponential.
    expanded: usize,
    /// Whether a mark ([`past_the_limit`]) stands in the printed pattern.
    marked: bool,
}

/// Class memberships one printed query may expand ([`Printer::expanded`]); past them it
/// isn't printed (said why).
const EXPANSIONS: usize = 100_000;

/// How deep SPARQL parsers nest a query by default. A pattern the expansion would build
/// that the parser reads deeper than that on its own ([`Read`]) is past it in any query it
/// is part of: it isn't built, a mark stands in its place ([`Built::Over`]), and the query
/// isn't printed (said why) if a mark is left in it once the expansion has dropped what
/// can't hold, as the closure does, and the writer writes it ([`past_the_limit`]). Whether
/// the whole printed query is within it, the parser says when it reads the text back
/// ([`print`]).
const LIMIT: usize = nrese_sparql_syntax::DEFAULT_MAX_NESTING;

/// The mark left in the printed pattern where an atom's expansion is past the limit, as the
/// predicate and object of a triple on the atom's subject. A made constant
/// ([`nrese_sparql_syntax::internal`]): its text begins with a space, so it is written as
/// an IRI the grammar can't spell (`IRIREF` holds no space) and no query names it as a term
/// (a string may still spell its text). The writer leaves out what nothing reads (an
/// aggregate, say): the printed query is refused for its nesting where the writer writes the
/// mark as a term ([`writes_a_mark`]), and only there. In a property path it stands where the
/// path is past the limit inside brackets the parser stops at ([`Printer::role_alternatives`]).
fn past_the_limit() -> NamedNode {
    NamedNode::new_unchecked(" ql-print past-the-limit")
}

/// Why a query whose printed text holds [`past_the_limit`] isn't printed.
fn nested_past_the_limit() -> String {
    format!(
        "the printed query would nest deeper than SPARQL parsers read by default ({LIMIT} levels)"
    )
}

/// The class memberships being expanded, each class at its term (a branch through one of
/// them); a class is expanded at one term at a time, or it is defined through itself.
type Active = HashMap<u64, TermPattern>;

/// A class's branches other than its RL rules' left sides, and the named classes whose
/// left sides make its instances ([`Printer::direct_branches`]).
type Direct = (Vec<GraphPattern>, Vec<u64>);

/// How a pattern's text ends as the writer writes it ([`GraphPattern`]'s `Display`): a
/// basic graph pattern after triples goes in braces, so that the two don't merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    Nothing,
    Triples,
    Path,
    Other,
}

/// What the parser builds of a pattern's text, as far as a group or a union around it takes
/// it apart: nothing (an empty group), triples, a join (whose inputs a group around it
/// joins with its own), a union (whose branches a union around it takes as its own), or
/// anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Empty,
    Triples,
    Join,
    Union,
    Other,
}

/// How the parser reads a pattern the expansion built, written as the content of a group:
/// how deep the text nests as the parser counts it while reading (braces, a path's
/// brackets), what it builds of the text and how deep that nests ([`GraphPattern::depth`]),
/// and how the text ends. Both depths are counted as the writer writes the pattern and the
/// parser reads it back, not by reshaping the pattern, and the parser nests any query the
/// pattern is part of at least as deep.
#[derive(Debug, Clone, Copy)]
struct Read {
    text: usize,
    kind: Kind,
    high: usize,
    tail: Tail,
}

/// What the parser joins as one group: triples (one basic graph pattern however many
/// blocks, as [`GraphPattern::join_all`] merges them) and the rest, a join among them
/// taken in.
#[derive(Default)]
struct Parts {
    triples: bool,
    rest: usize,
    high: usize,
    last: Option<(Kind, usize)>,
}

impl Parts {
    fn add(&mut self, kind: Kind, high: usize) {
        match kind {
            Kind::Empty => {}
            Kind::Triples => self.triples = true,
            // Two inputs at least, not all triples: they stay two inputs in any group.
            Kind::Join => {
                self.rest += 2;
                self.high = self.high.max(high - 1);
            }
            Kind::Union | Kind::Other => {
                self.rest += 1;
                self.high = self.high.max(high);
                self.last = Some((kind, high));
            }
        }
    }

    /// What the group is: nothing, triples, its one part, or a join a level above its parts.
    fn group(&self) -> (Kind, usize) {
        match (self.triples, self.rest) {
            (false, 0) => (Kind::Empty, 1),
            (true, 0) => (Kind::Triples, 1),
            (false, 1) => self.last.expect("the one part"),
            _ => (Kind::Join, 1 + self.high.max(1)),
        }
    }
}

impl Read {
    /// A pattern with no pattern below it. A path is taken apart as the parser takes it
    /// apart (SPARQL 1.1 §18.2.2.4): a property, its inverse and a sequence of them are
    /// triples (a named edge is read as a triple, a level, not as a path); the rest stays a
    /// path. Anything else the expansion doesn't build is counted at the least the parser
    /// reads of it.
    fn leaf(pattern: &GraphPattern) -> Self {
        match pattern {
            GraphPattern::Bgp { patterns } => match patterns.is_empty() {
                true => Self::of_kind(Kind::Empty, Tail::Nothing),
                false => Self::of_kind(Kind::Triples, Tail::Triples),
            },
            GraphPattern::Path { path, .. } => {
                let mut parts = Parts::default();
                let mut pending = vec![path];
                while let Some(path) = pending.pop() {
                    match path {
                        PathExpr::NamedNode(_) => parts.add(Kind::Triples, 1),
                        PathExpr::Reverse(inner) => pending.push(inner.as_ref()),
                        PathExpr::Sequence(steps) => pending.extend(steps.iter()),
                        other => parts.add(Kind::Other, 1 + path_depth(other)),
                    }
                }
                let (kind, high) = parts.group();
                Self {
                    text: path_text(path),
                    kind,
                    high,
                    tail: Tail::Path,
                }
            }
            _ => Self::of_kind(Kind::Other, Tail::Other),
        }
    }

    fn of_kind(kind: Kind, tail: Tail) -> Self {
        Self {
            text: 0,
            kind,
            high: 1,
            tail,
        }
    }

    /// `Join { inputs }`, as the writer writes it: the first input as it is, then each one
    /// after the text before it: triples after anything but triples, a path, a union and
    /// `VALUES` as they are, anything else in braces.
    fn join<'p>(inputs: impl IntoIterator<Item = (&'p GraphPattern, Read)>) -> Self {
        let mut parts = Parts::default();
        let (mut text, mut tail) = (0, Tail::Nothing);
        for (i, (input, read)) in inputs.into_iter().enumerate() {
            parts.add(read.kind, read.high);
            let (nests, ends) = match input {
                _ if i == 0 => (read.text, read.tail),
                GraphPattern::Bgp { patterns } if !patterns.is_empty() && tail != Tail::Triples => {
                    (0, Tail::Triples)
                }
                GraphPattern::Path { .. } => (read.text, Tail::Path),
                GraphPattern::Union { .. } => (read.text, Tail::Other),
                GraphPattern::Values { .. } => (0, Tail::Other),
                _ => (read.text + 1, Tail::Other),
            };
            text = text.max(nests);
            tail = ends;
        }
        let (kind, high) = parts.group();
        Self {
            text,
            kind,
            high,
            tail,
        }
    }

    /// `Union { inputs }` of `branches` as [`GraphPattern::union_all`] makes it, a union
    /// among them taken in: each branch in braces, a union's own branches as they are.
    fn union<'p>(branches: impl IntoIterator<Item = (&'p GraphPattern, Read)>) -> Self {
        let (mut text, mut high) = (0, 0);
        for (branch, read) in branches {
            text = text.max(match branch {
                GraphPattern::Union { .. } => read.text,
                _ => read.text + 1,
            });
            high = high.max(match read.kind {
                Kind::Union => read.high - 1,
                _ => read.high,
            });
        }
        Self {
            text,
            kind: Kind::Union,
            high: high + 1,
            tail: Tail::Other,
        }
    }

    /// A pattern built whole (a path, a triple, an edge), read from its leaves up with a
    /// stack of its own.
    fn of(pattern: &GraphPattern) -> Self {
        let mut reads: Vec<Read> = Vec::new();
        let mut pending = vec![(pattern, false)];
        while let Some((p, below)) = pending.pop() {
            match p {
                GraphPattern::Join { inputs } | GraphPattern::Union { inputs } if !below => {
                    pending.push((p, true));
                    pending.extend(inputs.iter().rev().map(|input| (input, false)));
                }
                GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
                    let at = reads.len() - inputs.len();
                    let parts = inputs.iter().zip(reads[at..].iter().copied());
                    let read = match p {
                        GraphPattern::Join { .. } => Self::join(parts),
                        _ => Self::union(parts),
                    };
                    reads.truncate(at);
                    reads.push(read);
                }
                leaf => reads.push(Self::leaf(leaf)),
            }
        }
        reads.pop().expect("the pattern's own")
    }

    fn past(self) -> bool {
        self.text > LIMIT || self.high > LIMIT
    }
}

/// How deep a property path nests ([`GraphPattern::depth`]'s count).
fn path_depth(path: &PathExpr) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(path, 1)];
    while let Some((path, level)) = pending.pop() {
        deepest = deepest.max(level);
        match path {
            PathExpr::NamedNode(_) | PathExpr::NegatedPropertySet(_) => {}
            PathExpr::Reverse(p)
            | PathExpr::ZeroOrMore(p)
            | PathExpr::OneOrMore(p)
            | PathExpr::ZeroOrOne(p) => pending.push((p.as_ref(), level + 1)),
            PathExpr::Sequence(paths) | PathExpr::Alternative(paths) => {
                pending.extend(paths.iter().map(|p| (p, level + 1)));
            }
        }
    }
    deepest
}

/// How deep a written path's brackets nest, each a level the parser counts: an inverse,
/// a sequence, alternatives and a repetition are written in brackets (a negated set's are
/// not counted here: at the least).
fn path_text(path: &PathExpr) -> usize {
    let mut deepest = 0;
    let mut pending = vec![(path, 0)];
    while let Some((path, level)) = pending.pop() {
        deepest = deepest.max(level);
        match path {
            PathExpr::NamedNode(_) | PathExpr::NegatedPropertySet(_) => {}
            PathExpr::Reverse(p)
            | PathExpr::ZeroOrMore(p)
            | PathExpr::OneOrMore(p)
            | PathExpr::ZeroOrOne(p) => pending.push((p.as_ref(), level + 1)),
            PathExpr::Sequence(paths) | PathExpr::Alternative(paths) => {
                deepest = deepest.max(level + 1);
                pending.extend(paths.iter().map(|p| (p, level + 1)));
            }
        }
    }
    deepest
}

/// What the expansion made of a pattern: the pattern and how the parser reads it, or a mark
/// where the parser would read it deeper than [`LIMIT`], not built.
enum Built {
    Made { pattern: GraphPattern, read: Read },
    Over,
}

impl Built {
    /// A pattern built whole: read, and kept unless it is past [`LIMIT`].
    fn whole(pattern: GraphPattern) -> Self {
        let read = Read::of(&pattern);
        Self::kept(pattern, read)
    }

    fn kept(pattern: GraphPattern, read: Read) -> Self {
        match read.past() {
            true => Self::Over,
            false => Self::Made { pattern, read },
        }
    }

    /// The parts, or `None` if a mark is among them (what they make is past the limit).
    fn all(parts: Vec<Self>) -> Option<Vec<(GraphPattern, Read)>> {
        parts
            .into_iter()
            .map(|part| match part {
                Self::Made { pattern, read } => Some((pattern, read)),
                Self::Over => None,
            })
            .collect()
    }

    /// The union of `branches` as [`union`] makes it.
    fn union(branches: Vec<Self>) -> Self {
        let Some(mut branches) = Self::all(branches) else {
            return Self::Over;
        };
        match branches.len() {
            0 => Self::whole(nothing()),
            1 => {
                let (pattern, read) = branches.pop().expect("one");
                Self::Made { pattern, read }
            }
            _ => {
                let read = Read::union(branches.iter().map(|(p, r)| (p, *r)));
                let patterns = branches.into_iter().map(|(p, _)| p).collect();
                Self::kept(GraphPattern::union_all(patterns), read)
            }
        }
    }

    /// `inputs` as [`joined`] joins them.
    fn joined(inputs: Vec<Self>) -> Self {
        let Some(mut inputs) = Self::all(inputs) else {
            return Self::Over;
        };
        match inputs.len() {
            0 => Self::whole(GraphPattern::default()),
            1 => {
                let (pattern, read) = inputs.pop().expect("one");
                Self::Made { pattern, read }
            }
            _ => {
                let read = Read::join(inputs.iter().map(|(p, r)| (p, *r)));
                let inputs = inputs.into_iter().map(|(p, _)| p).collect();
                Self::kept(GraphPattern::Join { inputs }, read)
            }
        }
    }
}

/// One call of the expansion ([`Printer::expand`]) waiting for the patterns it is made of,
/// as the recursion over classes and left sides would wait for them.
enum Step {
    /// A class's membership at `subject`: its branches so far, and the RL rules' left
    /// sides still to unfold there, the next last.
    Class {
        class: u64,
        subject: TermPattern,
        branches: Vec<Built>,
        bodies: Vec<ExprId>,
    },
    /// An intersection at `at`: its inputs so far, the first the empty pattern, and its
    /// parts still to unfold, the next last.
    And {
        at: TermPattern,
        inputs: Vec<Built>,
        parts: Vec<ExprId>,
    },
    /// A union at `at`: its branches so far, and its parts still to unfold, the next last.
    Or {
        at: TermPattern,
        branches: Vec<Built>,
        parts: Vec<ExprId>,
    },
    /// An existential: the edge to its filler, waiting for the filler.
    Existential { edge: Built },
}

/// A walk of a role's paths ([`Printer::role_alternatives`]) waiting for the paths of its
/// parts, as a recursion through closures and chain links would wait for them.
struct RoleWalk {
    /// The transitive roles whose closure is written around it (each is written once).
    plain: Rc<HashSet<u64>>,
    /// How many of the path's brackets are written around its paths, at the least.
    depth: usize,
    /// Whether it has a sub-role's own name among its paths: with a part's path beside it,
    /// they are alternatives, written in brackets.
    named: bool,
    /// Its paths so far.
    out: Vec<PathExpr>,
    /// Its transitive sub-roles' closures and its chains still to walk, the next last.
    parts: Vec<RolePart>,
    /// The chain being walked: its index in [`Rules::chains`], whether it is walked
    /// reversed (for an inverse), and its steps so far.
    chain: Option<(usize, bool, Vec<PathExpr>)>,
}

/// A part of a [`RoleWalk`]: a transitive sub-role's closure, or a chain (its index in
/// [`Rules::chains`], and whether it is walked reversed).
enum RolePart {
    Closure(Role),
    Chain(usize, bool),
}

impl RoleWalk {
    /// Whether it builds its paths: not past [`LIMIT`], where no text holding them is read.
    fn built(&self) -> bool {
        self.depth <= LIMIT
    }

    /// `path` among its paths, once.
    fn add(&mut self, path: PathExpr) {
        if self.built() && !self.out.contains(&path) {
            self.out.push(path);
        }
    }

    /// The depth of a walk of one of its parts: inside its alternatives' brackets, where it
    /// has a name of its own, and inside a closure's `(…)+`, or a chain's sequence. That is in
    /// brackets of its own where it is one of the alternatives; without them, it may be the
    /// walk's only path, spliced into the sequence around it. Every built walk but the first
    /// has a name of its own: each property the ontology's reader gives is an IRI or the
    /// inverse of one, and a walk's sub-roles include its own role, so the count grows with
    /// each link up to the limit. A walk past the limit builds no paths and so has no name;
    /// its parts are no less deep, and past the limit too.
    fn below(&self, closure: bool) -> usize {
        let named = usize::from(self.named);
        self.depth + named + if closure { 1 } else { named }
    }
}

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

impl Printer<'_> {
    fn fresh(&mut self) -> Variable {
        self.fresh += 1;
        nrese_sparql_syntax::internal::variable("ql-print", self.fresh)
    }

    fn name(&self, t: u64) -> String {
        super::name(self.snapshot, t)
    }

    fn node(&self, t: u64) -> Option<NamedNode> {
        match self.snapshot.decode(TermId::from_raw(t))? {
            Term::NamedNode(n) => Some(n),
            _ => None,
        }
    }

    fn term(&self, t: u64) -> Option<TermPattern> {
        match self.snapshot.decode(TermId::from_raw(t))? {
            Term::NamedNode(n) => Some(TermPattern::NamedNode(n)),
            Term::Literal(l) => Some(TermPattern::Literal(l)),
            _ => None,
        }
    }

    fn id(&self, n: &NamedNode) -> Option<u64> {
        self.snapshot.lookup(n.as_ref().into()).map(TermId::raw)
    }

    // The walk ------------------------------------------------------------------------

    fn pattern(&mut self, pattern: &GraphPattern) -> GraphPattern {
        let b = |p: &mut Self, x: &GraphPattern| Box::new(p.pattern(x));
        match pattern {
            GraphPattern::Bgp { patterns } => self.bgp(patterns),
            GraphPattern::Path { path, .. } => {
                let mut names = Vec::new();
                path_names(path, &mut names);
                for n in names {
                    match n {
                        None => self.reasons.push(
                            "a negated property set in a path: it would read inferred properties"
                                .to_owned(),
                        ),
                        Some(n) => {
                            if let Some(id) = self.id(&n)
                                && self.role_alternatives(ObjProp::Named(id)).map(|a| a.len())
                                    != Ok(1)
                            {
                                self.reasons.push(format!(
                                    "a property path over {n}, which reasoning extends"
                                ));
                            }
                        }
                    }
                }
                pattern.clone()
            }
            GraphPattern::Values { .. } => pattern.clone(),
            // Another store's name for the default graph: the default graph, expanded.
            GraphPattern::Graph {
                name: NamedNodePattern::NamedNode(name),
                inner,
            } if crate::compat::names_default_graph(name.as_str()) => self.pattern(inner),
            // Named graphs and remote endpoints have no inferences.
            GraphPattern::Graph { .. } | GraphPattern::Service { .. } => self.unexpanded(pattern),
            GraphPattern::Join { inputs } => GraphPattern::Join {
                inputs: inputs.iter().map(|input| *b(self, input)).collect(),
            },
            GraphPattern::Lateral { left, right } => GraphPattern::Lateral {
                left: b(self, left),
                right: b(self, right),
            },
            GraphPattern::Union { inputs } => GraphPattern::Union {
                inputs: inputs.iter().map(|input| *b(self, input)).collect(),
            },
            GraphPattern::Minus { left, right } => GraphPattern::Minus {
                left: b(self, left),
                right: b(self, right),
            },
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => GraphPattern::LeftJoin {
                left: b(self, left),
                right: b(self, right),
                expression: expression.as_ref().map(|e| self.expression(e)),
            },
            GraphPattern::Filter { expr, inner } => GraphPattern::Filter {
                expr: self.expression(expr),
                inner: b(self, inner),
            },
            GraphPattern::Extend { inner, bindings } => GraphPattern::Extend {
                inner: b(self, inner),
                bindings: bindings
                    .iter()
                    .map(|(variable, expression)| (variable.clone(), self.expression(expression)))
                    .collect(),
            },
            GraphPattern::OrderBy { inner, expression } => GraphPattern::OrderBy {
                inner: b(self, inner),
                expression: expression
                    .iter()
                    .map(|order| match order {
                        OrderExpression::Asc(e) => OrderExpression::Asc(self.expression(e)),
                        OrderExpression::Desc(e) => OrderExpression::Desc(self.expression(e)),
                    })
                    .collect(),
            },
            GraphPattern::Project { inner, variables } => GraphPattern::Project {
                inner: b(self, inner),
                variables: variables.clone(),
            },
            GraphPattern::Distinct { inner } => match &**inner {
                GraphPattern::Project { inner, variables } => {
                    distinct_projection(self.pattern(inner), variables.clone())
                }
                _ => GraphPattern::Distinct {
                    inner: b(self, inner),
                },
            },
            GraphPattern::Reduced { inner } => GraphPattern::Reduced {
                inner: b(self, inner),
            },
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => GraphPattern::Slice {
                inner: b(self, inner),
                start: *start,
                length: *length,
            },
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => GraphPattern::Group {
                inner: Box::new({
                    let inner = self.pattern(inner);
                    self.counted(inner, variables, aggregates)
                }),
                variables: variables.clone(),
                aggregates: aggregates
                    .iter()
                    .map(|(variable, aggregate)| {
                        let aggregate = match aggregate {
                            AggregateExpression::CountSolutions { .. } => aggregate.clone(),
                            AggregateExpression::FunctionCall {
                                name,
                                expr,
                                distinct,
                            } => AggregateExpression::FunctionCall {
                                name: name.clone(),
                                expr: self.expression(expr),
                                distinct: *distinct,
                            },
                        };
                        (variable.clone(), aggregate)
                    })
                    .collect(),
            },
        }
    }

    /// `pattern` as the query writes it, but for what its groups count ([`Self::counted`]).
    fn unexpanded(&mut self, pattern: &GraphPattern) -> GraphPattern {
        let mut copy = pattern.clone();
        let mut stack = vec![NodeMut::Pattern(&mut copy)];
        while let Some(node) = stack.pop() {
            match node {
                NodeMut::Pattern(p) => {
                    if let GraphPattern::Group {
                        inner,
                        variables,
                        aggregates,
                    } = p
                    {
                        let pattern = std::mem::take(&mut **inner);
                        **inner = self.counted(pattern, variables, aggregates);
                    }
                    stack.extend(p.children_mut());
                }
                NodeMut::Expression(e) => stack.extend(e.children_mut()),
            }
        }
        copy
    }

    /// What a group by `keys` with `aggregates` stands over: `pattern`, unless one is
    /// `COUNT(DISTINCT *)`, which compares the query's variables. Where text would name one the
    /// engine made, it is a subquery that hands out the others, row for row; where there is no
    /// other, a constant, for text can't hand out nothing. The keys are handed out bound or not:
    /// an `EXISTS` around puts its values in by them, and by no other name of the pattern, which
    /// the group hides. In a group a key has one value, so it changes no count.
    fn counted(
        &mut self,
        mut pattern: GraphPattern,
        keys: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
    ) -> GraphPattern {
        let all = AggregateExpression::CountSolutions { distinct: true };
        if !aggregates.iter().any(|(_, a)| *a == all) {
            return pattern;
        }
        let (mut own, mut made) = (Vec::<Variable>::new(), false);
        let mut hand_out = |v: &Variable| match internal::is_variable(v) {
            true => made = true,
            false if own.contains(v) => {}
            false => own.push(v.clone()),
        };
        keys.iter().for_each(&mut hand_out);
        pattern.on_in_scope_variable(hand_out);
        if !made {
            return pattern;
        }
        if own.is_empty() {
            own.push(self.fresh());
            let one = Expression::Literal(nrese_rdf::Literal::from(1));
            pattern = pattern.extend(own[0].clone(), one);
        }
        GraphPattern::Project {
            inner: Box::new(pattern),
            variables: own,
        }
    }

    /// `EXISTS` patterns inside an expression, expanded.
    fn expression(&mut self, expression: &Expression) -> Expression {
        let e = |p: &mut Self, x: &Expression| Box::new(p.expression(x));
        let list = |p: &mut Self, l: &[Expression]| l.iter().map(|x| p.expression(x)).collect();
        match expression {
            Expression::Exists(p) => Expression::Exists(Box::new(self.pattern(p))),
            Expression::Or(a, b) => Expression::Or(e(self, a), e(self, b)),
            Expression::And(a, b) => Expression::And(e(self, a), e(self, b)),
            Expression::Equal(a, b) => Expression::Equal(e(self, a), e(self, b)),
            Expression::SameTerm(a, b) => Expression::SameTerm(e(self, a), e(self, b)),
            Expression::Greater(a, b) => Expression::Greater(e(self, a), e(self, b)),
            Expression::GreaterOrEqual(a, b) => Expression::GreaterOrEqual(e(self, a), e(self, b)),
            Expression::Less(a, b) => Expression::Less(e(self, a), e(self, b)),
            Expression::LessOrEqual(a, b) => Expression::LessOrEqual(e(self, a), e(self, b)),
            Expression::Add(a, b) => Expression::Add(e(self, a), e(self, b)),
            Expression::Subtract(a, b) => Expression::Subtract(e(self, a), e(self, b)),
            Expression::Multiply(a, b) => Expression::Multiply(e(self, a), e(self, b)),
            Expression::Divide(a, b) => Expression::Divide(e(self, a), e(self, b)),
            Expression::UnaryPlus(a) => Expression::UnaryPlus(e(self, a)),
            Expression::UnaryMinus(a) => Expression::UnaryMinus(e(self, a)),
            Expression::Not(a) => Expression::Not(e(self, a)),
            Expression::In(a, l) => Expression::In(e(self, a), list(self, l)),
            Expression::If(a, b, c) => Expression::If(e(self, a), e(self, b), e(self, c)),
            Expression::Coalesce(l) => Expression::Coalesce(list(self, l)),
            Expression::FunctionCall(f, l) => Expression::FunctionCall(f.clone(), list(self, l)),
            other => other.clone(),
        }
    }

    /// A basic graph pattern: each atom as what the closure holds of it.
    fn bgp(&mut self, patterns: &[TriplePattern]) -> GraphPattern {
        let mut plain: Vec<TriplePattern> = Vec::new();
        let mut expanded: Vec<GraphPattern> = Vec::new();
        for t in patterns {
            let t = TriplePattern {
                subject: variable_for_blank(&t.subject),
                predicate: t.predicate.clone(),
                object: variable_for_blank(&t.object),
            };
            match self.atom(&t) {
                Ok(Some(p)) => expanded.push(p),
                Ok(None) => plain.push(t),
                Err(reason) => {
                    self.reasons.push(reason);
                    plain.push(t);
                }
            }
        }
        joined(
            std::iter::once(GraphPattern::Bgp { patterns: plain })
                .chain(expanded)
                .collect(),
        )
    }

    /// One atom expanded (a `SELECT DISTINCT` of what the closure holds of it); `None` if
    /// the closure adds nothing to it.
    fn atom(&mut self, t: &TriplePattern) -> Result<Option<GraphPattern>, String> {
        let NamedNodePattern::NamedNode(p) = &t.predicate else {
            return Err("a variable predicate: it would read inferred properties".to_owned());
        };
        if p.as_str() == RDF_TYPE {
            let class = match &t.object {
                TermPattern::NamedNode(c) => c,
                TermPattern::Literal(_) => return Ok(None),
                _ => return Err("a variable class: it would read inferred classes".to_owned()),
            };
            if vocabulary(class.as_str()) {
                return Err(format!("a class atom on {class}, of the schema vocabulary"));
            }
            let Some(id) = self.id(class) else {
                return Ok(None);
            };
            let union = match self.expand(id, &t.subject)? {
                None => nothing(),
                Some(Built::Made { pattern, .. }) => pattern,
                Some(Built::Over) => {
                    self.marked = true;
                    let mark = past_the_limit();
                    return Ok(Some(GraphPattern::Bgp {
                        patterns: vec![TriplePattern {
                            subject: t.subject.clone(),
                            predicate: mark.clone().into(),
                            object: mark.into(),
                        }],
                    }));
                }
            };
            return Ok(Some(distinct(union, &[&t.subject])));
        }
        if vocabulary(p.as_str()) {
            return Err(format!("{p}, of the schema vocabulary"));
        }
        let Some(id) = self.id(p) else {
            return Ok(None);
        };
        let alternatives = self.role_alternatives(ObjProp::Named(id))?;
        if alternatives == [PathExpr::NamedNode(p.clone())] {
            return Ok(None);
        }
        let pattern = self.role_pattern(&t.subject, alternatives, &t.object);
        Ok(Some(distinct(pattern, &[&t.subject, &t.object])))
    }

    // Properties ------------------------------------------------------------------------

    /// The paths whose edges are `role`'s in the closure: its sub-roles (inverses
    /// reversed), `(…)+` of transitive ones, chains as sequences.
    ///
    /// The walk through closures and chain links is a loop over walks waiting for their
    /// parts ([`RoleWalk`]), not a recursion, so however deep chains nest it takes the same
    /// stack, and it meets what it refuses for (a blocked role, a chain through itself) in
    /// the order a recursion would. Each walk counts the path's brackets written around it,
    /// at the least ([`RoleWalk::depth`]): past [`LIMIT`], no query that writes the path is
    /// read back, as the parser stops at a bracket written before the walk's own text. Such a
    /// walk builds nothing and [`past_the_limit`] stands in its place: the text the parser
    /// reads up to where it stops is the whole path's, and no text holding the mark is read
    /// back (the grammar can't spell it). Below that depth the walk goes on, for what it
    /// refuses for.
    fn role_alternatives(&self, role: Role) -> Result<Vec<PathExpr>, String> {
        // The chains being walked: a chain met again is defined through itself.
        let mut through: HashSet<u64> = HashSet::new();
        let mut root = self.role_walk(role, Rc::default(), 0)?;
        // Its paths are written apart in the values form: no bracket around them is sure.
        root.named = false;
        let mut walks = vec![root];
        // What the walk that just ended made, for the one waiting below it.
        let mut done: Option<PathExpr> = None;
        loop {
            let walk = walks.last_mut().expect("a walk waits");
            if let Some(path) = done.take() {
                match &mut walk.chain {
                    Some((_, _, steps)) => steps.push(path),
                    None => walk.add(PathExpr::OneOrMore(Box::new(path))),
                }
            }
            if let Some((index, reversed, steps)) = &mut walk.chain {
                let (links, sup) = &self.rules.chains[*index];
                if let Some(&link) = links.get(steps.len()) {
                    let link = if *reversed { link.inverse() } else { link };
                    let below = self.role_walk(link, walk.plain.clone(), walk.below(false))?;
                    walks.push(below);
                    continue;
                }
                through.remove(&sup.named());
                let Some((_, reversed, mut steps)) = walk.chain.take() else {
                    unreachable!("the chain being walked")
                };
                if reversed {
                    steps.reverse();
                }
                walk.add(PathExpr::sequence(steps));
                continue;
            }
            match walk.parts.pop() {
                Some(RolePart::Closure(sigma)) => {
                    let mut plain = (*walk.plain).clone();
                    plain.insert(sigma.named());
                    let below = self.role_walk(sigma, Rc::new(plain), walk.below(true))?;
                    walks.push(below);
                }
                Some(RolePart::Chain(index, reversed)) => {
                    let sup = self.rules.chains[index].1;
                    if !through.insert(sup.named()) {
                        return Err(format!(
                            "{} is defined through itself (a recursive property chain)",
                            self.name(sup.named())
                        ));
                    }
                    walk.chain = Some((index, reversed, Vec::new()));
                }
                None => {
                    let Some(walk) = walks.pop() else {
                        unreachable!("the walk on top")
                    };
                    if walks.is_empty() {
                        return Ok(walk.out);
                    }
                    done = Some(match walk.built() {
                        true => alternation(walk.out),
                        false => PathExpr::NamedNode(past_the_limit()),
                    });
                }
            }
        }
    }

    /// The walk of `role`'s paths inside `depth` of the path's brackets, with the closures
    /// already written around it (`plain`): its sub-roles' own names (none past [`LIMIT`]),
    /// and the parts still to walk. A blocked sub-role refuses it.
    fn role_walk(
        &self,
        role: Role,
        plain: Rc<HashSet<u64>>,
        depth: usize,
    ) -> Result<RoleWalk, String> {
        let mut walk = RoleWalk {
            plain,
            depth,
            named: false,
            out: Vec::new(),
            parts: Vec::new(),
            chain: None,
        };
        let subs = self.tbox.sub_roles(role);
        for &sigma in &subs {
            if let Some(reason) = self.rules.blocked_roles.get(&sigma.named()) {
                return Err(reason.clone());
            }
            if !walk.built() {
                continue;
            }
            let Some(node) = self.node(sigma.named()) else {
                continue;
            };
            walk.add(atomic(sigma, node));
        }
        walk.named = !walk.out.is_empty();
        for &sigma in &subs {
            let t = sigma.named();
            if self.rules.transitive.contains(&t) && !walk.plain.contains(&t) {
                walk.parts.push(RolePart::Closure(sigma));
            }
            for &index in self.rules.chains_of.get(&t).into_iter().flatten() {
                let sup = self.rules.chains[index].1;
                let reversed = if sup == sigma {
                    false
                } else if sup.inverse() == sigma {
                    true
                } else {
                    continue;
                };
                walk.parts.push(RolePart::Chain(index, reversed));
            }
        }
        walk.parts.reverse();
        Ok(walk)
    }

    /// `subject` related to `object` by one of the paths.
    fn role_pattern(
        &mut self,
        subject: &TermPattern,
        alternatives: Vec<PathExpr>,
        object: &TermPattern,
    ) -> GraphPattern {
        let path = |p: PathExpr| GraphPattern::Path {
            subject: subject.clone(),
            path: p,
            object: object.clone(),
        };
        match self.form {
            PrintForm::Paths => path(alternation(alternatives)),
            PrintForm::Values => {
                let (mut forward, mut backward, mut rest) = (Vec::new(), Vec::new(), Vec::new());
                for a in alternatives {
                    match a {
                        PathExpr::NamedNode(n) => forward.push(n),
                        PathExpr::Reverse(inner) => match *inner {
                            PathExpr::NamedNode(n) => backward.push(n),
                            other => rest.push(PathExpr::Reverse(Box::new(other))),
                        },
                        other => rest.push(other),
                    }
                }
                let mut branches = Vec::new();
                for (names, reversed) in [(forward, false), (backward, true)] {
                    if names.is_empty() {
                        continue;
                    }
                    let p = self.fresh();
                    let (s, o) = if reversed {
                        (object.clone(), subject.clone())
                    } else {
                        (subject.clone(), object.clone())
                    };
                    branches.push(values_join(
                        &p,
                        names,
                        GraphPattern::Bgp {
                            patterns: vec![TriplePattern {
                                subject: s,
                                predicate: NamedNodePattern::Variable(p.clone()),
                                object: o,
                            }],
                        },
                    ));
                }
                branches.extend(rest.into_iter().map(path));
                union(branches)
            }
        }
    }

    // Classes ---------------------------------------------------------------------------

    /// What makes `subject` an instance of `class` in the closure; `None` where only being
    /// one already could (a branch through itself at the same term).
    ///
    /// A class is the union of its direct branches and the left sides of the RL rules that
    /// conclude it: an intersection a join of its parts after the empty pattern, a union of
    /// its parts, an existential its edge joined with its filler, each class it reads
    /// expanded in turn; a part that can't hold (`owl:Nothing`) drops its intersection or
    /// existential, and a union's branch. The expansion is a loop over calls waiting for
    /// their parts ([`Step`]), not a recursion, so however many classes and expressions it
    /// goes through it takes the same stack; it makes the patterns, and draws fresh
    /// variables, as a recursion through them in order would. Each pattern is read as it is
    /// made ([`Read`]); one the parser would read past [`LIMIT`] isn't made, and its mark
    /// goes up in its place ([`Built::Over`]) until what it is part of is dropped or made.
    fn expand(&mut self, class: u64, subject: &TermPattern) -> Result<Option<Built>, String> {
        let mut steps: Vec<Step> = Vec::new();
        let mut active = Active::new();
        // What the call that just ended made, for the one waiting below it; `None` while a
        // call is still to make.
        let mut done = self.membership(class, subject, &mut steps, &mut active)?;
        loop {
            if let Some(made) = done.take() {
                let Some(step) = steps.last_mut() else {
                    return Ok(made);
                };
                match step {
                    Step::Class { branches, .. } | Step::Or { branches, .. } => {
                        branches.extend(made);
                    }
                    Step::And { inputs, .. } => match made {
                        Some(input) => inputs.push(input),
                        // A part that can't hold: neither can the intersection, and its
                        // other parts aren't unfolded.
                        None => {
                            steps.pop();
                            done = Some(None);
                            continue;
                        }
                    },
                    Step::Existential { .. } => {
                        let Some(Step::Existential { edge }) = steps.pop() else {
                            unreachable!("the existential on top")
                        };
                        done = Some(made.map(|filler| Built::joined(vec![edge, filler])));
                        continue;
                    }
                }
            }
            let Some(step) = steps.last_mut() else {
                unreachable!("a call is waiting or the expansion has returned")
            };
            let (part, at) = match step {
                Step::Class {
                    subject, bodies, ..
                } => match bodies.pop() {
                    Some(body) => (body, subject.clone()),
                    None => {
                        let Some(Step::Class {
                            class, branches, ..
                        }) = steps.pop()
                        else {
                            unreachable!("the class on top")
                        };
                        active.remove(&class);
                        done = Some(Some(Built::union(branches)));
                        continue;
                    }
                },
                Step::And { at, parts, .. } => match parts.pop() {
                    Some(part) => (part, at.clone()),
                    None => {
                        let Some(Step::And { inputs, .. }) = steps.pop() else {
                            unreachable!("the intersection on top")
                        };
                        done = Some(Some(Built::joined(inputs)));
                        continue;
                    }
                },
                Step::Or { at, parts, .. } => match parts.pop() {
                    Some(part) => (part, at.clone()),
                    None => {
                        let Some(Step::Or { branches, .. }) = steps.pop() else {
                            unreachable!("the union on top")
                        };
                        done = Some((!branches.is_empty()).then(|| Built::union(branches)));
                        continue;
                    }
                },
                Step::Existential { .. } => unreachable!("an existential waits for its filler"),
            };
            done = self.unfold(part, &at, &mut steps, &mut active)?;
        }
    }

    /// Unfolds a left side beyond QL at `subject`: what it is at once (`Some`: a pattern,
    /// or `None` if it can't hold except through a membership being expanded), or `None`
    /// with a call on `steps` that waits for its parts. An existential's filler is unfolded
    /// in the same loop, its edge waiting below it.
    fn unfold(
        &mut self,
        e: ExprId,
        subject: &TermPattern,
        steps: &mut Vec<Step>,
        active: &mut Active,
    ) -> Result<Option<Option<Built>>, String> {
        let o = self.ontology;
        let (mut e, mut subject) = (e, subject.clone());
        loop {
            match o.class(e) {
                ClassExpr::Class(c) => return self.membership(*c, &subject, steps, active),
                ClassExpr::And(parts) => {
                    steps.push(Step::And {
                        at: subject,
                        inputs: vec![Built::whole(GraphPattern::default())],
                        parts: parts.iter().rev().copied().collect(),
                    });
                    return Ok(None);
                }
                ClassExpr::Or(parts) => {
                    steps.push(Step::Or {
                        at: subject,
                        branches: Vec::new(),
                        parts: parts.iter().rev().copied().collect(),
                    });
                    return Ok(None);
                }
                ClassExpr::Some(role, filler) | ClassExpr::Min(1, role, filler) => {
                    let y = TermPattern::Variable(self.fresh());
                    let edge = self.edge(*role, &subject, &y)?;
                    steps.push(Step::Existential {
                        edge: Built::whole(edge),
                    });
                    (e, subject) = (*filler, y);
                }
                _ => return Ok(Some(self.leaf(e, &subject)?.map(Built::whole))),
            }
        }
    }

    /// Opens `class`'s membership at `subject`: a call on `steps` that waits for its RL
    /// rules' left sides, and `None`; or what it is at once, if it is a membership being
    /// expanded at the same term (`Some(None)`) or has no name to write it by.
    fn membership(
        &mut self,
        class: u64,
        subject: &TermPattern,
        steps: &mut Vec<Step>,
        active: &mut Active,
    ) -> Result<Option<Option<Built>>, String> {
        self.expanded += 1;
        if self.expanded > EXPANSIONS {
            return Err(format!(
                "the printed query would take more than {EXPANSIONS} class expansions (RL rules unfolded into each other)"
            ));
        }
        match active.get(&class) {
            Some(at) if at == subject => return Ok(Some(None)),
            Some(_) => {
                return Err(format!(
                    "{} is defined through itself (recursive class definitions)",
                    self.name(class)
                ));
            }
            None => {}
        }
        let Some((branches, named)) = self.direct_branches(class, subject)? else {
            return Ok(Some(None));
        };
        let mut bodies: Vec<ExprId> = named
            .iter()
            .flat_map(|c| self.rules.bodies.get(c).into_iter().flatten().copied())
            .collect();
        bodies.reverse();
        active.insert(class, subject.clone());
        steps.push(Step::Class {
            class,
            subject: subject.clone(),
            branches: branches.into_iter().map(Built::whole).collect(),
            bodies,
        });
        Ok(None)
    }

    /// The branches of `class` at `subject` other than the RL rules' left sides (kept apart
    /// from [`Self::expand`], which expands those), and the named classes whose left sides
    /// make its instances; `None` where the paths form has no name to write the class by.
    fn direct_branches(
        &mut self,
        class: u64,
        subject: &TermPattern,
    ) -> Result<Option<Direct>, String> {
        let reaching = self.paths.reaching(class);
        let mut named: Vec<u64> = Vec::new();
        let mut roles: Vec<Role> = Vec::new();
        for b in self.tbox.entailing(class) {
            match b {
                Basic::Class(c) => named.push(c),
                Basic::Exists(r) => roles.push(r),
                _ => {}
            }
        }
        for &t in &reaching {
            if self.node(t).is_some() && !named.contains(&t) {
                named.push(t);
            }
        }
        named.sort_unstable();
        for &c in &named {
            if let Some(reason) = self.rules.blocked_classes.get(&c) {
                return Err(reason.clone());
            }
            if let Some(n) = self.node(c)
                && vocabulary(n.as_str())
                && c != class
            {
                return Err(format!(
                    "{n}, of the schema vocabulary, implies {}",
                    self.name(class)
                ));
            }
        }
        let rdf_type = NamedNode::new_unchecked(RDF_TYPE);
        let type_of = |c: NamedNode| GraphPattern::Bgp {
            patterns: vec![TriplePattern {
                subject: subject.clone(),
                predicate: NamedNodePattern::NamedNode(rdf_type.clone()),
                object: TermPattern::NamedNode(c),
            }],
        };
        let mut branches: Vec<GraphPattern> = Vec::new();
        match self.form {
            PrintForm::Paths => {
                let Some(node) = self.node(class) else {
                    return Ok(None);
                };
                branches.push(GraphPattern::Path {
                    subject: subject.clone(),
                    path: PathExpr::Sequence(vec![
                        PathExpr::NamedNode(rdf_type.clone()),
                        PathExpr::ZeroOrMore(Box::new(subclass_step())),
                    ]),
                    object: TermPattern::NamedNode(node),
                });
                for &c in &named {
                    if !reaching.contains(&c)
                        && let Some(n) = self.node(c)
                    {
                        branches.push(type_of(n));
                    }
                }
            }
            PrintForm::Values => {
                let nodes: Vec<NamedNode> = named.iter().filter_map(|&c| self.node(c)).collect();
                let v = self.fresh();
                branches.push(values_join(
                    &v,
                    nodes,
                    GraphPattern::Bgp {
                        patterns: vec![TriplePattern {
                            subject: subject.clone(),
                            predicate: NamedNodePattern::NamedNode(rdf_type.clone()),
                            object: TermPattern::Variable(v.clone()),
                        }],
                    },
                ));
            }
        }
        // An existential on a sub-role of another one adds no answers (the expansion is a
        // set): only the greatest are written.
        let subs: Vec<Vec<Role>> = roles.iter().map(|&r| self.tbox.sub_roles(r)).collect();
        let covered = |i: usize| {
            (0..roles.len()).any(|j| {
                j != i && subs[j].contains(&roles[i]) && (!subs[i].contains(&roles[j]) || j < i)
            })
        };
        let roles: Vec<Role> = (0..roles.len())
            .filter(|&i| !covered(i))
            .map(|i| roles[i])
            .collect();
        for role in roles {
            let alternatives = self.role_alternatives(role)?;
            let o = TermPattern::Variable(self.fresh());
            branches.push(self.role_pattern(subject, alternatives, &o));
        }
        Ok(Some((branches, named)))
    }

    /// `subject` related to `object` by `role` in the closure.
    fn edge(
        &mut self,
        role: Role,
        subject: &TermPattern,
        object: &TermPattern,
    ) -> Result<GraphPattern, String> {
        let alternatives = self.role_alternatives(role)?;
        Ok(self.role_pattern(subject, alternatives, object))
    }

    /// A left side with no class expression below it, as a pattern at `subject`; `None` if
    /// it can't hold.
    fn leaf(&mut self, e: ExprId, subject: &TermPattern) -> Result<Option<GraphPattern>, String> {
        let o = self.ontology;
        match o.class(e) {
            ClassExpr::Thing => Ok(Some(GraphPattern::default())),
            ClassExpr::Nothing => Ok(None),
            ClassExpr::HasValue(role, value) => {
                let Some(v) = self.term(*value) else {
                    return Err("a hasValue on a blank node".to_owned());
                };
                Ok(Some(self.edge(*role, subject, &v)?))
            }
            ClassExpr::DataSome(p, range) | ClassExpr::DataMin(1, p, range) => {
                if !matches!(o.range(*range), DataRange::Literal) {
                    return Err(format!(
                        "a data existential on {} over a datatype",
                        self.name(*p)
                    ));
                }
                let y = TermPattern::Variable(self.fresh());
                Ok(Some(self.edge(ObjProp::Named(*p), subject, &y)?))
            }
            ClassExpr::DataHasValue(p, value) => {
                let Some(v) = self.term(*value) else {
                    return Err("a hasValue on a blank node".to_owned());
                };
                Ok(Some(self.edge(ObjProp::Named(*p), subject, &v)?))
            }
            ClassExpr::OneOf(individuals) => {
                let nodes: Vec<NamedNode> =
                    individuals.iter().filter_map(|&i| self.node(i)).collect();
                match subject {
                    TermPattern::Variable(v) => Ok(Some(GraphPattern::Values {
                        variables: vec![v.clone()],
                        bindings: nodes
                            .into_iter()
                            .map(|n| vec![Some(GroundTerm::NamedNode(n))])
                            .collect(),
                    })),
                    TermPattern::NamedNode(n) => Ok(nodes.contains(n).then(GraphPattern::default)),
                    _ => Ok(None),
                }
            }
            other => Err(format!(
                "a left side the printer doesn't write ({})",
                expression_kind(other)
            )),
        }
    }
}

/// `rdfs:subClassOf|owl:equivalentClass|^owl:equivalentClass|owl:intersectionOf/rdf:rest*/rdf:first`.
fn subclass_step() -> PathExpr {
    let named = |namespace: &str, local: &str| {
        PathExpr::NamedNode(NamedNode::new_unchecked(format!("{namespace}{local}")))
    };
    let member = PathExpr::Sequence(vec![
        named(OWL, "intersectionOf"),
        PathExpr::ZeroOrMore(Box::new(named(RDF, "rest"))),
        named(RDF, "first"),
    ]);
    alternation(vec![
        named(RDFS, "subClassOf"),
        named(OWL, "equivalentClass"),
        PathExpr::Reverse(Box::new(named(OWL, "equivalentClass"))),
        member,
    ])
}

fn atomic(role: Role, node: NamedNode) -> PathExpr {
    match role {
        ObjProp::Named(_) => PathExpr::NamedNode(node),
        ObjProp::Inverse(_) => PathExpr::Reverse(Box::new(PathExpr::NamedNode(node))),
    }
}

fn alternation(paths: Vec<PathExpr>) -> PathExpr {
    assert!(!paths.is_empty(), "a role has itself as an alternative");
    PathExpr::alternative(paths)
}

fn union(branches: Vec<GraphPattern>) -> GraphPattern {
    match branches.is_empty() {
        true => nothing(),
        false => GraphPattern::union_all(branches),
    }
}

/// `inputs` as one join, as they are (n-ary, ADR-0012): one input is itself.
fn joined(mut inputs: Vec<GraphPattern>) -> GraphPattern {
    match inputs.len() {
        0 => GraphPattern::default(),
        1 => inputs.pop().expect("one"),
        _ => GraphPattern::Join { inputs },
    }
}

/// A pattern without solutions.
fn nothing() -> GraphPattern {
    GraphPattern::Values {
        variables: Vec::new(),
        bindings: Vec::new(),
    }
}

/// `VALUES ?v { names }` joined with `pattern`.
fn values_join(v: &Variable, names: Vec<NamedNode>, pattern: GraphPattern) -> GraphPattern {
    GraphPattern::Join {
        inputs: vec![
            GraphPattern::Values {
                variables: vec![v.clone()],
                bindings: names
                    .into_iter()
                    .map(|n| vec![Some(GroundTerm::NamedNode(n))])
                    .collect(),
            },
            pattern,
        ],
    }
}

/// `SELECT DISTINCT` the variables among `terms` of `pattern`: each solution once, as a
/// match of one atom over the closure has it.
fn distinct(pattern: GraphPattern, terms: &[&TermPattern]) -> GraphPattern {
    let mut variables: Vec<Variable> = Vec::new();
    for t in terms {
        if let TermPattern::Variable(v) = t
            && !variables.contains(v)
        {
            variables.push(v.clone());
        }
    }
    distinct_projection(pattern, variables)
}

/// `SELECT DISTINCT variables WHERE { pattern }`; with no variables, which SPARQL can't
/// write (its writer gives `SELECT DISTINCT *`, every variable), `{ FILTER EXISTS { … } }`:
/// one empty row or none either way.
fn distinct_projection(pattern: GraphPattern, variables: Vec<Variable>) -> GraphPattern {
    if variables.is_empty() {
        return GraphPattern::Filter {
            expr: Expression::Exists(Box::new(pattern)),
            inner: Box::new(GraphPattern::default()),
        };
    }
    GraphPattern::Distinct {
        inner: Box::new(GraphPattern::Project {
            inner: Box::new(pattern),
            variables,
        }),
    }
}

/// A blank node of a basic graph pattern as the variable it stands for (expanded atoms
/// are subqueries, where a blank node would be another one).
fn variable_for_blank(t: &TermPattern) -> TermPattern {
    match t {
        TermPattern::BlankNode(b) => nrese_sparql_syntax::internal::blank_variable(b).into(),
        other => other.clone(),
    }
}

/// Whether an IRI is of the RDF, RDFS or OWL vocabulary (structure the closure reasons
/// about, not data), annotations aside.
fn vocabulary(iri: &str) -> bool {
    let annotation = ["label", "comment", "seeAlso", "isDefinedBy"]
        .iter()
        .any(|a| iri == format!("{RDFS}{a}"));
    !annotation && [RDF, RDFS, OWL].iter().any(|ns| iri.starts_with(ns))
}

/// The properties of a path; `None` for a negated property set.
fn path_names(path: &PathExpr, out: &mut Vec<Option<NamedNode>>) {
    match path {
        PathExpr::NamedNode(n) => out.push(Some(n.clone())),
        PathExpr::Reverse(p)
        | PathExpr::ZeroOrMore(p)
        | PathExpr::OneOrMore(p)
        | PathExpr::ZeroOrOne(p) => path_names(p, out),
        PathExpr::Sequence(paths) | PathExpr::Alternative(paths) => {
            for p in paths {
                path_names(p, out);
            }
        }
        PathExpr::NegatedPropertySet(_) => out.push(None),
    }
}

fn expression_kind(e: &ClassExpr) -> &'static str {
    match e {
        ClassExpr::All(..) | ClassExpr::DataAll(..) => "allValuesFrom",
        ClassExpr::Not(..) => "a complement",
        ClassExpr::HasSelf(..) => "hasSelf",
        ClassExpr::Min(..) | ClassExpr::Max(..) | ClassExpr::Exact(..) => "a cardinality",
        ClassExpr::DataMin(..) | ClassExpr::DataMax(..) | ClassExpr::DataExact(..) => {
            "a cardinality"
        }
        ClassExpr::DataSome(..) => "a data existential over a datatype",
        _ => "an expression",
    }
}

#[cfg(test)]
mod tests;
