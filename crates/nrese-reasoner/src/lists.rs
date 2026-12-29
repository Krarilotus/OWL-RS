//! List axioms compiled to fixed-arity rules (reasoner-v2 design §3.2, step 3).
//!
//! OWL 2 RL rules over RDF lists (`prp-spo2`, `prp-key`, `cls-int1/2`, `cls-uni`, `cls-oo`,
//! `scm-int`, `scm-uni`, `cax-adc`, `eq-diff2/3`, `prp-adp`) can't be written as fixed rules.
//! Instead each list axiom in the data becomes rules of its own arity. A chain of length
//! n becomes one n-atom rule, and an intersection one rule per direction. That removes
//! the `rdf:first`/`rdf:rest` helper rules that generic rulesets need.
//!
//! Every walk to `rdf:nil` supplies one `rdf:first` and one `rdf:rest` per cell.
//! The reader grounds short walks directly and uses fixed-arity rules per cell
//! where the walks are too large or cyclic. A head with no walk is diagnosed.
//!
//! Lists of any length are instantiated. The pairwise axioms (`owl:AllDifferent`,
//! `owl:AllDisjointClasses`, `owl:AllDisjointProperties`) would need a rule per pair, so
//! their lists longer than [`PAIRWISE_MEMBERS`] become one rule per kind of axiom whose
//! [`Guard::SameList`] asks an index which members share a walk. The index stores
//! linear walks by member and other graphs by reachability between positions.
//! The rule encoder's bounds select a form;
//! they leave no accepting walk unread.
//! In Direct Semantics mode, lists supplied only by rule conclusions keep every pair.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::ir::{Atom, Guard, Head, ListPairs, OWL, RDF, Rule, Term, Vocabulary};
use super::representatives::EqualityClasses;

mod per_cell;
pub(crate) use per_cell::{Predicates, TableKind, internal, table_kind};

/// Read access to facts for instantiation.
pub trait Facts {
    /// Objects of `(subject, predicate, ?)`.
    fn objects(&self, subject: u64, predicate: u64) -> Vec<u64>;
    /// `(subject, object)` pairs of `(?, predicate, ?)`.
    fn pairs(&self, predicate: u64) -> Vec<(u64, u64)>;

    fn stopped(&self) -> bool {
        false
    }
}

/// The vocabulary ids the list rules use.
#[derive(Clone, PartialEq, Eq)]
pub struct ListVocabulary {
    rdf_type: u64,
    first: u64,
    rest: u64,
    nil: u64,
    same_as: u64,
    sub_class_of: u64,
    property_chain_axiom: u64,
    has_key: u64,
    intersection_of: u64,
    union_of: u64,
    one_of: u64,
    members: u64,
    distinct_members: u64,
    all_disjoint_classes: u64,
    all_disjoint_properties: u64,
    all_different: u64,
    /// The blank nodes' ids, when keys bind named individuals only.
    named_keys: Option<(u64, u64)>,
    canonical_disjoints: bool,
}

impl ListVocabulary {
    /// Keys that bind no individual whose id is in `blank_nodes` (`owl2-dl`).
    pub fn named_keys(mut self, blank_nodes: Option<(u64, u64)>) -> Self {
        self.named_keys = blank_nodes;
        self
    }

    pub(crate) fn canonical_disjoints(mut self, canonical: bool) -> Self {
        self.canonical_disjoints = canonical;
        self
    }

    pub(crate) fn uses_written_disjoints(&self) -> bool {
        self.canonical_disjoints
    }

    pub fn new(vocabulary: &mut impl Vocabulary) -> Self {
        let mut rdf = |local: &str| vocabulary.iri(&format!("{RDF}{local}"));
        let (rdf_type, first, rest, nil) = (rdf("type"), rdf("first"), rdf("rest"), rdf("nil"));
        let mut owl = |local: &str| vocabulary.iri(&format!("{OWL}{local}"));
        Self {
            rdf_type,
            first,
            rest,
            nil,
            same_as: owl("sameAs"),
            sub_class_of: vocabulary.iri("http://www.w3.org/2000/01/rdf-schema#subClassOf"),
            property_chain_axiom: vocabulary.iri(&format!("{OWL}propertyChainAxiom")),
            has_key: vocabulary.iri(&format!("{OWL}hasKey")),
            intersection_of: vocabulary.iri(&format!("{OWL}intersectionOf")),
            union_of: vocabulary.iri(&format!("{OWL}unionOf")),
            one_of: vocabulary.iri(&format!("{OWL}oneOf")),
            members: vocabulary.iri(&format!("{OWL}members")),
            distinct_members: vocabulary.iri(&format!("{OWL}distinctMembers")),
            all_disjoint_classes: vocabulary.iri(&format!("{OWL}AllDisjointClasses")),
            all_disjoint_properties: vocabulary.iri(&format!("{OWL}AllDisjointProperties")),
            all_different: vocabulary.iri(&format!("{OWL}AllDifferent")),
            named_keys: None,
            canonical_disjoints: false,
        }
    }

    /// `rdf:nil`, where every list ends.
    pub(crate) fn nil(&self) -> u64 {
        self.nil
    }

