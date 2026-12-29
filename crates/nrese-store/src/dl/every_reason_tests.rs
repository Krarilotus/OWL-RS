//! Spec (theorem PR1, OWL 2 Profiles §4.3; docs/design/owl2-dl.md §10): of a consistent ontology
//! on the rules' route, the rules know every justification of a membership. Each part of it is
//! on the route and consistent too, so they derive the membership from exactly the parts that
//! entail it. The judge is the DL engines: they are asked of parts of the statements until every
//! minimal one that entails the membership is found ([`Asked::every`]), without the rules.

use std::collections::BTreeSet;
use std::sync::Arc;

use nrese_engine::{QuadPattern, ReadModel, Snapshot, TermId};
use nrese_owl::Statement;
use nrese_rdf::{NamedNode, NamedNodeRef, Term};
use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, RuleProgram, UserRules};

use super::cancellation_tests::{Draw, MARK_PREFIXES, nightly};
use crate::dl::entailment::{Entailed, entails};
use crate::dl::explain::HeldBecause;
use crate::dl::source::{ANY, FRESH, StoreTerms, fresh_iri};
use crate::dl::{bounds, consistency, gate};
use crate::reasoning::JustificationMode;
use crate::service::StatementJustification;
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, ReadScope, Requester, SparqlUpdateRequest,
    StoreConfig, StoreService,
};

const EX: &str = "urn:test:";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const CLASSES: [&str; 4] = [":A", ":B", ":C", ":D"];
const PROPERTIES: [&str; 3] = [":p", ":q", ":r"];
const INDIVIDUALS: [&str; 3] = [":a", ":b", ":c"];
const DECLARED: &str = ":A a owl:Class . :B a owl:Class . :C a owl:Class . :D a owl:Class . \
     :p a owl:ObjectProperty . :q a owl:ObjectProperty . :r a owl:ObjectProperty . \
     :u a owl:DatatypeProperty . ";

type Triple = [u64; 3];
/// A set of statements, their terms as an explanation shows them.
type Shown = BTreeSet<[String; 3]>;

fn owl2_dl() -> ReasonerConfig {
    ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
}

/// A store under `owl2-dl` with `data` committed; `None` where the commit is refused. `compact`:
/// what equal names share is kept by one of them.
fn store(data: &str, compact: bool) -> Option<Arc<StoreService>> {
    store_with(owl2_dl(), data, compact)
}

fn store_with(reasoner: ReasonerConfig, data: &str, compact: bool) -> Option<Arc<StoreService>> {
    let config = StoreConfig {
        equality_by_representatives: compact,
        equality_compact: compact,
        ..StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(config).unwrap());
    commit(&store, reasoner, data).then_some(store)
}

/// Commits `data` by a pipeline of its own; whether the commit is taken.
fn commit(store: &Arc<StoreService>, reasoner: ReasonerConfig, data: &str) -> bool {
    let reasoner = Arc::new(ReasonerService::new(reasoner));
    let pipeline = MutationPipeline::new(Arc::clone(store), reasoner);
    let insert = format!("PREFIX rdf: <{RDF}> {MARK_PREFIXES}INSERT DATA {{ {data} }}");
    let command = MutationCommand::Update(SparqlUpdateRequest::new(insert));
    (pipeline.apply(command, &Requester::all(), &MutationTicket::new())).is_ok()
}

/// The modes whose answer is about every justification.
const OF_ALL: [JustificationMode; 4] = [
    JustificationMode::All,
    JustificationMode::Top(2),
    JustificationMode::Core,
    JustificationMode::Union,
];

/// Whether `store`'s version is one the claim speaks of: on the rules' route, and consistent.
fn on_the_route(store: &StoreService) -> bool {
    let snapshot = store.engine().snapshot();
    let view = bounds::view_until(store, &snapshot, None, None);
    let rules = view.and_then(Result::ok).is_some_and(|view| view.rules);
    rules && bounds::rules_prove(&snapshot)
}

/// Whether `s` is in the class `c`, asked of the engines for parts of `snapshot`'s statements.
struct Asked<'a> {
    store: &'a StoreService,
    snapshot: Snapshot,
    membership: Triple,
    /// The declarations, in every part: they carry no logical content.
    declared: Vec<Triple>,
    others: BTreeSet<Triple>,
    /// The judge's own individuals: none after a load, which interns none.
    fresh: Vec<u64>,
    /// The parts asked of.
    tests: usize,
}

/// The parts of one store the engines are asked of at most, before the case is given up.
const PARTS_AT_MOST: usize = 4_000;

impl<'a> Asked<'a> {
    fn of(store: &'a StoreService, s: &str, c: &str) -> Self {
        let snapshot = store.engine().snapshot();
        let held = |iri: &str| {
            let term = snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
            term.map(TermId::raw)
        };
        let id = |iri: &str| held(iri).unwrap_or_else(|| panic!("{iri} is held"));
        let own = |name: &str| id(&name.replacen(':', EX, 1));
        let rdf_type = id(RDF_TYPE);
        let kinds = ["Class", "ObjectProperty", "DatatypeProperty", "Restriction"];
        let kinds = kinds.map(|kind| {
            let iri = format!("{OWL}{kind}");
            (snapshot.lookup(NamedNodeRef::new_unchecked(&iri).into())).map(TermId::raw)
        });
        let every = snapshot.quads_for_pattern_in(ReadModel::Asserted, &ANY);
        let (declared, others): (Vec<Triple>, Vec<Triple>) = every
            .map(|q| [q.subject.raw(), q.predicate.raw(), q.object.raw()])
            .partition(|&[_, p, o]| p == rdf_type && kinds.contains(&Some(o)));
        Self {
            store,
            membership: [own(s), rdf_type, own(c)],
            declared,
            others: others.into_iter().collect(),
            fresh: (0..FRESH).filter_map(|i| held(&fresh_iri(i))).collect(),
            tests: 0,
            snapshot,
        }
    }

