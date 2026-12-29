//! Spec (`StatementJustification::complete`; docs/ops/http-api.md, `/explain`): an answer about
//! every justification is told `complete` only where none is missing. The lists are drawn as RDF
//! allows them and OWL doesn't write them: cells with several members or ways on, and `rdf:nil`
//! with a member and a rest of its own (docs/spec/reasoning-semantics.md, "List limits").
//!
//! The judge knows nothing of the reasoner's lists: it closes parts of the statements by the
//! rule table ([`oracle`]) and takes the smallest that give the fact.

use std::collections::{BTreeMap, BTreeSet};

use nrese_rdf::NamedNode;
use nrese_reasoner::rulesets::Ruleset;
use nrese_store::reasoning::JustificationMode;
use nrese_store::{ReadScope, StoreService};

use crate::{
    Facts, Triple,
    generator::{self, Write, rows},
    judges,
    oracle::{self, Datatypes},
    triple,
};

const NIL: &str = "rdf:nil";
/// The kinds of answer that speak of every justification.
const OF_ALL: [JustificationMode; 4] = [
    JustificationMode::All,
    JustificationMode::Top(2),
    JustificationMode::Core,
    JustificationMode::Union,
];

/// What the rule table gives from the parts of some statements, a part as the bits of their
/// places; each is closed once.
struct Parts {
    statements: Vec<Triple>,
    closed: BTreeMap<u32, Facts>,
}

impl Parts {
    fn of(statements: &Facts) -> Self {
        assert!(statements.len() < 16, "few enough to ask about their parts");
        Self {
            statements: statements.iter().cloned().collect(),
            closed: BTreeMap::new(),
        }
    }

    fn whole(&self) -> u32 {
        (1 << self.statements.len()) - 1
    }

    fn part(&self, bits: u32) -> Facts {
        let held = |&(place, _): &(usize, &Triple)| bits >> place & 1 == 1;
        let statements = self.statements.iter().enumerate().filter(held);
        statements.map(|(_, statement)| statement.clone()).collect()
    }

    fn gives(&mut self, bits: u32, fact: &Triple) -> bool {
        let part = self.part(bits);
        let closed = || oracle::evaluate(&part, Datatypes::Standard).facts;
        (self.closed.entry(bits).or_insert_with(closed)).contains(fact)
    }

    /// Every smallest part that gives `fact`, which all of them do. Each part is asked about but
    /// those of one that doesn't give it: less gives no more.
    fn every(&mut self, fact: &Triple) -> BTreeSet<Facts> {
        let (mut seen, mut every) = (BTreeSet::new(), BTreeSet::new());
        let mut open = vec![self.whole()];
        while let Some(bits) = open.pop() {
            if !seen.insert(bits) {
                continue;
            }
            let places = 0..self.statements.len();
            let less = places.filter(|place| bits >> place & 1 == 1);
            let less: Vec<u32> = less.map(|place| bits & !(1 << place)).collect();
            let giving: Vec<u32> = (less.into_iter())
                .filter(|&less| self.gives(less, fact))
                .collect();
            if giving.is_empty() {
                every.insert(self.part(bits));
            }
            open.extend(giving);
        }
        every
    }
}

/// The store's justifications of `fact`, and whether it calls them complete; `None` where it
/// doesn't hold it.
fn told(
    store: &StoreService,
    fact: &Triple,
    mode: JustificationMode,
) -> Option<(Vec<Facts>, bool)> {
    let [s, p, o] = (fact.each_ref()).map(|name| NamedNode::new_unchecked(judges::iri(name)));
    let fact = [s.as_ref().into(), p.as_ref().into(), o.as_ref().into()];
    let answer = store
        .justify_statement(Ruleset::Owl2Rl, &ReadScope::All, fact, mode)
        .expect("an answer")?;
    let named = |iri: &String| judges::compact_iri(iri);
    let sets = answer.sets.iter().map(|set| {
        let statements = set.iter();
        statements
            .map(|s| [&s.subject, &s.predicate, &s.object].map(named))
            .collect()
    });
    Some((sets.collect(), answer.complete))
}

/// Whether `sets` answer `mode`, where `every` is every justification.
fn right(mode: JustificationMode, sets: &[Facts], every: &BTreeSet<Facts>) -> bool {
    let one = |set: Option<Facts>| sets.len() == 1 && set.as_ref() == sets.first();
    match mode {
        JustificationMode::Core => one(every.iter().cloned().reduce(|a, b| &a & &b)),
        JustificationMode::Union => one(every.iter().cloned().reduce(|a, b| &a | &b)),
        JustificationMode::Top(k) => {
            let mut sizes: Vec<usize> = every.iter().map(Facts::len).collect();
            sizes.sort_unstable();
            sizes.truncate(k);
            sets.iter().all(|set| every.contains(set))
                && sets.iter().map(Facts::len).eq(sizes)
                && sets.iter().collect::<BTreeSet<_>>().len() == sets.len()
        }
        _ => sets.iter().cloned().collect::<BTreeSet<_>>() == *every,
    }
}