    /// The vocabulary as named by a fact source that has renamed equal terms.
    pub(crate) fn projected(&self, named: impl Fn(u64) -> u64) -> Option<Self> {
        let vocabulary = Self {
            rdf_type: named(self.rdf_type),
            first: named(self.first),
            rest: named(self.rest),
            nil: named(self.nil),
            same_as: named(self.same_as),
            sub_class_of: named(self.sub_class_of),
            property_chain_axiom: named(self.property_chain_axiom),
            has_key: named(self.has_key),
            intersection_of: named(self.intersection_of),
            union_of: named(self.union_of),
            one_of: named(self.one_of),
            members: named(self.members),
            distinct_members: named(self.distinct_members),
            all_disjoint_classes: named(self.all_disjoint_classes),
            all_disjoint_properties: named(self.all_disjoint_properties),
            all_different: named(self.all_different),
            named_keys: self.named_keys,
            canonical_disjoints: self.canonical_disjoints,
        };
        (vocabulary != *self).then_some(vocabulary)
    }

    /// The predicates of the axioms over a list: each one [`compile`] reads.
    fn axioms(&self) -> [u64; 7] {
        [
            self.property_chain_axiom,
            self.has_key,
            self.intersection_of,
            self.union_of,
            self.one_of,
            self.members,
            self.distinct_members,
        ]
    }

    pub(crate) fn is_list_predicate(&self, p: u64) -> bool {
        p == self.first || p == self.rest || self.axioms().contains(&p)
    }

    pub(crate) fn reads_predicate(&self, p: u64) -> bool {
        p == self.rdf_type || self.is_list_predicate(p)
    }

    pub(crate) fn may_derive(
        &self,
        [_, predicate, object]: [u64; 3],
        exists: impl Fn([Option<u64>; 3]) -> bool,
    ) -> bool {
        (predicate == self.same_as && exists([None, Some(self.has_key), None]))
            || (predicate == self.rdf_type
                && exists([Some(object), Some(self.intersection_of), None]))
            || exists([Some(predicate), Some(self.property_chain_axiom), None])
    }

    /// Whether `fact` is list structure or a list axiom: the facts [`instantiate`] reads.
    pub fn is_list_fact(&self, [_, p, o]: [u64; 3]) -> bool {
        self.is_list_predicate(p)
            || (p == self.rdf_type
                && [
                    self.all_disjoint_classes,
                    self.all_disjoint_properties,
                    self.all_different,
                ]
                .contains(&o))
    }

    fn nil_is_cell(&self, facts: &dyn Facts) -> bool {
        !facts.objects(self.nil, self.first).is_empty()
            && !facts.objects(self.nil, self.rest).is_empty()
    }

    pub(crate) fn leaves_out(&self, facts: &impl Facts) -> bool {
        let nil_is_cell = std::cell::OnceCell::new();
        self.axioms().into_iter().any(|p| {
            facts.pairs(p).into_iter().any(|(_, head)| {
                let nil_is_cell = *nil_is_cell.get_or_init(|| self.nil_is_cell(facts));
                if !nil_is_cell && let Some(linear) = self.linear_list(facts, head) {
                    return linear.is_err();
                }
                self.accepting_cells(facts, head).is_err()
            })
        })
    }

    /// Walks of the enumerated form, or the accepting cells of the other form.
    fn list(
        &self,
        facts: &dyn Facts,
        head: u64,
        nil_is_cell: bool,
        kind: ListKind,
    ) -> Result<List, ListProblem> {
        if !nil_is_cell && let Some(linear) = self.linear_list(facts, head) {
            let walks = linear?;
            if kind.fits(&walks, self.same_as) {
                return Ok(List::Walks(walks, None));
            }
            return self.accepting_cells(facts, head).map(List::Cells);
        }
        let cells = self.accepting_cells(facts, head)?;
        if let Some((walks, cut)) = self.enumerate(facts, &cells, head, kind)
            && kind.fits(&walks, self.same_as)
        {
            let extra_members = (cut && matches!(kind, ListKind::Intersection)).then_some(cells);
            return Ok(List::Walks(walks, extra_members));
        }
        Ok(List::Cells(cells))
    }

    /// The one walk when every cell has exactly one first and one rest. In this
    /// case a broken cell or a repeated node also decides the whole reading.
    fn linear_list(
        &self,
        facts: &dyn Facts,
        head: u64,
    ) -> Option<Result<Vec<Variant>, ListProblem>> {
        let (mut members, mut used) = (Vec::new(), Vec::<[u64; 3]>::new());
        let mut node = head;
        while node != self.nil {
            if facts.stopped() {
                return Some(Err(ListProblem::Malformed { node }));
            }
            if used.iter().step_by(2).any(|t| t[0] == node) {
                return Some(Err(ListProblem::Cycle { node }));
            }
            let firsts = facts.objects(node, self.first);
            let rests = facts.objects(node, self.rest);
            if firsts.is_empty() || rests.is_empty() {
                return Some(Err(ListProblem::Malformed { node }));
            }
            let ([first], [rest]) = (firsts.as_slice(), rests.as_slice()) else {
                return None;
            };
            members.push(*first);
            used.extend([[node, self.first, *first], [node, self.rest, *rest]]);
            node = *rest;
        }
        Some(Ok(vec![(members, used)]))
    }