    /// Whether `part` entails the membership. A part that breaks a structure off is read
    /// without it, as the whole is read.
    fn entailed(&mut self, part: &BTreeSet<Triple>) -> bool {
        self.tests += 1;
        let statement = |&triple| Statement { triple, graph: 0 };
        let statements: Vec<Statement> = self.declared.iter().chain(part).map(statement).collect();
        let mut ontology = nrese_owl::read(
            &statements,
            &StoreTerms {
                decode: &|id| self.snapshot.decode(id),
                lookup: &|iri| (self.snapshot).lookup(NamedNodeRef::new_unchecked(iri).into()),
            },
        );
        let ids = super::Ids::of(&self.snapshot);
        let axiom = super::ground_axiom(&mut ontology, &self.snapshot, self.membership, ids)
            .expect("a membership in a named class");
        let memory = self.store.explanation_envelope();
        let budget = gate::budget(self.store, None, &memory);
        match entails(&ontology, &axiom, &self.fresh, &budget) {
            Entailed::Yes => true,
            Entailed::No => false,
            // No clash was found, and the part broken off is why no model is told.
            Entailed::Unknown(_) if consistency::left_out(&ontology).is_some() => false,
            Entailed::Unknown(why) => panic!("undecided ({why}): {:?}", self.shown(part)),
        }
    }

    /// Every minimal part that entails the membership (Reiter's hitting-set tree): one is
    /// found, and each other lacks a statement of it. `None` past [`PARTS_AT_MOST`].
    fn every(&mut self) -> Option<BTreeSet<Shown>> {
        let mut found: Vec<BTreeSet<Triple>> = Vec::new();
        let (mut seen, mut open) = (BTreeSet::new(), vec![BTreeSet::new()]);
        while let Some(without) = open.pop() {
            if !seen.insert(without.clone()) {
                continue;
            }
            if self.tests > PARTS_AT_MOST {
                return None;
            }
            let known = found.iter().find(|part| part.is_disjoint(&without));
            let part = match known.cloned() {
                Some(part) => part,
                None => {
                    let mut part: BTreeSet<Triple> =
                        self.others.difference(&without).copied().collect();
                    if !self.entailed(&part) {
                        continue;
                    }
                    for triple in part.clone() {
                        part.remove(&triple);
                        if !self.entailed(&part) {
                            part.insert(triple);
                        }
                    }
                    found.push(part.clone());
                    part
                }
            };
            for triple in part {
                let mut without = without.clone();
                without.insert(triple);
                open.push(without);
            }
        }
        Some(found.iter().map(|part| self.shown(part)).collect())
    }

    fn shown(&self, part: &BTreeSet<Triple>) -> Shown {
        let term = |t: u64| {
            let term = self.snapshot.decode(TermId::from_raw(t));
            nrese_reasoner::engine::decoded(term, t)
        };
        part.iter().map(|triple| triple.map(term)).collect()
    }

    /// What the rules answer to `mode`, their sets and what the answer claims.
    fn by_the_rules(
        &self,
        mode: JustificationMode,
    ) -> Option<(Vec<Shown>, StatementJustification)> {
        let term = |t: u64| self.snapshot.decode(TermId::from_raw(t)).expect("held");
        let [s, p, o] = self.membership.map(term);
        let statement = [s.as_ref(), p.as_ref(), o.as_ref()];
        let program = owl2_dl().materialised_program().expect("a program");
        let answer = (self.store)
            .justify_statement(program, &ReadScope::All, statement, mode)
            .expect("an answer")?;
        let set = |set: &Vec<crate::reasoning::JustifiedStatement>| -> Shown {
            (set.iter())
                .map(|s| [s.subject.clone(), s.predicate.clone(), s.object.clone()])
                .collect()
        };
        Some((answer.sets.iter().map(set).collect(), answer))
    }

    /// Where the rules' `all`, `core` and `union` are told complete and differ from what the
    /// engines find, or aren't told so though the rules know every justification: a line each,
    /// with the sets of `all` and whether they are right. `None` where the engines were asked
    /// too often.
    fn differences(&mut self) -> Option<(Vec<String>, Vec<Shown>, bool)> {
        let every = self.every()?;
        let core = every.iter().cloned().reduce(|a, b| &a & &b);
        let union = every.iter().cloned().reduce(|a, b| &a | &b);
        let one = |set: Option<Shown>| set.into_iter().collect::<BTreeSet<Shown>>();
        let (all, _) = self.by_the_rules(JustificationMode::All).expect("held");
        let known = all.iter().cloned().collect::<BTreeSet<Shown>>() == every;
        let mut wrong = Vec::new();
        for (mode, wanted) in [
            (JustificationMode::All, every),
            (JustificationMode::Core, one(core)),
            (JustificationMode::Union, one(union)),
        ] {
            let (sets, answer) = self.by_the_rules(mode).expect("held");
            let sets: BTreeSet<Shown> = sets.into_iter().collect();
            let complete = answer.claim.complete;
            if complete != known || (complete && sets != wanted) {
                wrong.push(format!(
                    "{mode:?}: {:?}; only the rules {:?}; only the engines {:?}",
                    answer.claim,
                    sets.difference(&wanted).collect::<Vec<_>>(),
                    wanted.difference(&sets).collect::<Vec<_>>()
                ));
            }
        }
        Some((wrong, all, known))
    }
}

/// The memberships of the test's individuals in its classes that the rules hold.
fn memberships(store: &StoreService) -> Vec<(String, String)> {
    let snapshot = store.engine().snapshot();
    let id = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let pattern = QuadPattern {
        predicate: id(RDF_TYPE),
        ..ANY
    };
    let named = |t: TermId| match snapshot.decode(t) {
        Some(Term::NamedNode(node)) => node
            .as_str()
            .strip_prefix(EX)
            .map(|name| format!(":{name}")),
        _ => None,
    };
    let held: BTreeSet<(String, String)> = snapshot
        .quads_for_pattern_in(ReadModel::Materialised, &pattern)
        .filter_map(|q| Some((named(q.subject)?, named(q.object)?)))
        .collect();
    held.into_iter().collect()
}