/// The `types` that lean on a list: its rules give them from the other types that hold, or they
/// follow from one that is given so. Every reason of such a fact is known only once every way
/// through the list was tried, even where the fact is stated: with `ex:C` the intersection of a
/// list with `ex:A`, `ex:s a ex:A` gives `ex:s a ex:C`, which gives it back. The statement is the
/// only reason if no other way gives `ex:s a ex:C` without it.
fn leaning(statements: &Facts, types: &Facts) -> Facts {
    let of_a_list = |[_, p, _]: &Triple| {
        let defines = ["owl:oneOf", "owl:unionOf", "owl:intersectionOf"].contains(&p.as_str());
        defines || p == "rdf:first" || p == "rdf:rest"
    };
    let (lists, rest): (Facts, Facts) = statements.iter().cloned().partition(of_a_list);
    let rest: Facts = (rest.into_iter())
        .filter(|[_, p, _]| p != "rdf:type")
        .collect();
    let closed = |facts: Facts| oracle::evaluate(&facts, Datatypes::Standard).facts;
    let given = types.iter().filter(|fact| {
        let others = types.iter().filter(|other| other[2] != fact[2]);
        closed(lists.iter().chain(others).cloned().collect()).contains(*fact)
    });
    let follow = given.flat_map(|fact| closed(rest.iter().chain([fact]).cloned().collect()));
    follow.filter(|fact| types.contains(fact)).collect()
}

/// What the answers were found to be, a line for each that isn't right and told so.
#[derive(Default)]
struct Found {
    /// Told complete, and it isn't.
    wrong: Vec<String>,
    /// All there, and not told complete, though the fact leans on no list ([`leaning`]).
    lost: Vec<String>,
    /// As before, where it does: a search that can't try every way may say so.
    lost_by_a_list: Vec<String>,
    asked: usize,
    several: usize,
    /// Of facts that lean on no list.
    free: usize,
    /// All there, and told complete.
    told: usize,
}

impl Found {
    /// Asks for each of the facts about the drawn names, by each way of keeping equal names.
    fn judge(&mut self, what: &str, statements: &Facts) {
        let mut parts = Parts::of(statements);
        let model = oracle::evaluate(statements, Datatypes::Standard);
        if model.inconsistent {
            return;
        }
        let ours = |name: &String| name.starts_with("ex:");
        let watched = |[s, p, o]: &&Triple| ours(s) && p == "rdf:type" && ours(o);
        let watched: Facts = model.facts.iter().filter(watched).cloned().collect();
        let leaning = leaning(statements, &watched);
        let watched: Vec<_> = (watched.iter())
            .map(|fact| (fact, parts.every(fact)))
            .collect();
        for &equality in judges::MODES {
            let write = Write {
                insert: statements.iter().cloned().collect(),
                ..Write::default()
            };
            let store = judges::open(equality, None);
            let pipeline = judges::pipeline(&store, nrese_reasoner::ReasoningMode::Owl2Rl);
            assert!(judges::apply(&pipeline, &write), "{what}: consistent");
            for (fact, every) in &watched {
                for mode in OF_ALL {
                    let Some((sets, complete)) = told(&store, fact, mode) else {
                        continue;
                    };
                    let right = right(mode, &sets, every);
                    self.asked += 1;
                    self.several += usize::from(every.len() > 1);
                    self.free += usize::from(!leaning.contains(*fact));
                    self.told += usize::from(right && complete);
                    if right == complete {
                        continue;
                    }
                    let line = format!(
                        "{what}\t{equality}\t{}\t{mode:?}\tcomplete {complete}, right {right}\t\
                         told {sets:?}\tevery {every:?}\tof {statements:?}",
                        fact.join(" ")
                    );
                    match complete {
                        true => self.wrong.push(line),
                        false if leaning.contains(*fact) => self.lost_by_a_list.push(line),
                        false => self.lost.push(line),
                    }
                }
            }
        }
    }

    fn finish(self, cases: usize) {
        for (word, lines) in [
            ("WRONG", &self.wrong),
            ("LOST", &self.lost),
            ("LOST BY A LIST", &self.lost_by_a_list),
        ] {
            for line in lines {
                println!("{word}\t{line}");
            }
        }
        println!(
            "{cases} cases, {} answers, {} of facts with several justifications, {} of facts that \
             lean on no list, {} right and told so: {} wrong, {} lost, {} lost by a list",
            self.asked,
            self.several,
            self.free,
            self.told,
            self.wrong.len(),
            self.lost.len(),
            self.lost_by_a_list.len()
        );
        assert!(self.several > 0, "a fact with several justifications");
        assert!(
            self.wrong.is_empty() && self.lost.is_empty(),
            "{} told complete that aren't, {} complete that aren't told so",
            self.wrong.len(),
            self.lost.len()
        );
    }
}