    /// Read the graph reachable from this head, then follow its incoming edges
    /// back from nil. A cell without a first cannot supply an incoming edge.
    fn accepting_cells(
        &self,
        facts: &dyn Facts,
        head: u64,
    ) -> Result<HashMap<u64, Cell>, ListProblem> {
        let mut cells = HashMap::new();
        let mut incoming = HashMap::<u64, Vec<u64>>::new();
        let mut pending = vec![head];
        while let Some(node) = pending.pop() {
            if facts.stopped() {
                return Err(ListProblem::Malformed { node: head });
            }
            if cells.contains_key(&node) {
                continue;
            }
            let firsts = facts.objects(node, self.first);
            let rests = if firsts.is_empty() {
                Vec::new()
            } else {
                facts.objects(node, self.rest)
            };
            for &rest in &rests {
                incoming.entry(rest).or_default().push(node);
                pending.push(rest);
            }
            cells.insert(node, Cell { firsts, rests });
        }

        let mut accepting = HashSet::from([self.nil]);
        pending.push(self.nil);
        while let Some(node) = pending.pop() {
            if facts.stopped() {
                return Err(ListProblem::Malformed { node: head });
            }
            for cell in incoming.remove(&node).into_iter().flatten() {
                if accepting.insert(cell) {
                    pending.push(cell);
                }
            }
        }
        if !accepting.contains(&head) {
            return Err(first_problem(&cells, head));
        }
        cells.retain(|node, cell| {
            cell.rests.retain(|rest| accepting.contains(rest));
            accepting.contains(node)
        });
        Ok(cells)
    }

    fn enumerate(
        &self,
        facts: &dyn Facts,
        cells: &HashMap<u64, Cell>,
        head: u64,
        kind: ListKind,
    ) -> Option<(Vec<Variant>, bool)> {
        let conjunctive = matches!(kind, ListKind::Key | ListKind::Intersection);
        // An outgoing accepting edge from nil lets a walk return there.
        let mut cut = !cells[&self.nil].rests.is_empty();
        if !conjunctive && cut {
            return None;
        }
        // Count attempted prefixes and back edges. A densely connected graph may
        // have very few exits. A walk that reaches nil gives back the steps of
        // its path, so only dead ends use up the allowance; at most
        // MAX_VARIANTS walks do, and their copies are bounded the same way.
        let mut work_left = cells
            .values()
            .fold(cells.len(), |n, cell| {
                n.saturating_add(cell.firsts.len())
                    .saturating_add(cell.rests.len())
            })
            .saturating_mul(8);
        let mut variants = Vec::new();
        let (mut members, mut used) = (Vec::new(), Vec::new());
        let mut active = HashSet::from([head]);
        // Each frame is a cell and the next combination of first and rest at it.
        let mut stack = vec![(head, 0, 0)];
        while let Some((node, first, rest)) = stack.last_mut() {
            work_left = work_left.checked_sub(1)?;
            if facts.stopped() {
                return None;
            }
            let cell = &cells[&*node];
            if *node == self.nil && !members.is_empty() {
                if variants.len() == MAX_VARIANTS || members.len() > kind.member_limit() {
                    return None;
                }
                // Each cell of the path is entered and left once, and so is nil.
                work_left = work_left.saturating_add(2 * (members.len() + 1));
                variants.push((members.clone(), used.clone()));
            } else if let Some(&member) = cell.firsts.get(*first)
                && let Some(&next) = cell.rests.get(*rest)
            {
                *rest += 1;
                if *rest == cell.rests.len() {
                    *first += 1;
                    *rest = 0;
                }
                if next != self.nil && !active.insert(next) {
                    if !conjunctive {
                        return None;
                    }
                    cut = true;
                    continue;
                }
                members.push(member);
                used.extend([[*node, self.first, member], [*node, self.rest, next]]);
                stack.push((next, 0, 0));
                continue;
            }
            active.remove(node);
            stack.pop();
            members.pop();
            used.truncate(2 * members.len());
        }
        Some((variants, cut))
    }

    fn each_member(
        &self,
        facts: &dyn Facts,
        cells: &HashMap<u64, Cell>,
        head: u64,
        mut emit: impl FnMut(u64, Vec<[u64; 3]>),
    ) {
        for (&node, cell) in cells {
            if facts.stopped() {
                return;
            }
            if let Some(mut prefix) = self.path(facts, cells, head, node, false)
                && let Some(suffix) = self.path(facts, cells, node, self.nil, true)
            {
                let offset = prefix.len();
                prefix.extend(suffix);
                for &member in &cell.firsts {
                    if facts.stopped() {
                        return;
                    }
                    prefix[offset][2] = member;
                    emit(member, prefix.clone());
                }
            }
        }
    }

    /// A walk of at least two positions can choose `member` at every cell.
    fn single_member_walk(
        &self,
        facts: &dyn Facts,
        cells: &HashMap<u64, Cell>,
        head: u64,
        member: u64,
    ) -> bool {
        if !cells[&head].firsts.contains(&member) {
            return false;
        }
        let mut pending = cells[&head].rests.clone();
        let mut visited = HashSet::new();
        while let Some(node) = pending.pop() {
            if facts.stopped() {
                return false;
            }
            let cell = &cells[&node];
            if visited.insert(node) && cell.firsts.contains(&member) {
                if cell.rests.contains(&self.nil) {
                    return true;
                }
                pending.extend(&cell.rests);
            }
        }
        false
    }

    /// One path as first/rest premises, including a first at each position.
    fn path(
        &self,
        facts: &dyn Facts,
        cells: &HashMap<u64, Cell>,
        from: u64,
        to: u64,
        nonempty: bool,
    ) -> Option<Vec<[u64; 3]>> {
        if from == to && !nonempty {
            return Some(Vec::new());
        }
        let mut parent = HashMap::from([(from, from)]);
        let mut pending = std::collections::VecDeque::from([from]);
        while let Some(node) = pending.pop_front() {
            if facts.stopped() {
                return None;
            }
            for &next in &cells[&node].rests {
                if next == to {
                    let mut path = Vec::new();
                    let (mut prev, mut end) = (node, to);
                    loop {
                        path.extend([
                            [prev, self.rest, end],
                            [prev, self.first, cells[&prev].firsts[0]],
                        ]);
                        if prev == from {
                            path.reverse();
                            return Some(path);
                        }
                        end = prev;
                        prev = parent[&prev];
                    }
                }
                if let std::collections::hash_map::Entry::Vacant(entry) = parent.entry(next) {
                    entry.insert(node);
                    pending.push_back(next);
                }
            }
        }
        None
    }
}