/// A class of the left side of a subclass axiom in OWL 2 RL.
fn below(draw: &mut Draw) -> String {
    let (c, d) = (draw.pick(&CLASSES), draw.pick(&CLASSES));
    let (p, i, j) = (
        draw.pick(&PROPERTIES),
        draw.pick(&INDIVIDUALS),
        draw.pick(&INDIVIDUALS),
    );
    match draw.below(12) {
        0 => format!("[ a owl:Class ; owl:intersectionOf ( {c} {d} ) ]"),
        1 => format!(
            "[ a owl:Class ; owl:intersectionOf ( {c} [ a owl:Restriction ; owl:onProperty {p} ; \
             owl:someValuesFrom {d} ] ) ]"
        ),
        2 => format!("[ a owl:Class ; owl:unionOf ( {c} {d} ) ]"),
        3 => format!("[ a owl:Class ; owl:oneOf ( {i} {j} ) ]"),
        4 | 5 => {
            format!("[ a owl:Restriction ; owl:onProperty {p} ; owl:someValuesFrom {c} ]")
        }
        6 => format!("[ a owl:Restriction ; owl:onProperty {p} ; owl:hasValue {i} ]"),
        7 => "[ a owl:Restriction ; owl:onProperty :u ; owl:hasValue \"v\" ]".to_owned(),
        _ => c.to_owned(),
    }
}

/// A class of its right side.
fn above(draw: &mut Draw) -> String {
    let (c, d) = (draw.pick(&CLASSES), draw.pick(&CLASSES));
    let (p, i) = (draw.pick(&PROPERTIES), draw.pick(&INDIVIDUALS));
    match draw.below(11) {
        0 => format!("[ a owl:Class ; owl:intersectionOf ( {c} {d} ) ]"),
        10 => format!(
            "[ a owl:Class ; owl:intersectionOf ( {c} [ a owl:Restriction ; owl:onProperty {p} ; \
             owl:hasValue {i} ] ) ]"
        ),
        1 | 2 => format!("[ a owl:Restriction ; owl:onProperty {p} ; owl:allValuesFrom {c} ]"),
        3 => format!("[ a owl:Restriction ; owl:onProperty {p} ; owl:hasValue {i} ]"),
        4 => format!(
            "[ a owl:Restriction ; owl:onProperty {p} ; \
             owl:maxCardinality \"1\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> ]"
        ),
        _ => c.to_owned(),
    }
}

/// Axioms of OWL 2 RL and data over few names, so that memberships have several derivations and
/// names become equal.
fn ontology(draw: &mut Draw) -> String {
    let mut out = DECLARED.to_owned();
    for _ in 0..4 + draw.below(4) {
        let (c, d) = (draw.pick(&CLASSES), draw.pick(&CLASSES));
        let (p, q, r) = (
            draw.pick(&PROPERTIES),
            draw.pick(&PROPERTIES),
            draw.pick(&PROPERTIES),
        );
        out += &match draw.below(20) {
            0..=8 => format!("{} rdfs:subClassOf {} . ", below(draw), above(draw)),
            9 => format!("{c} owl:equivalentClass {d} . "),
            10 => format!(
                "{c} owl:equivalentClass [ a owl:Class ; owl:intersectionOf ( {d} :B ) ] . "
            ),
            11 => format!("{p} rdfs:subPropertyOf {q} . "),
            12 => format!("{p} owl:inverseOf {q} . "),
            13 => format!("{p} rdfs:domain {c} . "),
            14 => format!("{p} rdfs:range {c} . "),
            15 => format!("{p} a owl:FunctionalProperty . "),
            16 => format!("{p} a owl:InverseFunctionalProperty . "),
            17 => format!(
                "{p} a {} . ",
                draw.pick(&["owl:TransitiveProperty", "owl:SymmetricProperty"])
            ),
            18 => format!("{r} owl:propertyChainAxiom ( {p} {q} ) . "),
            _ => format!("{c} owl:hasKey ( {} ) . ", draw.pick(&[":u", ":p"])),
        };
    }
    for _ in 0..3 + draw.below(4) {
        let (i, j) = (draw.pick(&INDIVIDUALS), draw.pick(&INDIVIDUALS));
        out += &match draw.below(9) {
            0..=2 => format!("{i} a {} . ", draw.pick(&CLASSES)),
            3..=6 => format!("{i} {} {j} . ", draw.pick(&PROPERTIES)),
            7 => format!("{i} :u \"v\" . "),
            _ => format!("{i} owl:sameAs {j} . "),
        };
    }
    out
}

/// Random ontologies on the route: for every membership they entail, the rules' `all`, `core`
/// and `union` are what the engines find.
#[test]
fn the_rules_know_every_reason_of_a_membership_on_their_route() {
    let cases = if nightly() { 1_500 } else { 120 };
    let (mut wrong, mut compared, mut given_up) = (Vec::new(), 0, 0);
    let (mut several, mut equal, mut in_part) = (0, 0, 0);
    for case in 0..cases {
        let mut draw = Draw(case);
        let data = ontology(&mut draw);
        let compact = case % 2 == 1;
        let Some(store) = store(&data, compact).filter(|store| on_the_route(store)) else {
            continue;
        };
        let held = memberships(&store);
        if held.is_empty() {
            continue;
        }
        ask_a_query(&store);
        // Every other time the one with the most justifications: few have several.
        let ways = |(s, c): &&(String, String)| {
            let all = Asked::of(&store, s, c).by_the_rules(JustificationMode::All);
            all.map_or(0, |(sets, _)| sets.len())
        };
        let (s, c) = match draw.below(2) {
            0 => held.iter().max_by_key(ways).expect("not empty"),
            _ => &held[draw.below(held.len())],
        };
        let mut asked = Asked::of(&store, s, c);
        let Some((differences, all, known)) = asked.differences() else {
            given_up += 1;
            continue;
        };
        compared += 1;
        in_part += usize::from(!known);
        several += usize::from(all.len() > 1);
        let same_as = format!("{OWL}sameAs");
        let stated = all.iter().flatten().any(|[_, p, o]| {
            *p == same_as
                || o.ends_with("#FunctionalProperty")
                || o.ends_with("#InverseFunctionalProperty")
        });
        equal += usize::from(stated);
        if !differences.is_empty() {
            wrong.push(format!(
                "case {case} (compact {compact}), {s} a {c}: {data}\n{differences:#?}"
            ));
        }
    }
    println!(
        "{compared} compared of {cases}, {several} with several justifications, {equal} by an \
         equality, {in_part} not told for an expression named in part, {given_up} given up, {} \
         different",
        wrong.len()
    );
    assert!(
        wrong.is_empty(),
        "{} different:\n{}",
        wrong.len(),
        wrong.join("\n\n")
    );
    // The draws reach what the claim is about.
    assert!(
        compared * 5 >= cases as usize
            && several * 6 >= compared
            && equal * 20 >= compared
            && in_part > 0,
        "{compared} compared of {cases}, {several} with several, {equal} by an equality, \
         {in_part} in part"
    );
}