/// A class `ex:C` by a list of one to three cells, what else the list's own statement says, and
/// members of the classes in it.
fn drawn(seed: u64) -> Facts {
    let mut pick = generator::rng(seed);
    let mut out = Facts::new();
    let mut say = |s: &str, p: &str, o: &str| {
        out.insert(triple([s, p, o]));
    };
    let by = [
        "owl:oneOf",
        "owl:oneOf",
        "owl:unionOf",
        "owl:intersectionOf",
    ][pick(4)];
    let members = match by {
        "owl:oneOf" => ["ex:s", "ex:o", "ex:x", "ex:y"],
        _ => ["ex:A", "ex:B", "ex:E", "ex:F"],
    };
    // Often the least list with two ways that differ in one cell alone.
    let least = pick(3) == 0;
    let length = if least { 1 } else { 1 + pick(3) };
    let cells = &["ex:h", "ex:t", "ex:u"][..length];
    say("ex:C", by, "ex:h");
    for (i, cell) in cells.iter().enumerate() {
        let member = pick(4);
        for more in 0..=pick(2).max(usize::from(least)) {
            say(cell, "rdf:first", members[(member + more) % 4]);
        }
        say(cell, "rdf:rest", cells.get(i + 1).unwrap_or(&NIL));
        if pick(4) == 0 {
            say(cell, "rdf:rest", [NIL, "ex:h", cell][pick(3)]);
        }
    }
    if pick(2) == 0 || least {
        say(NIL, "rdf:first", members[pick(4)]);
        say(NIL, "rdf:rest", [NIL, NIL, "ex:h"][pick(3)]);
    }
    if pick(2) == 0 {
        say(by, "rdfs:domain", "ex:D");
    }
    if pick(2) == 0 {
        say("ex:C", "rdfs:subClassOf", "ex:D");
    }
    if by != "owl:oneOf" {
        for _ in 0..2 {
            let class = ["ex:A", "ex:B", "ex:E", "ex:F", "ex:C"][pick(5)];
            say("ex:s", "rdf:type", class);
        }
    }
    if pick(8) == 0 {
        say("ex:s", "owl:sameAs", "ex:o");
    }
    out
}

/// `NRESE_ORACLE_LISTS=0..2000` draws others.
#[test]
fn no_answer_about_every_justification_through_odd_lists_is_wrongly_told() {
    let range = std::env::var("NRESE_ORACLE_LISTS").unwrap_or_else(|_| "0..40".to_owned());
    let (from, to) = range.split_once("..").expect("from..to");
    let seeds = from.parse::<u64>().expect("a seed")..to.parse().expect("a seed");
    let (mut found, mut cases) = (Found::default(), 0);
    for seed in seeds {
        let statements = drawn(seed);
        if statements.len() <= 11 {
            found.judge(&format!("seed {seed}"), &statements);
            cases += 1;
        }
    }
    assert!(found.free > 0, "a fact that leans on no list");
    found.finish(cases);
}

/// A walk of two positions through one cell and `rdf:nil`: either member of the cell goes with the
/// one at `rdf:nil`, so there are two justifications.
#[test]
fn a_walk_goes_on_through_nil() {
    let statements = rows(
        "ex:D owl:oneOf ex:c
         ex:c rdf:first ex:a
         ex:c rdf:first ex:b
         ex:c rdf:rest rdf:nil
         rdf:nil rdf:first ex:s
         rdf:nil rdf:rest rdf:nil",
    );
    let mut found = Found::default();
    found.judge("through nil", &statements.into_iter().collect());
    found.finish(1);
}

/// The statement that a class is defined by a list is one like any other to the rule for a
/// property's domain: that reads no list, so nothing is missing, however many ways the list has.
#[test]
fn a_statement_with_a_list_is_told_complete_where_the_list_is_not_read() {
    let few = "ex:C owl:oneOf ex:h
         ex:h rdf:first ex:a
         ex:h rdf:first ex:b
         ex:h rdf:rest ex:t
         ex:t rdf:first ex:z
         ex:t rdf:rest rdf:nil
         owl:oneOf rdfs:domain ex:D";
    let nil = "rdf:nil rdf:first ex:z
         rdf:nil rdf:rest rdf:nil";
    let mut found = Found::default();
    found.judge("few members", &rows(few).into_iter().collect());
    let through_nil = rows(&format!("{few}\n{nil}")).into_iter().collect();
    found.judge("few members, through nil", &through_nil);
    // More members than walks are tried of: too many parts to ask about, but the reason is known.
    let mut many = rows(few);
    many.extend((0..65).map(|i| triple(["ex:h", "rdf:first", &format!("ex:a{i}")])));
    let write = Write {
        insert: many,
        ..Write::default()
    };
    let every = rows("ex:C owl:oneOf ex:h\nowl:oneOf rdfs:domain ex:D");
    let every = BTreeSet::from([every.into_iter().collect::<Facts>()]);
    let fact = triple(["ex:C", "rdf:type", "ex:D"]);
    for &equality in judges::MODES {
        let store = judges::open(equality, None);
        let pipeline = judges::pipeline(&store, nrese_reasoner::ReasoningMode::Owl2Rl);
        assert!(judges::apply(&pipeline, &write), "consistent");
        for mode in OF_ALL {
            let (sets, complete) = told(&store, &fact, mode).expect("held");
            if !(complete && right(mode, &sets, &every)) {
                let line = format!("many members\t{equality}\t{mode:?}\t{complete}\t{sets:?}");
                found.lost.push(line);
            }
        }
    }
    found.finish(3);
}