struct Cell {
    firsts: Vec<u64>,
    rests: Vec<u64>,
}

enum List {
    /// Short walks, with a cell graph when cutting cycles or nil continuations
    /// can omit members from the outward rules of an intersection.
    Walks(Vec<Variant>, Option<HashMap<u64, Cell>>),
    Cells(HashMap<u64, Cell>),
}

/// With no walk to nil, every branch fails. Report the first failure in the
/// same order as when reading all the walks, including the offending cell.
fn first_problem(cells: &HashMap<u64, Cell>, mut node: u64) -> ListProblem {
    let mut seen = HashSet::new();
    while seen.insert(node) {
        match cells[&node].rests.first() {
            Some(&rest) => node = rest,
            None => return ListProblem::Malformed { node },
        }
    }
    ListProblem::Cycle { node }
}

/// A member sequence of a list, with the facts its path uses.
type Variant = (Vec<u64>, Vec<[u64; 3]>);

#[derive(Clone, Copy)]
enum ListKind {
    Chain,
    Key,
    Intersection,
    Union,
    Pairwise,
}

impl ListKind {
    fn fits(self, walks: &[Variant], same_as: u64) -> bool {
        walks
            .iter()
            .all(|(walk, _)| walk.len() <= self.member_limit())
            && (!matches!(self, Self::Chain)
                || walks.iter().fold(0usize, |sum, (walk, _)| {
                    let diagonals = walk.iter().filter(|&&member| member == same_as).count();
                    sum.saturating_add(1usize.checked_shl(diagonals as u32).unwrap_or(usize::MAX))
                }) <= MAX_VARIANTS)
    }

    fn member_limit(self) -> usize {
        match self {
            Self::Chain => MAX_RULE_MEMBERS,
            Self::Key => MAX_KEY_MEMBERS,
            Self::Intersection => crate::eval::MAX_RULE_ATOMS,
            Self::Pairwise | Self::Union => usize::MAX,
        }
    }
}

/// The most accepting walks compiled as ordinary rules for one list axiom.
pub const MAX_VARIANTS: usize = 64;

/// Lists of pairwise axioms up to this length become a rule per pair; longer ones are
/// checked through a [`super::ir::ListIndex`] (an implementation choice, not a limit).
pub const PAIRWISE_MEMBERS: usize = 100;

/// The most properties of a chain or a key that one rule can hold (its variables are
/// numbered by `u8`).
pub const MAX_RULE_MEMBERS: usize = 250;

/// The most properties of a key that one rule can hold: its rule has two atoms per property
/// and two more, and a rule's atoms are numbered by `u8`.
pub const MAX_KEY_MEMBERS: usize = 127;

/// Why a list axiom wasn't instantiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ListProblem {
    /// `node` lacks `rdf:first` or `rdf:rest` (the list doesn't end at `rdf:nil`).
    Malformed { node: u64 },
    /// The list returns to `node`.
    Cycle { node: u64 },
}

impl ListProblem {
    /// A stable name for reports of heads with no accepting walk.
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Malformed { .. } => "malformed-list",
            Self::Cycle { .. } => "cyclic-list",
        }
    }

    /// The node the problem is at, if one.
    pub const fn node(self) -> Option<u64> {
        match self {
            Self::Malformed { node } | Self::Cycle { node } => Some(node),
        }
    }
}

/// A list axiom the reasoner skipped: its rules are missing from the closure. Lists are
/// never truncated, so this is the whole effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ListDiagnostic {
    /// The OWL 2 RL rules the axiom feeds (`prp-spo2`, `cls-int`, …).
    pub rules: &'static str,
    /// The axiom `(subject predicate head)`; `head` starts the list.
    pub subject: u64,
    pub predicate: u64,
    pub head: u64,
    pub problem: ListProblem,
}

impl ListDiagnostic {
    /// A sentence for reports, with `term` rendering ids.
    pub fn describe(&self, term: &dyn Fn(u64) -> String) -> String {
        let problem = match self.problem {
            ListProblem::Malformed { node } => {
                format!("node {} has no rdf:first or no rdf:rest", term(node))
            }
            ListProblem::Cycle { node } => format!("the list returns to node {}", term(node)),
        };
        format!(
            "{} {} {} skipped ({}): {problem}",
            term(self.subject),
            term(self.predicate),
            term(self.head),
            self.rules
        )
    }
}

fn v(n: usize) -> Term {
    Term::Var(u8::try_from(n).expect("list rules stay below 256 variables"))
}

fn c(id: u64) -> Term {
    Term::Const(id)
}

fn rule(name: &str, body: Vec<Atom>, guards: Vec<Guard>, head: Head) -> Rule {
    Rule {
        name: name.to_owned(),
        body,
        guards,
        head,
        source: None,
    }
}

/// An equality operand may use the diagonal even when no other atom binds its
/// individual. Bind that individual at any position in an RDF fact.
fn diagonal(predicate: Term) -> impl Iterator<Item = Rule> {
    (0..3).map(move |position| {
        let mut occurrence = [v(1), v(2), v(3)];
        occurrence[position] = v(0);
        rule(
            "prp-spo2",
            vec![Atom(occurrence)],
            vec![],
            Head::Facts(vec![Atom([v(0), predicate, v(0)])]),
        )
    })
}

/// Turns one list axiom (its subject and members) into rules.
type MakeRules<'a> = dyn FnMut(u64, &[u64], &mut Vec<Rule>) + 'a;