/// `items` in a list, each of its cells a named blank node, `tail` after the last.
fn list(name: &str, items: &[String], tail: &str) -> String {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        let next = match i + 1 == items.len() {
            true => tail.to_owned(),
            false => format!("_:{name}{}", i + 1),
        };
        out += &format!("_:{name}{i} rdf:first {item} ; rdf:rest {next} . ");
    }
    out
}

/// Lists longer than one rule takes (`lists::MAX_RULE_MEMBERS`, `eval::MAX_RULE_ATOMS`), which
/// the rules read cell by cell: a justification names the whole list, as the axiom is all of
/// it. The engines take no more than 256 parts either, so here the reasons are known by hand:
/// every statement but the declarations, or, of two ways on from a member, all but the other's.
/// The chain is asked nightly: reasoning over a long one is slow in an unoptimised build.
#[test]
fn a_list_longer_than_a_rule_is_named_whole() {
    let long = 260;
    let items: Vec<String> = (0..long).map(|i| format!(":K{i}")).collect();
    let each = |text: &dyn Fn(usize) -> String| (0..long).map(text).collect::<String>();
    let cells = list("l", &items, "rdf:nil");
    let classes = each(&|i| format!(":K{i} a owl:Class . ")) + &cells;
    let members = each(&|i| format!(":a a :K{i} . "));
    let whole = "[ a owl:Class ; owl:intersectionOf _:l0 ]";
    let mut cases = vec![
        (
            "an intersection, from its parts",
            format!("{classes}{members} {whole} rdfs:subClassOf :D ."),
            vec![],
        ),
        (
            "an intersection, to its parts",
            format!(
                "{classes} :a a :E . :E a owl:Class ; rdfs:subClassOf {whole} . \
                 :K7 rdfs:subClassOf :D . :K250 rdfs:subClassOf :D ."
            ),
            vec!["urn:test:K7", "urn:test:K250"],
        ),
    ];
    if nightly() {
        let properties = each(&|i| format!(":K{i} a owl:ObjectProperty . ")) + &cells;
        let steps = each(&|i| match i + 1 == long {
            true => format!(":n{i} :K{i} :a . "),
            false => format!(":n{i} :K{i} :n{} . ", i + 1),
        });
        let chain = ":p owl:propertyChainAxiom _:l0 ; rdfs:range :D .";
        cases.push(("a chain", format!("{properties}{steps} {chain}"), vec![]));
    }
    for (what, data, ways) in cases {
        let store = store(&format!("{DECLARED}{data}"), false).expect("consistent");
        ask_a_query(&store);
        assert!(on_the_route(&store), "{what}");
        let asked = Asked::of(&store, ":a", ":D");
        let all = asked.shown(&asked.others);
        let without = |way: &str| -> Shown {
            let other = |t: &&[String; 3]| ways.contains(&t[0].as_str()) && t[0] != way;
            all.iter().filter(|t| !other(t)).cloned().collect()
        };
        let wanted: BTreeSet<Shown> = match ways.is_empty() {
            true => BTreeSet::from([all.clone()]),
            false => ways.iter().map(|way| without(way)).collect(),
        };
        let (sets, answer) = asked.by_the_rules(JustificationMode::All).expect("held");
        let sizes: Vec<usize> = sets.iter().map(BTreeSet::len).collect();
        let found: BTreeSet<Shown> = sets.into_iter().collect();
        assert!(found == wanted, "{what}: {sizes:?} of {}", all.len());
        assert!(answer.claim.complete, "{what}: {:?}", answer.claim);
    }
}