/// The rules for every list axiom in `facts`, plus diagnostics for malformed lists.
pub fn instantiate(
    vocabulary: &ListVocabulary,
    facts: &impl Facts,
) -> (Vec<Rule>, Vec<ListDiagnostic>) {
    let (rules, _, diagnostics) = instantiate_with_premises(vocabulary, facts);
    (rules, diagnostics)
}

/// [`instantiate`], with the facts each rule comes from (its premises): the axiom, the
/// list path's `rdf:first`/`rdf:rest` facts, and the axiom node's `rdf:type` facts for
/// `owl:members` / `owl:distinctMembers` axioms.
pub fn instantiate_with_premises(
    vocabulary: &ListVocabulary,
    facts: &impl Facts,
) -> (Vec<Rule>, Vec<Vec<[u64; 3]>>, Vec<ListDiagnostic>) {
    let (rules, premises, diagnostics, _) = compile(
        vocabulary,
        facts,
        &mut Predicates::default(),
        RuleKind::All,
        None,
    );
    (rules, premises, diagnostics)
}

#[derive(Clone, Copy)]
pub(crate) enum RuleKind {
    All,
    Inference,
    Consistency,
}

/// The rules, their premises, the lists left out, and the member lists of the
/// `owl:AllDisjointProperties` axioms read (one per axiom, for the check by data value,
/// `engine::datatypes::disjoint_values`).
pub(crate) type ListRules = (
    Vec<Rule>,
    Vec<Vec<[u64; 3]>>,
    Vec<ListDiagnostic>,
    Vec<Vec<u64>>,
);

pub(crate) struct WrittenLists<'a> {
    pub vocabulary: &'a ListVocabulary,
    pub facts: &'a dyn Facts,
    pub projection: Option<&'a EqualityClasses>,
}

pub(crate) fn compile(
    voc: &ListVocabulary,
    facts: &dyn Facts,
    predicates: &mut Predicates,
    rule_kind: RuleKind,
    written: Option<WrittenLists<'_>>,
) -> ListRules {
    #[cfg(test)]
    crate::witness::add(crate::witness::Site::ListGrounding, 1);
    let mut rules = Vec::new();
    let mut premises: Vec<Vec<[u64; 3]>> = Vec::new();
    let mut diagnostics: Vec<ListDiagnostic> = Vec::new();
    let mut disjoint_properties: Vec<Vec<u64>> = Vec::new();
    let nil_is_cell = std::cell::OnceCell::new();
    let long = std::cell::RefCell::new(Long::default());
    let projection = written.as_ref().and_then(|written| written.projection);
    let project = |term| projection.map_or(term, |classes| classes.representative(term));
    let mut lists = {
        let (premises, diagnostics, long) = (&mut premises, &mut diagnostics, &long);
        move |predicate, name, kind, rules: &mut Vec<Rule>, make: &mut MakeRules| {
            debug_assert!(voc.is_list_fact([0, predicate, 0]), "read, not a list fact");
            match (rule_kind, kind) {
                (RuleKind::Inference, ListKind::Pairwise)
                | (
                    RuleKind::Consistency,
                    ListKind::Chain | ListKind::Key | ListKind::Intersection | ListKind::Union,
                ) => return,
                _ => {}
            }
            let written = written
                .as_ref()
                .filter(|_| matches!(kind, ListKind::Pairwise) && voc.uses_written_disjoints());
            let asserted = written.into_iter().flat_map(|w| {
                let p = if predicate == voc.members {
                    w.vocabulary.members
                } else {
                    w.vocabulary.distinct_members
                };
                w.facts
                    .pairs(p)
                    .into_iter()
                    .map(move |pair| (pair, Some(w)))
            });
            let inferred = facts.pairs(predicate).into_iter().map(|pair| (pair, None));
            // A written list takes priority over equality copies of its operands.
            let mut covered = HashSet::new();
            let written_nil = std::cell::OnceCell::new();
            for ((subject, head), written) in asserted.chain(inferred) {
                if facts.stopped() {
                    return;
                }
                let (reader, vocabulary, nil) = written.map_or((facts, voc, &nil_is_cell), |w| {
                    (w.facts, w.vocabulary, &written_nil)
                });
                let subject = if written.is_some() {
                    project(subject)
                } else {
                    subject
                };
                let axiom = [
                    subject,
                    predicate,
                    if written.is_some() {
                        project(head)
                    } else {
                        head
                    },
                ];
                if written.is_none() && covered.contains(&axiom) {
                    continue;
                }
                let nil_is_cell = *nil.get_or_init(|| vocabulary.nil_is_cell(reader));
                let list = match vocabulary.list(reader, head, nil_is_cell, kind) {
                    Ok(list) => list,
                    Err(_) if written.is_some() => continue,
                    Err(problem) => {
                        diagnostics.push(ListDiagnostic {
                            rules: name,
                            subject,
                            predicate,
                            head,
                            problem,
                        });
                        continue;
                    }
                };
                let classes = if matches!(kind, ListKind::Pairwise) {
                    facts.objects(subject, voc.rdf_type)
                } else {
                    Vec::new()
                };
                if written.is_some() {
                    covered.insert(axiom);
                }
                let mut make_walk = |members: &[u64], mut used: Vec<[u64; 3]>, unary: bool| {
                    let before = rules.len();
                    make(subject, members, rules);
                    if unary
                        && rules
                            .get(before)
                            .is_some_and(|rule| rule.name == "cls-int1")
                    {
                        rules.remove(before);
                    }
                    used.push(axiom);
                    for class in [
                        voc.all_disjoint_classes,
                        voc.all_disjoint_properties,
                        voc.all_different,
                    ] {
                        if classes.contains(&class) {
                            used.push([subject, voc.rdf_type, class]);
                        }
                    }
                    debug_assert!(rules[before..].iter().all(Rule::fits));
                    for _ in before..rules.len() {
                        premises.push(used.clone());
                    }
                };
                // Whether a member's one walk ([`ListVocabulary::each_member`]) can leave another
                // way to it out: some cell has several members or ways on, but for a list of one
                // position, from whose head the only way is to nil, where the walk ends.
                let one_of_several = |cells: &HashMap<u64, Cell>| {
                    let only_nil = |cell: &Cell| cell.rests.iter().all(|&rest| rest == voc.nil);
                    let one_position = only_nil(&cells[&head]) && cells[&voc.nil].rests.is_empty();
                    let several = |cell: &Cell| cell.firsts.len() > 1 || cell.rests.len() > 1;
                    !one_position && cells.values().any(several)
                };
                match list {
                    List::Walks(walks, extra_members) => {
                        let mut seen = HashSet::new();
                        for (mut members, used) in walks {
                            if written.is_some()
                                && members.windows(2).any(|pair| pair[0] != pair[1])
                            {
                                let mut distinct = HashSet::new();
                                members.retain(|&member| distinct.insert(member));
                            }
                            if written.is_some() && projection.is_some() {
                                members
                                    .iter_mut()
                                    .for_each(|member| *member = project(*member));
                            }
                            if extra_members.is_some() {
                                seen.extend(members.iter().copied());
                            }
                            make_walk(&members, used, false);
                        }
                        if let Some(cells) = extra_members {
                            if one_of_several(&cells) {
                                predicates.narrowed.insert(axiom);
                            }
                            voc.each_member(facts, &cells, head, |member, used| {
                                if seen.insert(member) {
                                    make_walk(&[member], used, true);
                                }
                            });
                        }
                    }
                    List::Cells(cells) => {
                        if matches!(kind, ListKind::Union | ListKind::Intersection) {
                            if one_of_several(&cells) {
                                predicates.narrowed.insert(axiom);
                            }
                            voc.each_member(facts, &cells, head, |member, used| {
                                make_walk(&[member], used, true);
                            });
                        }
                        if matches!(kind, ListKind::Pairwise) {
                            let kinds: Vec<_> = [
                                voc.all_disjoint_classes,
                                voc.all_different,
                                voc.all_disjoint_properties,
                                voc.all_different,
                            ]
                            .into_iter()
                            .enumerate()
                            .filter(|&(i, class)| {
                                classes.contains(&class)
                                    && (i == 3) == (predicate == voc.distinct_members)
                            })
                            .collect();
                            if kinds.is_empty() {
                                continue;
                            }
                            let mut nodes: Vec<_> = cells.keys().copied().collect();
                            nodes.sort_unstable();
                            let ids: HashMap<_, _> = nodes.iter().copied().zip(0..).collect();
                            let edges: Vec<_> = nodes
                                .iter()
                                .map(|node| {
                                    cells[node].rests.iter().map(|rest| ids[rest]).collect()
                                })
                                .collect();
                            let members = nodes.iter().enumerate().flat_map(|(id, node)| {
                                let cell = &cells[node];
                                cell.firsts
                                    .iter()
                                    .copied()
                                    .filter(move |_| !cell.rests.is_empty())
                                    .map(move |member| (member, id))
                            });
                            let Some(mut pairs) =
                                ListPairs::new(&edges, members, || facts.stopped())
                            else {
                                return;
                            };
                            let mut repeats = HashSet::new();
                            for member in pairs.repeated() {
                                if facts.stopped() {
                                    return;
                                }
                                if written.is_none()
                                    || vocabulary.single_member_walk(reader, &cells, head, member)
                                {
                                    repeats.insert(project(member));
                                }
                            }
                            if written.is_some() && projection.is_some() {
                                pairs.project(&project, &mut repeats, &|| facts.stopped());
                            }
                            let mut repeats: Vec<_> = repeats.into_iter().collect();
                            repeats.sort_unstable();
                            for member in repeats {
                                make_walk(&[member, member], Vec::new(), false);
                            }
                            let pairs = Arc::new(pairs);
                            let mut long = long.borrow_mut();
                            for (i, class) in kinds {
                                long.indexes[i].add_graph(Arc::clone(&pairs));
                                long.premises[i].extend([axiom, [subject, voc.rdf_type, class]]);
                            }
                        }
                        if matches!(kind, ListKind::Chain)
                            && let Some(cell) = cells
                                .get(&head)
                                .filter(|cell| cell.firsts.contains(&subject))
                        {
                            for &rest in &cell.rests {
                                if cells.get(&rest).is_some_and(|tail| {
                                    tail.firsts.contains(&subject) && tail.rests.contains(&voc.nil)
                                }) {
                                    make_walk(
                                        &[subject, subject],
                                        vec![
                                            [head, voc.first, subject],
                                            [head, voc.rest, rest],
                                            [rest, voc.first, subject],
                                            [rest, voc.rest, voc.nil],
                                        ],
                                        false,
                                    );
                                }
                            }
                        }
                        if matches!(
                            kind,
                            ListKind::Chain | ListKind::Key | ListKind::Intersection
                        ) {
                            per_cell::compile(
                                voc,
                                kind,
                                axiom,
                                &cells,
                                predicates,
                                &|| facts.stopped(),
                                |rule, used| {
                                    rules.push(rule);
                                    premises.push(used);
                                },
                            );
                        }
                    }
                }
            }
        }
    };
    let ty = voc.rdf_type;
    // prp-spo2: (x0 p1 x1) … (x(n-1) pn xn) -> (x0 p xn)
    lists(
        voc.property_chain_axiom,
        "prp-spo2",
        ListKind::Chain,
        &mut rules,
        &mut |p, chain, rules| {
            if chain.is_empty() {
                return;
            }
            let diagonals = chain.iter().filter(|&&q| q == voc.same_as).count();
            for mut mask in 0..1usize << diagonals {
                let mut body = Vec::new();
                for &q in chain {
                    if q == voc.same_as {
                        let reflexive = mask & 1 != 0;
                        mask >>= 1;
                        if reflexive {
                            continue;
                        }
                    }
                    let i = body.len();
                    body.push(Atom([v(i), c(q), v(i + 1)]));
                }
                if body.is_empty() {
                    rules.extend(diagonal(c(p)));
                } else {
                    let last = v(body.len());
                    rules.push(rule(
                        "prp-spo2",
                        body,
                        vec![],
                        Head::Facts(vec![Atom([v(0), c(p), last])]),
                    ));
                }
            }
        },
    );
    // prp-key: two instances of c agreeing on every key property are the same.
    lists(
        voc.has_key,
        "prp-key",
        ListKind::Key,
        &mut rules,
        &mut |class, keys, rules| {
            if keys.is_empty() || keys.contains(&voc.same_as) {
                return;
            }
            let (x, y) = (v(0), v(1));
            let mut body = vec![Atom([x, c(ty), c(class)]), Atom([y, c(ty), c(class)])];
            for (i, &p) in keys.iter().enumerate() {
                body.push(Atom([x, c(p), v(i + 2)]));
                body.push(Atom([y, c(p), v(i + 2)]));
            }
            let mut guards = vec![Guard::NotEqual(x, y)];
            // Under the Direct Semantics: no blank node as an instance or a value.
            if let Some((low, high)) = voc.named_keys {
                guards.extend((0..keys.len() + 2).map(|i| Guard::NotIn(v(i), low, high)));
            }
            rules.push(rule(
                "prp-key",
                body,
                guards,
                Head::Facts(vec![Atom([x, c(voc.same_as), y])]),
            ));
        },
    );
    // cls-int1, cls-int2, scm-int
    lists(
        voc.intersection_of,
        "cls-int",
        ListKind::Intersection,
        &mut rules,
        &mut |class, members, rules| {
            // With no members, cls-int1 has no atom to bind the instance.
            if members.is_empty() {
                return;
            }
            let body = members
                .iter()
                .map(|&ci| Atom([v(0), c(ty), c(ci)]))
                .collect();
            rules.push(rule(
                "cls-int1",
                body,
                vec![],
                Head::Facts(vec![Atom([v(0), c(ty), c(class)])]),
            ));
            for &ci in members {
                rules.push(rule(
                    "cls-int2",
                    vec![Atom([v(0), c(ty), c(class)])],
                    vec![],
                    Head::Facts(vec![Atom([v(0), c(ty), c(ci)])]),
                ));
                rules.push(rule(
                    "scm-int",
                    vec![],
                    vec![],
                    Head::Facts(vec![Atom([c(class), c(voc.sub_class_of), c(ci)])]),
                ));
            }
        },
    );
    // cls-uni, scm-uni
    lists(
        voc.union_of,
        "cls-uni",
        ListKind::Union,
        &mut rules,
        &mut |class, members, rules| {
            for &ci in members {
                rules.push(rule(
                    "cls-uni",
                    vec![Atom([v(0), c(ty), c(ci)])],
                    vec![],
                    Head::Facts(vec![Atom([v(0), c(ty), c(class)])]),
                ));
                rules.push(rule(
                    "scm-uni",
                    vec![],
                    vec![],
                    Head::Facts(vec![Atom([c(ci), c(voc.sub_class_of), c(class)])]),
                ));
            }
        },
    );
    // cls-oo: every listed individual is an instance.
    lists(
        voc.one_of,
        "cls-oo",
        ListKind::Union,
        &mut rules,
        &mut |class, members, rules| {
            let heads = members
                .iter()
                .map(|&y| Atom([c(y), c(ty), c(class)]))
                .collect();
            rules.push(rule("cls-oo", vec![], vec![], Head::Facts(heads)));
        },
    );
    // cax-adc, eq-diff2, prp-adp: pairwise over `members`, by the type of the axiom node.
    let typed = |node: u64, class: u64| {
        debug_assert!(voc.is_list_fact([node, ty, class]), "read, not a list fact");
        facts.objects(node, ty).contains(&class)
    };
    // The premise that makes two members of an AllDifferent axiom inconsistent: `a sameAs b`,
    // or, when the list names one individual twice, the axiom itself (`a sameAs a` holds by
    // eq-ref, which isn't materialised).
    let different_members = |a: u64, b: u64, node: u64| {
        if a == b {
            Atom([c(node), c(ty), c(voc.all_different)])
        } else {
            Atom([c(a), c(voc.same_as), c(b)])
        }
    };
    // Long lists of the pairwise axioms, by kind: their members indexed, and the axioms'
    // type facts (the rules' schema premises).
    lists(
        voc.members,
        "cax-adc, prp-adp, eq-diff2",
        ListKind::Pairwise,
        &mut rules,
        &mut |node, members, rules| {
            if typed(node, voc.all_disjoint_properties) {
                disjoint_properties.push(members.to_vec());
            }
            if members.len() > PAIRWISE_MEMBERS {
                let mut long = long.borrow_mut();
                for (index, kind) in [
                    voc.all_disjoint_classes,
                    voc.all_different,
                    voc.all_disjoint_properties,
                ]
                .into_iter()
                .enumerate()
                {
                    if typed(node, kind) {
                        long.indexes[index].add(members);
                        long.premises[index].push([node, ty, kind]);
                        if index == 1 {
                            duplicates(members, node, voc, rules, "eq-diff2");
                        }
                        // A class or property it names twice, which the index pairs with no
                        // other: the rule a short list makes of that pair.
                        for &a in &repeated(members) {
                            if index == 0 {
                                let body =
                                    vec![Atom([v(0), c(ty), c(a)]), Atom([v(0), c(ty), c(a)])];
                                rules.push(rule("cax-adc", body, vec![], Head::Inconsistent));
                            }
                            if index == 2 {
                                let body = vec![Atom([v(0), c(a), v(1)]), Atom([v(0), c(a), v(1)])];
                                rules.push(rule("prp-adp", body, vec![], Head::Inconsistent));
                            }
                        }
                    }
                }
                return;
            }
            for (i, &a) in members.iter().enumerate() {
                for &b in &members[i + 1..] {
                    if typed(node, voc.all_disjoint_classes) {
                        rules.push(rule(
                            "cax-adc",
                            vec![Atom([v(0), c(ty), c(a)]), Atom([v(0), c(ty), c(b)])],
                            vec![],
                            Head::Inconsistent,
                        ));
                    }
                    if typed(node, voc.all_different) {
                        rules.push(rule(
                            "eq-diff2",
                            vec![different_members(a, b, node)],
                            vec![],
                            Head::Inconsistent,
                        ));
                    }
                    if typed(node, voc.all_disjoint_properties) {
                        rules.push(rule(
                            "prp-adp",
                            vec![Atom([v(0), c(a), v(1)]), Atom([v(0), c(b), v(1)])],
                            vec![],
                            Head::Inconsistent,
                        ));
                    }
                }
            }
        },
    );
    lists(
        voc.distinct_members,
        "eq-diff3",
        ListKind::Pairwise,
        &mut rules,
        &mut |node, members, rules| {
            if !typed(node, voc.all_different) {
                return;
            }
            if members.len() > PAIRWISE_MEMBERS {
                let mut long = long.borrow_mut();
                long.indexes[3].add(members);
                long.premises[3].push([node, ty, voc.all_different]);
                duplicates(members, node, voc, rules, "eq-diff3");
                return;
            }
            for (i, &a) in members.iter().enumerate() {
                for &b in &members[i + 1..] {
                    rules.push(rule(
                        "eq-diff3",
                        vec![different_members(a, b, node)],
                        vec![],
                        Head::Inconsistent,
                    ));
                }
            }
        },
    );
    // One rule per kind of long axiom, its pairs checked by the index.
    let long = long.into_inner();
    let [classes, different, properties, distinct] = long.indexes;
    let shared = super::ir::SharedListIndex::new;
    let mut native = |name: &str, body: Vec<Atom>, x: Term, y: Term, index, used: Vec<[u64; 3]>| {
        rules.push(rule(
            name,
            body,
            vec![Guard::NotEqual(x, y), Guard::SameList(x, y, shared(index))],
            Head::Inconsistent,
        ));
        premises.push(used);
    };
    let [p_classes, p_different, p_properties, p_distinct] = long.premises;
    if !classes.is_empty() {
        native(
            "cax-adc",
            vec![Atom([v(0), c(ty), v(1)]), Atom([v(0), c(ty), v(2)])],
            v(1),
            v(2),
            classes,
            p_classes,
        );
    }
    for (index, used, name) in [
        (different, p_different, "eq-diff2"),
        (distinct, p_distinct, "eq-diff3"),
    ] {
        if !index.is_empty() {
            native(
                name,
                vec![Atom([v(0), c(voc.same_as), v(1)])],
                v(0),
                v(1),
                index,
                used,
            );
        }
    }
    if !properties.is_empty() {
        native(
            "prp-adp",
            vec![Atom([v(0), v(1), v(2)]), Atom([v(0), v(3), v(2)])],
            v(1),
            v(3),
            properties,
            p_properties,
        );
    }
    (rules, premises, diagnostics, disjoint_properties)
}