/// Lists the rules may read otherwise than one rule per axiom, and equal names: whether each is
/// on the route, and there the rules' answers are the engines'.
#[test]
fn odd_lists_and_equal_names_are_known_whole_on_the_route() {
    let two = [":B".to_owned(), ":C".to_owned()];
    let both = ":a a :B , :C . ";
    let cases: [(&str, (String, bool)); 7] = [
        (
            "names equal within a list",
            (
                "[ a owl:Class ; owl:oneOf ( :a :b :c :e :f ) ] rdfs:subClassOf :D . \
                 :b owl:sameAs :c . :e owl:sameAs :f ."
                    .to_owned(),
                true,
            ),
        ),
        (
            "a list that returns to itself",
            (
                format!(
                    "{both}{} [ a owl:Class ; owl:intersectionOf _:l0 ] rdfs:subClassOf :D .",
                    list("l", &two, "_:l0")
                ),
                false,
            ),
        ),
        (
            "a list with a second way through it",
            (
                format!(
                    "{both}{}{} [ a owl:Class ; owl:intersectionOf _:l0 ] rdfs:subClassOf :D .",
                    list("l", &two, "rdf:nil"),
                    list("l", &two[..1], "rdf:nil")
                ),
                false,
            ),
        ),
        (
            "a list of two axioms",
            (
                format!(
                    "{both}{} [ a owl:Class ; owl:intersectionOf _:l0 ] rdfs:subClassOf :D . \
                     [ a owl:Class ; owl:unionOf _:l0 ] rdfs:subClassOf :D .",
                    list("l", &two, "rdf:nil")
                ),
                false,
            ),
        ),
        (
            "an expression of two axioms",
            (
                format!(
                    "{both}_:x a owl:Class ; owl:intersectionOf ( :B :C ) ; rdfs:subClassOf :D , \
                     :A . :A rdfs:subClassOf :D ."
                ),
                true,
            ),
        ),
        (
            "names equal in two ways",
            (
                ":b a :D . :a owl:sameAs :b , :c . :c owl:sameAs :b . :p a owl:FunctionalProperty . \
                 :c :p :a , :b ."
                    .to_owned(),
                true,
            ),
        ),
        (
            "classes of equal names",
            (
                ":a owl:sameAs :b . :b :p :c . :c owl:sameAs :a . :p rdfs:domain :D ; \
                 rdfs:range :D ."
                    .to_owned(),
                true,
            ),
        ),
    ];
    let mut wrong = Vec::new();
    for (what, (data, route)) in cases {
        for compact in [false, true] {
            let store = store(&format!("{DECLARED}{data}"), compact).expect("consistent");
            let found = on_the_route(&store);
            if found != route {
                wrong.push(format!("{what} (compact {compact}): on the route {found}"));
            }
            if found {
                ask_a_query(&store);
                let mut asked = Asked::of(&store, ":a", ":D");
                match asked.differences() {
                    Some((differences, _, true)) if differences.is_empty() => {}
                    differences => {
                        let told = format!("{what} (compact {compact}): {differences:?}");
                        wrong.push(told.chars().take(4_000).collect());
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Whether one of the reasons in `answer`'s claim holds `text`.
fn says(answer: &StatementJustification, text: &str) -> bool {
    answer
        .claim
        .reasons
        .iter()
        .any(|reason| reason.text.contains(text))
}

/// The rules can do without a statement that OWL 2 DL needs to read the rest: one that defines a
/// class expression, or that shows a property's kind. Their justification then says nothing by
/// itself, so no answer about all of them is told complete. `core` and `union` don't show it, and
/// a second justification may hold what the first leaves out. An expression used whole keeps the
/// word, annotated too. `one` is as before.
#[test]
fn a_justification_that_does_not_stand_alone_keeps_the_word_away() {
    let restriction = "a owl:Restriction ; owl:onProperty :p ; owl:hasValue :t";
    let nested = format!("[ a owl:Class ; owl:intersectionOf ( :D [ {restriction} ] ) ]");
    let shared = format!(
        ":s a _:r , [ a owl:Class ; owl:intersectionOf ( :D _:r ) ] . _:r {restriction} . \
         :p rdfs:domain :D ."
    );
    let used = |more: &str| {
        format!(
            ":o a :A ; :p :s . :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
             owl:allValuesFrom :D {more}] ."
        )
    };
    let kind = ":u rdfs:subPropertyOf :v . :s :u \"one\" . :v rdfs:domain :D . :t :v \"two\" .";
    let cases = [
        ("asserted", format!(":s a {nested} ."), 1, false),
        (
            "in a superclass",
            format!(":s a :A . :A rdfs:subClassOf {nested} ."),
            1,
            false,
        ),
        ("held whole by a second", shared, 2, false),
        (
            "beside a whole one",
            format!(":s a :A , {nested} . :A rdfs:subClassOf :D ."),
            2,
            false,
        ),
        ("a property's kind", kind.to_owned(), 1, false),
        ("used whole", used(""), 1, true),
        (
            "used whole, annotated",
            used("; owl:versionInfo \"v1\" "),
            1,
            true,
        ),
    ];
    let mut wrong = Vec::new();
    for (what, data, sets, told) in cases {
        let store = store(&format!("{DECLARED}{data}"), false).expect("consistent");
        ask_a_query(&store);
        assert!(on_the_route(&store), "{what}");
        let asked = Asked::of(&store, ":s", ":D");
        for mode in OF_ALL.into_iter().chain([JustificationMode::Top(1)]) {
            let (found, answer) = asked.by_the_rules(mode).expect("held");
            if answer.claim.complete != told || says(&answer, "leaves out a statement") == told {
                wrong.push(format!("{what}, {mode:?}: {:?}", answer.claim));
            }
            if mode == JustificationMode::All && found.len() != sets {
                wrong.push(format!("{what}: {found:?}"));
            }
        }
        let one = asked.by_the_rules(JustificationMode::One).expect("held").1;
        assert!(one.claim.complete, "{what}: {:?}", one.claim);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Each statement that defines an expression is needed: whole the set stands alone, and without
/// any one of them it doesn't.
#[test]
fn a_set_stands_alone_with_every_statement_of_its_expressions() {
    let data = ":o a :A ; :p :s . :A rdfs:subClassOf [ a owl:Class ; owl:intersectionOf ( :B \
         [ a owl:Restriction ; owl:onProperty :p ; owl:allValuesFrom :D ] ) ] .";
    let store = store(&format!("{DECLARED}{data}"), false).expect("consistent");
    let asked = Asked::of(&store, ":s", ":D");
    let stands = |snapshot: &Snapshot, set: &[Triple]| {
        crate::dl::explain::stands_alone(snapshot, set, &|| false)
    };
    let whole: Vec<Triple> = asked.others.iter().copied().collect();
    assert!(stands(&asked.snapshot, &whole));
    let blank = |t: u64| TermId::from_raw(t).kind() == nrese_engine::TermKind::BlankNode;
    let defining: Vec<Triple> = whole.iter().copied().filter(|t| blank(t[0])).collect();
    assert_eq!(
        defining.len(),
        7,
        "a link to the list, two cells, a restriction"
    );
    for left_out in defining {
        let part: Vec<Triple> = whole.iter().copied().filter(|t| *t != left_out).collect();
        let named = asked.shown(&BTreeSet::from([left_out]));
        assert!(!stands(&asked.snapshot, &part), "without {named:?}");
    }
}

/// Reading one justification hears its stop at whichever step it comes: beside a name of many
/// types while its declarations are looked for, while the statements are mapped, and after.
#[test]
fn a_stop_while_a_justification_is_read_ends_the_reading() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let types: String = (0..5_000).map(|i| format!(", :T{i} ")).collect();
    let store = store(&format!("{DECLARED}:s a :D {types}."), false).expect("consistent");
    let asked = Asked::of(&store, ":s", ":D");
    let stands = |after: usize| {
        let polls = AtomicUsize::new(0);
        let stop = || polls.fetch_add(1, Ordering::SeqCst) >= after;
        let set = [asked.membership];
        let stands = crate::dl::explain::stands_alone(&asked.snapshot, &set, &stop);
        (stands, polls.load(Ordering::SeqCst))
    };
    let (whole, polls) = stands(usize::MAX);
    assert!(whole, "it stands alone");
    assert!(polls > 3, "asked {polls} times: scan, mapping and profile");
    for after in 0..polls {
        assert!(!stands(after).0, "stopped after {after} of {polls}");
    }
}

/// A stop between two justifications ends the answer, as one within the search does: it isn't
/// told that a justification leaves something out.
#[test]
fn a_stop_between_two_justifications_ends_the_answer() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let data = ":s a :A , :B . :A rdfs:subClassOf :D . :B rdfs:subClassOf :D .";
    let store = store(&format!("{DECLARED}{data}"), false).expect("consistent");
    let asked = Asked::of(&store, ":s", ":D");
    let program = owl2_dl().materialised_program().expect("a program");
    let none = TermId::from_raw(u64::MAX >> 1);
    let program = crate::reasoning::Program::compile(&program, &|term| {
        asked.snapshot.lookup(term).unwrap_or(none)
    });
    let looked = AtomicUsize::new(0);
    let stands = |_: &[Triple]| looked.fetch_add(1, Ordering::SeqCst) < usize::MAX;
    for (mode, stops) in [
        (JustificationMode::All, true),
        (JustificationMode::Core, true),
        (JustificationMode::All, false),
    ] {
        looked.store(0, Ordering::SeqCst);
        let stop = || stops && looked.load(Ordering::SeqCst) > 0;
        let answer = nrese_reasoner::engine::justify_fact_until(
            &program,
            &asked.snapshot,
            asked.membership,
            mode,
            None,
            Some(&stands),
            &stop,
        );
        assert_eq!(answer.is_none(), stops, "{mode:?}");
        let sets = if stops { 1 } else { 2 };
        assert_eq!(looked.load(Ordering::SeqCst), sets, "{mode:?}");
    }
}

/// Equal names copied into a list can be read in more ways than are compiled each; past those
/// one name stands for its position, and a justification without the equality is missed. The
/// search says that it was cut, under `owl2-rl` too.
#[test]
fn a_list_of_many_equal_names_is_told_cut() {
    let pairs = 1..=4;
    let names: String = pairs.clone().map(|i| format!(" :a{i} :b{i}")).collect();
    let equal: String = pairs
        .map(|i| format!(":a{i} owl:sameAs :b{i} . "))
        .collect();
    let data =
        format!("{DECLARED}[ a owl:Class ; owl:oneOf ( :s{names} ) ] rdfs:subClassOf :D . {equal}");
    // One position with as many names: each is tried, so nothing is missed.
    let firsts: String = (0..64).map(|i| format!(", :s{i} ")).collect();
    let one = format!("{DECLARED}:D owl:oneOf _:c . _:c rdf:rest rdf:nil ; rdf:first :s {firsts}.");
    let mut wrong = Vec::new();
    for (mode, data, cut) in [
        (ReasoningMode::Owl2Dl, &data, true),
        (ReasoningMode::Owl2Rl, &data, true),
        (ReasoningMode::Owl2Rl, &one, false),
    ] {
        let config = ReasonerConfig::for_mode(mode);
        let program = config.materialised_program().expect("a program");
        let store = store_with(config, data, false).expect("consistent");
        ask_a_query(&store);
        let [s, p, o] = [
            ":s".replacen(':', EX, 1),
            RDF_TYPE.to_owned(),
            ":D".replacen(':', EX, 1),
        ]
        .map(NamedNode::new_unchecked);
        let statement = [s.as_ref().into(), p.as_ref().into(), o.as_ref().into()];
        for asked in OF_ALL.into_iter().chain([JustificationMode::One]) {
            let answer = (store.justify_statement(&program, &ReadScope::All, statement, asked))
                .expect("an answer")
                .expect("held");
            let said = says(&answer, "could not finish enumerating");
            if answer.claim.complete == cut || said != cut || says(&answer, "leaves out") {
                wrong.push(format!("{mode:?}, {asked:?}: {:?}", answer.claim));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The word is about the version read: a program without user rules, asked with over a version
/// that has some (they were put in meanwhile), gets no word of that version; nor does a program
/// with some that names no mode, over a version without.
#[test]
fn a_program_of_before_the_user_rules_gets_no_word() {
    let rules = "@prefix : <urn:test:> . { ?x a :A } => { ?x a :D } .";
    let rules = Arc::new(UserRules::n3("own", rules).expect("rules"));
    let with_rules = owl2_dl()
        .with_rules(Some(Arc::clone(&rules)))
        .expect("rules beside a mode");
    let store = store_with(with_rules, &format!("{DECLARED}:s a :A , :D ."), false).expect("taken");
    ask_a_query(&store);
    let asked = Asked::of(&store, ":s", ":D");
    for mode in OF_ALL {
        let answer = asked.by_the_rules(mode).expect("held").1;
        assert!(!answer.claim.complete, "{mode:?}: {:?}", answer.claim);
    }
    let program = RuleProgram::new(Some(Ruleset::Owl2Rl), Some(rules)).expect("a program");
    let store = store_with(owl2_dl(), &format!("{DECLARED}:s a :A , :D ."), false).expect("taken");
    ask_a_query(&store);
    let [s, p, o] =
        [format!("{EX}s"), RDF_TYPE.to_owned(), format!("{EX}D")].map(NamedNode::new_unchecked);
    let statement = [s.as_ref().into(), p.as_ref().into(), o.as_ref().into()];
    for mode in OF_ALL {
        let answer = (store.justify_statement(&program, &ReadScope::All, statement, mode))
            .expect("an answer")
            .expect("held");
        assert!(!answer.claim.complete, "{mode:?}: {:?}", answer.claim);
    }
}

/// `dl.consistency = off` (docs/ops/config-reference.md): every answer says that the consistency
/// is unknown, and says it first: beside a search that was cut, and where the engines alone find
/// the justification.
#[test]
fn with_the_consistency_unchecked_the_answer_says_so() {
    let store = Arc::new(
        StoreService::new(StoreConfig {
            dl: crate::DlConfig {
                consistency: crate::DlConsistency::Off,
                ..crate::DlConfig::default()
            },
            ..StoreConfig::in_memory()
        })
        .expect("a store"),
    );
    assert!(commit(&store, owl2_dl(), DECLARED));
    // Off the route too, where the word stays away for that as well.
    let off = ":U rdfs:subClassOf [ a owl:Class ; owl:unionOf ( :B :C ) ] .";
    // More derivations than one fact's are collected.
    let many: String = (0..300)
        .map(|i| format!(":s a :W{i} . :W{i} rdfs:subClassOf :D . "))
        .collect();
    let by_engines = ":t a [ a owl:Class ; owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
         :C rdfs:subClassOf :D .";
    let program = owl2_dl().materialised_program().expect("a program");
    let steps = [
        (":s a :A . :A rdfs:subClassOf :D .", ":s", false),
        (off, ":s", false),
        (by_engines, ":t", false),
        (many.as_str(), ":s", true),
    ];
    for (data, subject, cut) in steps {
        assert!(commit(&store, owl2_dl(), data));
        ask_a_query(&store);
        let asked = Asked::of(&store, subject, ":D");
        let term = |t: u64| asked.snapshot.decode(TermId::from_raw(t)).expect("held");
        let [s, p, o] = asked.membership.map(term);
        let statement = [s.as_ref(), p.as_ref(), o.as_ref()];
        for mode in OF_ALL {
            let (scope, mode) = (&ReadScope::All, Some(mode));
            let held = store.explain_held(program.clone(), scope, statement, mode);
            let claim = match held.expect("an answer").expect("held") {
                HeldBecause::Justified(answer) => answer.claim,
                HeldBecause::Dl(answer) => answer.claim,
                HeldBecause::Rules(_) => unreachable!("justifications were asked for"),
            };
            let told: Vec<&str> = claim.reasons.iter().map(|r| r.text.as_str()).collect();
            let first = told[0].contains("consistency under OWL 2 DL isn't known");
            let says_cut = told.iter().any(|why| why.contains("could not finish"));
            assert!(
                !claim.complete && first && says_cut == cut,
                "{subject}, {mode:?}: {claim:?}"
            );
        }
    }
}

/// Where a condition is missing the word stays away: OWL 2 DL may have a justification that the
/// rules don't know, and the answer says that, or that the consistency isn't known, not that
/// nobody has looked yet. Off the route `all` is `sound-only`, also where, by chance, nothing is
/// missing.
#[test]
fn without_one_of_its_conditions_the_word_stays_away() {
    let named = |name: &str| NamedNode::new_unchecked(name.replacen(':', EX, 1));
    let a = |class: NamedNode| [named(":s"), NamedNode::new_unchecked(RDF_TYPE), class];
    let plain = ":s a :A . :A rdfs:subClassOf :D . ";
    let rules = "@prefix : <urn:test:> . { ?x a :A } => { ?x a :B } .";
    let rules = Arc::new(UserRules::n3("own", rules).expect("rules"));
    let with_rules = owl2_dl()
        .with_rules(Some(rules))
        .expect("rules beside a mode");
    let individual = NamedNode::new_unchecked(format!("{OWL}NamedIndividual"));
    let cases = [
        (
            "off the route, a second way by a union",
            owl2_dl(),
            ":s a [ a owl:Class ; owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
             :C rdfs:subClassOf :D .",
            a(named(":D")),
        ),
        (
            "off the route, no other way",
            owl2_dl(),
            ":A rdfs:subClassOf [ a owl:Class ; owl:unionOf ( :B :C ) ] .",
            a(named(":D")),
        ),
        (
            "an import not loaded",
            owl2_dl(),
            ":o a owl:Ontology ; owl:imports :absent .",
            a(named(":D")),
        ),
        (
            "a literal of no value",
            owl2_dl(),
            ":s :u \"x\"^^<http://www.w3.org/2001/XMLSchema#integer> .",
            a(named(":D")),
        ),
        ("user rules", with_rules, "", a(named(":D"))),
        (
            "a class of OWL's own",
            owl2_dl(),
            ":s a owl:NamedIndividual .",
            a(individual),
        ),
        (
            "no membership",
            owl2_dl(),
            ":s :p :t . :p rdfs:subPropertyOf :q .",
            [named(":s"), named(":q"), named(":t")],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, reasoner, data, [s, p, o]) in cases {
        let program = reasoner.materialised_program().expect("a program");
        let data = format!("{DECLARED}{plain}{data}");
        let store = store_with(reasoner, &data, false).expect("taken");
        ask_a_query(&store);
        let statement = [s.as_ref().into(), p.as_ref().into(), o.as_ref().into()];
        for mode in OF_ALL {
            let answer = (store.justify_statement(&program, &ReadScope::All, statement, mode))
                .expect("an answer")
                .expect("held");
            let listed = matches!(mode, JustificationMode::All | JustificationMode::Top(_));
            let why = match what {
                "a literal of no value" => "ill-typed literal",
                _ => "beyond those given",
            };
            let beyond = says(&answer, why);
            if answer.claim.complete || answer.claim.sound != listed || !beyond {
                wrong.push(format!("{what}, {mode:?}: {:?}", answer.claim));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Nor is it told of data the rules find inconsistent, which entail every statement in more ways
/// than the rules list. A commit refuses such data; a bulk load takes them, held in quarantine.
#[test]
fn beside_a_contradiction_the_word_stays_away() {
    let dir = tempfile::tempdir().expect("a folder");
    let data = ":s a :A . :A rdfs:subClassOf :D . :x a :B , :C . :B owl:disjointWith :C .";
    let store = opened(&dir.path().join("store"));
    load(&store, dir.path(), data);
    ask_a_query(&store);
    assert!(!on_the_route(&store), "the rules find no contradiction");
    let asked = Asked::of(&store, ":s", ":D");
    let answer = asked.by_the_rules(JustificationMode::All).expect("held").1;
    assert!(!answer.claim.complete, "{:?}", answer.claim);
}

/// A store in the folder `at`, whether it is new or holds one, with `owl2-dl`'s rules registered.
fn opened(at: &std::path::Path) -> Arc<StoreService> {
    let store = Arc::new(StoreService::new(StoreConfig::on_disk(at)).expect("a store"));
    let reasoner = Arc::new(ReasonerService::new(owl2_dl()));
    let _registers = MutationPipeline::new(Arc::clone(&store), reasoner);
    store
}

/// Loads `data` past the commits, by a file in `dir`, and reasons over them.
fn load(store: &StoreService, dir: &std::path::Path, data: &str) {
    let file = dir.join("data.ttl");
    let prefixes = "@prefix : <urn:test:> . @prefix owl: <http://www.w3.org/2002/07/owl#> . \
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .";
    std::fs::write(&file, format!("{prefixes} {DECLARED}{data}")).expect("written");
    let load = crate::BulkLoadRequest {
        files: vec![file],
        replace: false,
        graph: crate::GraphTarget::DefaultGraph,
        invalid: None,
    };
    store.bulk_load(&load).expect("loaded");
    let program = owl2_dl().materialised_program().expect("a program");
    store.rematerialise(program).expect("reasoned");
}

/// A query with reasoning, which finds out what the version holds for its own word.
fn ask_a_query(store: &StoreService) {
    let ask = format!("{MARK_PREFIXES}ASK {{ ?x a :D }}");
    let prepared = store
        .prepare_query(&crate::SparqlQueryRequest::all(ask))
        .expect("a query");
    let never = crate::CancellationToken::new();
    store
        .run_query_reporting(&prepared, &never, Vec::new(), |_, _| None)
        .expect("an answer");
}

/// What `store`'s version has of the two things a query looks for: the route, and a literal of
/// no value.
fn looked_for(store: &StoreService) -> (bool, bool) {
    use crate::service::{Certificate, PublicationBasis};
    let snapshot = store.engine().snapshot();
    let ill_typed = Certificate::of(&snapshot).and_then(Certificate::known_ill_typed);
    (
        PublicationBasis::upper(&snapshot).is_some(),
        ill_typed.is_some(),
    )
}

/// Asking for reasons costs no more than the list: after a load or a start nobody knows yet
/// whether the rules know them all, and the answer says so and looks for nothing. A query or a
/// commit finds it out for itself, and then the word is there.
#[test]
fn after_a_load_or_a_start_the_word_waits_for_a_query_or_a_commit() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut wrong = Vec::new();
    for started in [false, true] {
        for by_query in [false, true] {
            let what = format!("started {started}, by a query {by_query}");
            let dir = tempfile::tempdir().expect("a folder");
            let at = dir.path().join("store");
            let mut store = opened(&at);
            load(
                &store,
                dir.path(),
                ":s a :A , :B . :A rdfs:subClassOf :D . :B rdfs:subClassOf :D .",
            );
            if started {
                drop(store);
                store = opened(&at);
            }
            let views = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&views);
            bounds::seam::set(
                &store.dl().bounds,
                bounds::seam::Point::Eligible,
                move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                },
            );
            // A load may have looked at the literals itself; the route nobody has asked for.
            let had = looked_for(&store);
            assert!(!had.0, "{what}: the route is known already");
            let asked = Asked::of(&store, ":s", ":D");
            for mode in OF_ALL {
                let claim = asked.by_the_rules(mode).expect("held").1.claim;
                let reasons: Vec<&str> = claim.reasons.iter().map(|r| r.text.as_str()).collect();
                let said = reasons == [crate::dl::explain::NOT_YET];
                if claim.complete || !said {
                    wrong.push(format!("{what}, {mode:?}, before: {claim:?}"));
                }
            }
            let one = asked.by_the_rules(JustificationMode::One).expect("held").1;
            assert!(one.claim.complete, "{what}: {:?}", one.claim);
            let has = (views.load(Ordering::SeqCst), looked_for(&store));
            if has != (0, had) {
                wrong.push(format!("{what}: asking made {had:?} {has:?}"));
            }
            if by_query {
                ask_a_query(&store);
                assert_eq!(
                    views.load(Ordering::SeqCst),
                    1,
                    "{what}: a query builds a view"
                );
            } else {
                assert!(commit(&store, owl2_dl(), ":x a :A"), "{what}");
            }
            // An unfired hook would fire for another store at this one's address.
            bounds::seam::set(&store.dl().bounds, bounds::seam::Point::Eligible, || {});
            let asked = Asked::of(&store, ":s", ":D");
            for mode in OF_ALL.into_iter().chain([JustificationMode::One]) {
                let claim = asked.by_the_rules(mode).expect("held").1.claim;
                if !(claim.complete && claim.sound) {
                    wrong.push(format!("{what}, {mode:?}, after: {claim:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