/// The long lists of the pairwise axioms ([`PAIRWISE_MEMBERS`]): disjoint classes,
/// different individuals (`owl:members`), disjoint properties, different individuals
/// (`owl:distinctMembers`); their indexes and the axioms' type facts.
#[derive(Default)]
struct Long {
    indexes: [super::ir::ListIndex; 4],
    premises: [Vec<[u64; 3]>; 4],
}

/// A long `owl:AllDifferent` list that names an individual twice is inconsistent by
/// itself (`a sameAs a` holds by eq-ref, which isn't materialised): the axiom's rule.
/// The members `members` names more than once, each once.
fn repeated(members: &[u64]) -> Vec<u64> {
    let mut seen = std::collections::HashSet::new();
    let mut twice: Vec<u64> = (members.iter().copied())
        .filter(|&m| !seen.insert(m))
        .collect();
    twice.sort_unstable();
    twice.dedup();
    twice
}

fn duplicates(members: &[u64], node: u64, voc: &ListVocabulary, rules: &mut Vec<Rule>, name: &str) {
    let mut seen = std::collections::HashSet::new();
    for &member in members {
        if !seen.insert(member) {
            rules.push(rule(
                name,
                vec![Atom([c(node), c(voc.rdf_type), c(voc.all_different)])],
                vec![],
                Head::Inconsistent,
            ));
            return;
        }
    }
}
