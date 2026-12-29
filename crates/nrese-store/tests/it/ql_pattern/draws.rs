//! Random groups around a blank-node label: the label on both sides of a path, a `VALUES` or a
//! `BIND`, beside text searches in every spelling, list triples, triple terms and variable
//! predicates, inside OPTIONAL, UNION, MINUS, EXISTS, LATERAL, a subquery or GRAPH
//! (docs/design/ql-rewriting.md §2, §3, §7; docs/ops/http-api.md, Full-text search).
//!
//! Each query has a plain form, which the oracle of [`super`] reads: a search's call with its
//! paths first, then its lists, then the call forward, so that the order the parser gives a
//! nested spelling isn't judged by itself. An answer must be
//!
//! - with the rewriting off, the oracle's rows;
//! - with it on, the oracle's distinct rows, none more often than there (an answer only the
//!   rewriting finds comes once, design §3), whatever its status says;
//! - as many times as is known: a row the data gives alone at least that often, and exactly so
//!   where the query is one basic graph pattern, an added row once;
//! - in a shape that is known to miss a row, only the rows of the part that misses them
//!   ([`Floor`]), and what its status promises: every row where it says `complete`, no row too
//!   many where it says `sound-only`.
//!
//! A LATERAL, or an EXISTS that draws a value, puts in a search's word, predicate or list's tail, or
//! a value for any variable of the group, so that a call becomes one, or none, only after the
//! rewriting.
//!
//! Held by fixed tests instead: updates (the witnesses' read-back and `text_search_tests`), and
//! what a query costs over large hubs (`text_search_tests`).
//!
//! `NRESE_FUZZ_SEED` moves the cases and `NRESE_FUZZ_CASES` sets how many datasets are drawn,
//! 80 queries each. What isn't judged is counted and printed.

use super::*;
use crate::ql_rewriting_tests::Rng;

const QUERIES: usize = 80;
const DATASETS: u64 = 9;

/// What stands in a group: triples (adjacent ones are one basic graph pattern), a FILTER, which
/// parts none, or anything else, which does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Triples,
    Filter,
    Other,
}

/// The answer where a part of the query may miss rows (design §3): every row that all of a query's
/// floors and the oracle have must come, and none that none of them has.
pub(super) enum Floor {
    /// That of this oracle form, the label or what an `EXISTS` reads held to the data's terms: a
    /// path to another node uses the label, or a variable predicate, or a `BIND` keeps its two
    /// sides apart ([`Group::apart`]), or a search that isn't known before its values are put in;
    /// the solution outside the `EXISTS` leaves the variable unbound.
    Named(String),
    /// That of the data alone to this oracle form, but for the rows the outside of a group has
    /// through an anonymous individual ([`LEFT`]): the label is a list's node, which no variable can
    /// stand for.
    Stated(String),
}

/// A drawn query, its oracle form and header.
pub(super) struct Query {
    pub(super) text: String,
    pub(super) oracle: String,
    pub(super) header: Vec<String>,
    /// None where it may miss no row.
    pub(super) floors: Vec<Floor>,
    /// It is one basic graph pattern: the number of each row is known.
    pub(super) one: bool,
    /// Nothing in it takes a row away for another one.
    pub(super) grows: bool,
}

impl Query {
    pub(super) fn floors(&self, world: &World) -> Vec<Answer> {
        let floor = |floor: &Floor| match floor {
            Floor::Named(form) => world.expected(form, true, &self.header),
            Floor::Stated(form) => world.expected(form, false, &self.header),
        };
        self.floors.iter().map(floor).collect()
    }
}

fn one<'a>(r: &mut Rng, of: &[&'a str]) -> &'a str {
    of[r.below(of.len())]
}

/// Nine nodes with random edges, some of them a `:C` without a named `:p` successor; searched
/// labels; perhaps lists, a triple term and a stored score; a named graph.
fn dataset(r: &mut Rng) -> String {
    let nodes = [":a", ":b", ":c", ":d", ":s", ":n1", ":n2", ":u", ":v"];
    let edge = |r: &mut Rng| {
        let (from, to) = (one(r, &nodes), one(r, &nodes));
        format!("{from} {} {to} . ", one(r, &[":p", ":q", ":t"]))
    };
    let mut out = String::from(
        ":u :q :v . :a a :C ; :rank 1 . :s :l \"alpha one\", \"beta\" ; :rank 1, 2 .
        :n1 :l \"alpha\" . :b :l \"beta\" . ",
    );
    // Not in every dataset: with a list or a triple term in it no answer is told `complete`.
    if r.chance(50) {
        out.push_str(
            ":cell rdf:first :a ; rdf:rest :cell2 . :cell2 rdf:first :v ; rdf:rest rdf:nil .
            :b :p :cell . :s rdf:first :v ; rdf:rest rdf:nil . ",
        );
    }
    if r.chance(30) {
        out.push_str(":z :t <<( :s :r :v )>> . ");
    }
    for node in [":b", ":c", ":d", ":s"] {
        if r.chance(45) {
            out.push_str(&format!("{node} a :C . "));
        }
    }
    (0..4 + r.below(8)).for_each(|_| out.push_str(&edge(r)));
    // Stored statements in a search's vocabulary: read where no search takes the triple.
    if r.chance(40) {
        let score = "<http://www.ontotext.com/owlim/lucene#score>";
        out.push_str(&format!(
            ":s {score} 7, 8 ; :rank 7 . :a {score} 7 ; :rank 7 . "
        ));
        // A node for a score, which no search gives, and an item without a rest: no list.
        if r.chance(60) {
            out.push_str(&format!(
                ":s {score} :s . :a {score} :a . :a rdf:first :b .
                :b <http://www.ontotext.com/owlim/lucene#idx> :a ; rdf:first :s ; rdf:rest rdf:nil . "
            ));
        }
    }
    if r.chance(40) {
        let bds = "http://www.bigdata.com/rdf/search#";
        out.push_str(&format!(":b <{bds}search> \"alpha\" ; <{bds}rank> 1 . "));
    }
    out.push_str(":g { :a :p :n1 . :b :p :n1 . :a :l \"alpha\" . :s :l \"alpha one\" . ");
    (0..3).for_each(|_| out.push_str(&edge(r)));
    out.push_str("}\n");
    out
}

/// A `BIND`: its part, what it reads and binds, and whether it draws a value.
struct Bind {
    at: usize,
    reads: Vec<String>,
    target: String,
    draws: bool,
}

/// A group as it is drawn.
#[derive(Default)]
struct Group {
    parts: Vec<(Kind, String)>,
    /// Texts of `parts` with their plain forms.
    plain: Vec<(String, String)>,
    /// Variables a search names, those of them it never binds, and those of all that may be
    /// unbound.
    outputs: Vec<String>,
    never: Vec<String>,
    unbound: Vec<String>,
    /// What an `EXISTS` of the group holds, by the mark that stands for it in the plain form, and
    /// the variable it reads.
    exists: Vec<(String, String, String)>,
    binds: Vec<Bind>,
    /// Variables the query doesn't return.
    hidden: Vec<String>,
    /// The label matches stored terms only.
    named: bool,
    /// The places of the paths from the label to itself.
    loops: Vec<usize>,
    /// A path from the label to itself may count twice; the other ends of its paths to a node.
    twice: bool,
    away: Vec<&'static str>,
    subject: &'static str,
}

impl Group {
    /// A fresh number for the names of a part.
    fn n(&self) -> usize {
        self.parts.len()
    }

    fn push(&mut self, kind: Kind, text: String) {
        self.parts.push((kind, text));
    }

    fn text(&self) -> String {
        let texts: Vec<&str> = self.parts.iter().map(|(_, text)| text.as_str()).collect();
        texts.join(" ")
    }

    /// Whether the `BIND`s somebody reads (`read`, by variable) keep what stands before them from
    /// what stands after (design §3): one draws a value; or one reads a variable of the triples
    /// before it, and one binds a variable of those after it, or reads one that is bound for certain
    /// only there. `open`: values are put in for a search after the rewriting, which knows of nothing
    /// the search binds.
    fn apart(&self, open: bool, read: impl Fn(&str) -> bool) -> bool {
        let binds: Vec<&Bind> = (self.binds.iter()).filter(|b| read(&b.target)).collect();
        let named = |parts: &[(Kind, String)]| -> BTreeSet<String> {
            let parts = parts.iter().filter(|(_, text)| !text.starts_with("BIND"));
            let names = parts.flat_map(|(_, text)| variables(text));
            names.map(str::to_owned).collect()
        };
        let after = |bind: &Bind| named(&self.parts[bind.at..]);
        let before = |bind: &Bind| named(&self.parts[..bind.at]);
        let up = binds.iter().any(|bind| {
            let (before, after) = (before(bind), after(bind));
            let sure = |v: &String| self.sure(&self.parts[..bind.at], v, open);
            let late = |v: &String| after.contains(v) && !(before.contains(v) && sure(v));
            after.contains(&bind.target) || bind.reads.iter().any(late)
        });
        let down = binds.iter().any(|bind| {
            let before = before(bind);
            bind.reads.iter().any(|v| before.contains(v))
        });
        // A path that says nothing goes only beside a triple that holds the label.
        let holds = |(_, text): &(Kind, String)| {
            let ends = [":p _:m", ":t _:m", "_:m :p", "_:m :q "];
            !text.starts_with("_:m (") && ends.iter().any(|end| text.contains(end))
        };
        let held = self.parts.iter().any(holds);
        let alone = !held && !self.loops.is_empty();
        binds.iter().any(|bind| bind.draws) || up && down || alone
    }

    /// Whether `v` is bound in every row, by what the rewriting knows ([`Self::apart`]).
    fn sure(&self, parts: &[(Kind, String)], v: &str, open: bool) -> bool {
        let one = |of: &[String]| of.iter().any(|other| other == v);
        let stated = |(kind, text): &(Kind, String)| {
            *kind == Kind::Triples
                && (!searches(text) && variables(text).contains(&v)
                    || text.contains(&format!("{v} :p ")))
        };
        // A FILTER binds nothing. (What this allows an `EXISTS` goes once one is exact over a
        // variable that is unbound outside.)
        let named =
            |(kind, text): &(Kind, String)| *kind != Kind::Filter && variables(text).contains(&v);
        match open || one(&self.never) {
            true => !one(&self.unbound) && parts.iter().any(stated),
            false => !one(&self.unbound) && parts.iter().any(named),
        }
    }

    /// One of the query's variables: mostly the one drawn before, so that two sides speak of the
    /// same thing.
    fn subject(&mut self, r: &mut Rng) -> &'static str {
        if self.subject.is_empty() || r.chance(45) {
            self.subject = one(r, &["?x", "?y", "?z"]);
        }
        self.subject
    }

    /// One of the query's variables, or an output of a search before.
    fn variable(&mut self, r: &mut Rng) -> String {
        match self.outputs.is_empty() || r.chance(60) {
            true => self.subject(r).to_owned(),
            false => self.outputs[r.below(self.outputs.len())].clone(),
        }
    }

    fn node(&mut self, r: &mut Rng) -> String {
        match r.chance(30) {
            true => one(r, &[":a", ":b", ":s"]).to_owned(),
            false => self.variable(r),
        }
    }

    /// A search or a score, and what the rewriting may conclude from it: a label on both sides of a
    /// `BIND` that reads it, two nodes it makes one, an `EXISTS` over what it leaves unbound.
    fn aimed(&mut self, r: &mut Rng) {
        let search = [15, 15, 32, 23, 35, 36, 37, 38][r.below(8)];
        self.part(r, search);
        // A second search, often one with a list.
        if r.chance(40) {
            let other = [18, 20, 21, 23, 35, 36, 38][r.below(7)];
            self.part(r, other);
        }
        for _ in 0..r.below(3) {
            let label = [0, 17, 34][r.below(3)];
            self.part(r, label);
        }
        if r.chance(60) {
            self.part_between(r, 8);
            let label = [0, 17, 34][r.below(3)];
            self.part(r, label);
        }
        if r.chance(40) {
            self.exists(r);
        }
    }

    /// Something that may use the label.
    fn side(&mut self, r: &mut Rng) {
        let way = r.below(39);
        self.part(r, way);
    }

    fn part(&mut self, r: &mut Rng, way: usize) {
        let (i, node, subject) = (self.n(), self.node(r), self.subject(r));
        let mut kind = Kind::Triples;
        let text = match way {
            0..=4 => format!("{node} {} _:m .", one(r, &[":p", ":p", ":t"])),
            5 => format!("_:m {} {node} .", one(r, &[":p", ":q"])),
            // A variable the query doesn't return, beside a label of its own.
            6..=8 => {
                self.hidden.push("?w".to_owned());
                format!("{node} :p ?w . {node} :t _:k .")
            }
            9 => format!("{node} :l ?l{i} ."),
            10 | 11 => list_triple(r, &node),
            // The rewriting reads no variable predicate: the label matches stored terms.
            12 => {
                self.named = true;
                format!("{node} ?q{i} _:m .")
            }
            13 => format!("{node} ?q{i} \"alpha\" . {node} :p _:m ."),
            14 => format!(":z :t <<( {subject} :r :v )>> ."),
            15 | 16 => {
                let (unbound, rank) = (format!("?h{i}"), format!("?r{i}"));
                // Of two variables for the rank the search binds the last.
                let ranks = one(r, &["", ", ?j", " ; bds:rank ?j"]);
                self.outputs.extend([unbound.clone(), rank.clone()]);
                self.never.push(unbound.clone());
                self.never.extend((!ranks.is_empty()).then(|| rank.clone()));
                let word = match r.chance(60) {
                    true => format!("\"alpha\", {unbound}"),
                    false => "\"alpha\"".to_owned(),
                };
                let search = format!("?o{i} bds:search {word} ; bds:rank {rank}{ranks} .");
                match r.chance(60) {
                    true => format!("{search} {subject} :p _:m ."),
                    false => search,
                }
            }
            32 => {
                let unbound = format!("?h{i}");
                self.outputs.push(unbound.clone());
                self.never.push(unbound.clone());
                format!("?o{i} bds:search \"alpha\", {unbound} .")
            }
            // A score without a search: a statement, its blank node this triple's own.
            33 => format!(":s luc:score _:sc{i} ."),
            34 => format!("{subject} :p _:m . {} :p _:m .", self.variable(r)),
            // A call whose subject is a list's node, if the list is one.
            35 => format!("_:m rdf:first {subject} ; rdf:rest rdf:nil ; text:query \"alpha\" ."),
            17 => format!("{subject} :p _:m ; :rank {} .", self.variable(r)),
            18 | 19 => {
                let graph = format!("?g{i}");
                self.outputs.push(graph.clone());
                self.never.push(graph.clone());
                let call = format!("({subject} ?r{i} ?o{i} {graph}) text:query \"alpha\" .");
                format!("{call} {subject} :p _:m .")
            }
            // A search binds no blank node of its list: this one isn't the label's.
            20 => {
                let call =
                    |slot: &str| format!("({subject} ?r{i} ?o{i} {slot}) text:query \"alpha\" .");
                self.plain.push((call("_:m"), call(&format!("_:slot{i}"))));
                call("_:m")
            }
            // A score beside its search, or in a group without one.
            21 | 22 => format!("{subject} luc:idx \"alpha\" ; :p _:m ."),
            23 => {
                self.outputs.push("?r".to_owned());
                format!("{subject} :p _:m ; luc:score ?r .")
            }
            // No search takes a blank node as its score: it is read as a statement's.
            24 | 25 => match r.chance(66) {
                true => {
                    let call = format!("{subject} luc:idx \"alpha\" ;");
                    let read = format!("?score{i} _:m . FILTER(?score{i} = luc:score)");
                    let written = format!("{call} luc:score _:m .");
                    self.plain.push((written.clone(), format!("{call} {read}")));
                    written
                }
                false => format!("{subject} luc:idx \"alpha\" ; luc:score ?r ."),
            },
            // The same where the blank node is a node of the pattern too.
            36 => {
                let call = format!("{subject} luc:idx \"alpha\" ;");
                let node = format!("_:n{i} . _:n{i} :p _:m .");
                let read = format!("?score{i} {node} FILTER(?score{i} = luc:score)");
                let written = format!("{call} luc:score {node}");
                self.plain.push((written.clone(), format!("{call} {read}")));
                written
            }
            // An item of what is found, which makes it no list.
            37 => format!("{subject} luc:idx \"alpha\" ; rdf:first {node} ."),
            // A list whose node has a successor, which the search doesn't read.
            38 => format!(
                "_:h{i} rdf:first {subject} ; rdf:rest rdf:nil ; luc:idx \"alpha\" ; :p _:m ."
            ),
            // Calls that share a node: one's list, another's subject.
            26 => {
                let list = format!("_:m rdf:first {subject} ; rdf:rest rdf:nil");
                format!("{list} ; text:query \"alpha\" . (_:m) text:query \"beta\" .")
            }
            27 => format!("(_:m) text:query \"{}\" .", one(r, &["alpha", "beta"])),
            28 => {
                kind = Kind::Other;
                let either = format!("{{ {subject} text:query \"alpha\" }}");
                format!("{either} UNION {{ VALUES {subject} {{ :a :s }} }}")
            }
            29 => {
                kind = Kind::Other;
                self.nested(r, i, &node)
            }
            _ => {
                kind = Kind::Other;
                self.call(r, i)
            }
        };
        // A call without a path is triples of the pattern around it.
        if kind == Kind::Other && !text.contains('{') {
            let step = |w: &[u8]| w[0].is_ascii_alphanumeric() && b"+*?".contains(&w[1]);
            if !text.as_bytes().windows(2).any(step) {
                kind = Kind::Triples;
            }
        }
        self.push(kind, text);
    }

    /// Something that parts two uses of the label.
    fn between(&mut self, r: &mut Rng) {
        let way = r.below(17);
        self.part_between(r, way);
    }

    fn part_between(&mut self, r: &mut Rng, way: usize) {
        let i = self.n();
        let (v, other) = (self.variable(r), self.variable(r));
        let text = match way {
            0 | 1 => format!("VALUES ?v{i} {{ 1 }}"),
            2 => {
                let values = one(r, &[":a :b", ":s UNDEF", ":a :a"]);
                let v = one(r, &["?x", "?y", "?z"]);
                self.unbound
                    .extend(values.contains("UNDEF").then(|| v.to_owned()));
                format!("VALUES {v} {{ {values} }}")
            }
            3 => ":u :q+ :v .".to_owned(),
            4 => {
                let path = one(r, &[":q*", ":t?", "(:q|:t)*", "(:q*|:t*)", ":q+", ":l*"]);
                // Without a step it says nothing beside a triple; an alternative may count twice.
                self.named |= path == ":q+";
                self.twice |= path == "(:q*|:t*)";
                self.loops.push(i);
                format!("_:m {path} _:m .")
            }
            5 => {
                let path = one(r, &[":q*", ":q+"]);
                let end = one(r, &["?x", "?z", "_:o"]);
                self.named |= path == ":q+";
                self.away.push(end);
                self.loops.push(i);
                format!("_:m {path} {end} .")
            }
            6 => {
                let parts = one(r, &["VALUES ?j { 1 }", "_:g :q* _:g ."]);
                let parts = parts.replace("_:g", &format!("_:g{i}"));
                format!("GRAPH :g {{ ?x :p _:g{i} . {parts} ?y :p _:g{i} }}")
            }
            _ => {
                let expression = match r.below(11) {
                    0 => "1".to_owned(),
                    1 | 2 => one(r, &[":a", ":c", ":s"]).to_owned(),
                    3 => format!("STR({v})"),
                    4 | 5 => format!("BOUND({v})"),
                    6 => format!("IF(BOUND({v}), :b, {other})"),
                    7 => format!("COALESCE({v}, :a)"),
                    8 => format!("sameTerm({v}, {other})"),
                    9 => format!("BOUND({v}) && BOUND({other})"),
                    _ if r.chance(60) => v,
                    _ => "RAND()".to_owned(),
                };
                let draws = expression == "RAND()";
                let text = self.text();
                let free = ["?x", "?y", "?z"].into_iter();
                let free = free
                    .filter(|v| !variables(&text).contains(v))
                    .find(|_| r.chance(50));
                let target = match free {
                    Some(v) if !draws => v.to_owned(),
                    _ => format!("?k{i}"),
                };
                self.hidden.extend(draws.then(|| target.clone()));
                self.unbound.push(target.clone());
                self.binds.push(Bind {
                    at: i,
                    reads: (variables(&expression).into_iter())
                        .map(str::to_owned)
                        .collect(),
                    target: target.clone(),
                    draws,
                });
                format!("BIND({expression} AS {target})")
            }
        };
        self.push(Kind::Other, text);
    }

    /// An `EXISTS` that reads a variable of the group: free in it where the group leaves it unbound.
    fn exists(&mut self, r: &mut Rng) {
        let i = self.n();
        let v = match self.never.is_empty() || r.chance(50) {
            true => self.variable(r),
            false => self.never[r.below(self.never.len())].clone(),
        };
        let inside = match r.chance(70) {
            true => format!("{} :p {v} .", one(r, &[":a", ":s", "?x"])),
            false => format!("_:in :p {v} . VALUES ?in {{ 1 }} ?in2 :l ?in3 ."),
        };
        self.hidden
            .extend(["?in", "?in2", "?in3"].map(str::to_owned));
        let mark = format!("@{i}@");
        let of = |inside: &str| format!("FILTER NOT EXISTS {{ {inside} }}");
        self.plain.push((of(&inside), of(&mark)));
        self.push(Kind::Filter, of(&inside));
        self.exists.push((mark, inside, v));
    }

    /// A property list in brackets, a search, its score and a path among its properties, in any
    /// order.
    fn nested(&mut self, r: &mut Rng, i: usize, outer: &str) -> String {
        let path = one(r, &[":p+ :n1", ":t? ?z", ":q* ?x", "^:p+ ?y", ":p ?y"]);
        let mut inside = vec!["luc:idx \"alpha\"".to_owned(), format!("luc:score ?r{i}")];
        inside.push(path.to_owned());
        if r.chance(40) {
            inside.push(one(r, &[":p ?z", "a :C", ":l ?l", ":t+ ?y"]).to_owned());
        }
        for last in (1..inside.len()).rev() {
            inside.swap(last, r.below(last + 1));
        }
        let written = format!("{outer} :p [ {} ] .", inside.join(" ; "));
        let plain: String = (inside.iter().map(|p| format!("_:b{i} {p} . "))).collect();
        self.plain
            .push((written.clone(), format!("{plain}{outer} :p _:b{i} .")));
        written
    }

    /// A `text:query` in one of its spellings: forward or inverted, at the end of a sequence, its
    /// lists written as lists or as brackets, with a path at either end.
    fn call(&mut self, r: &mut Rng, i: usize) -> String {
        /// An end of a call: its text; its statements up to its last path and after it; its node.
        struct End(String, String, String, String);
        let path = |r: &mut Rng| one(r, &[":q+ :v", ":t? :u", ":q* ?z", "^:q+ :u", ":t* ?x"]);
        // A list's triples on nodes named after `end`.
        let list = |end: &str, of: &[&str]| {
            let cell = |at: usize| match at == of.len() {
                true => "rdf:nil".to_owned(),
                false => format!("_:{end}{i}n{at}"),
            };
            let cells = of.iter().enumerate();
            let cells = cells.map(|(at, item)| {
                format!(
                    "{} rdf:first {item} ; rdf:rest {} . ",
                    cell(at),
                    cell(at + 1)
                )
            });
            (cells.collect::<String>(), cell(0))
        };
        let written = |end: &str, of: &[&str]| {
            let (triples, node) = list(end, of);
            End(format!("({})", of.join(" ")), String::new(), triples, node)
        };
        // A list of one item as a property list, a path before it or in it.
        let bracket = |r: &mut Rng, end: &str, item: &str| {
            let (path, (triples, node)) = (path(r), list(end, &[item]));
            match r.chance(65) {
                true => End(
                    format!("[ {path} ; rdf:first {item} ; rdf:rest rdf:nil ]"),
                    format!("{node} {path} . "),
                    triples,
                    node,
                ),
                false => End(
                    format!("[ rdf:first {item} ; {path} ; rdf:rest rdf:nil ]"),
                    format!("{node} rdf:first {item} . {node} {path} . "),
                    format!("{node} rdf:rest rdf:nil . "),
                    node,
                ),
            }
        };
        let term = |term: &str| {
            End(
                term.to_owned(),
                String::new(),
                String::new(),
                term.to_owned(),
            )
        };
        let subject = one(r, &["?x", "?y", "?z"]);
        let (score, literal, graph) = (format!("?r{i}"), format!("?o{i}"), format!("?g{i}"));
        let asked = match r.below(4) {
            0 => term("\"alpha\""),
            1 | 2 => written("a", &[":l", "\"alpha\""]),
            _ => bracket(r, "a", "\"alpha\""),
        };
        let found = match r.below(5) {
            0 => term(subject),
            1 => {
                let (path, more) = (path(r), one(r, &[":p ?y", ":l ?l", "a :C"]));
                let (node, before) = (format!("_:f{i}"), r.chance(60));
                let (path, more) = (format!("{node} {path} . "), format!("{node} {more} . "));
                let inside = |text: &str| text[node.len()..text.len() - 3].to_owned();
                match before {
                    true => End(
                        format!("[ {} ; {} ]", inside(&path), inside(&more)),
                        path,
                        more,
                        node.clone(),
                    ),
                    false => End(
                        format!("[ {} ; {} ]", inside(&more), inside(&path)),
                        format!("{more}{path}"),
                        String::new(),
                        node.clone(),
                    ),
                }
            }
            2 => written("f", &[subject, &score]),
            3 => {
                self.outputs.push(graph.clone());
                self.never.push(graph.clone());
                written("f", &[subject, &score, &literal, &graph])
            }
            _ => bracket(r, "f", subject),
        };
        let (written, plain) = match r.below(6) {
            // From a node of its own, a path before the call.
            way @ 0..=1 => {
                let text = match way {
                    0 => format!("{} ^(:p*/text:query) {subject} .", asked.0),
                    _ => format!("{subject} :p*/text:query {} .", asked.0),
                };
                let node = format!("_:s{i}");
                let ends = format!("{subject} :p* {node} . {}{}", asked.1, asked.2);
                (text, format!("{ends}{node} text:query {} .", asked.3))
            }
            way => {
                let text = match way {
                    2 | 3 => format!("{} ^text:query {} .", asked.0, found.0),
                    _ => format!("{} text:query {} .", found.0, asked.0),
                };
                let ends = format!("{}{}{}{}", found.1, asked.1, found.2, asked.2);
                (text, format!("{ends}{} text:query {} .", found.3, asked.3))
            }
        };
        self.plain.push((written.clone(), plain));
        written
    }
}

/// A list's triple as data has it, on the label.
fn list_triple(r: &mut Rng, node: &str) -> String {
    match r.below(3) {
        0 => format!("_:m rdf:first {} .", one(r, &[":v", ":a", "?z"])),
        1 => format!("_:m rdf:rest {} .", one(r, &[":cell2", "rdf:nil", "?y"])),
        _ => format!("{node} :p _:m . _:m rdf:first ?z ."),
    }
}

/// Whether a search's vocabulary is in `text`.
fn searches(text: &str) -> bool {
    ["bds:", "luc:", "text:"].iter().any(|p| text.contains(p))
}

/// What a group is put into: the text before and after it, the variables that are seen outside
/// (`None`: all), those whose values are put in, and what they stand for in the group's text, from
/// this place on.
#[derive(Default)]
struct Around {
    before: String,
    after: String,
    seen: Option<Vec<String>>,
    given: Vec<String>,
    replaced: Option<(usize, String, String)>,
    /// An OPTIONAL or a negation: a row less in the group may be one more, or another one.
    turns: bool,
}

/// The outside of a group whose rows an anonymous `:p` may give, and the same rows by the data alone.
const LEFT: [&str; 2] = [
    "?x :p _:left .",
    "{ ?x :p _:left } UNION { ?x a :C FILTER NOT EXISTS { ?x :p ?named } }",
];

/// Values a variable may be given: nodes, a node with stored search triples, scores, words.
const VALUES: &[&str] = &[
    ":b",
    ":a :b",
    ":s :a",
    ":b UNDEF",
    "UNDEF",
    "1 2",
    "7",
    "\"alpha\" \"alpha one\"",
];

/// The group on the right of a `LATERAL` that puts in a search's word, its predicate, its list's
/// tail, or a variable's values: some make a call of a triple, some undo one.
fn lateral(r: &mut Rng, group: &Group, inside: &[String]) -> Around {
    let text = group.text();
    let of = |variable: &str, values: &str, replaced| Around {
        before: format!("VALUES {variable} {{ {values} }} LATERAL {{ "),
        after: " }".to_owned(),
        given: vec![variable.to_owned()],
        replaced,
        ..Around::default()
    };
    let put = |at: usize, from: &str, to: &str| Some((at, from.to_owned(), to.to_owned()));
    match r.below(10) {
        0..=2 if text.contains("\"alpha\"") => {
            let values = one(
                r,
                &[
                    "\"alpha\"",
                    "\"alpha\"",
                    "\"alpha\" \"beta\"",
                    "\"alpha\" :a",
                ],
            );
            of("?word", values, put(0, "\"alpha\"", "?word"))
        }
        3 | 4 if text.contains("rdf:rest rdf:nil") && group.plain.is_empty() => {
            let values = one(r, &["rdf:nil", "rdf:nil", "rdf:nil :cell2"]);
            of(
                "?tail",
                values,
                put(0, "rdf:rest rdf:nil", "rdf:rest ?tail"),
            )
        }
        3..=5 if group.plain.is_empty() => {
            let names = [
                "bds:search",
                "bds:rank",
                "luc:idx",
                "luc:score",
                "text:query",
                "rdf:first",
                "rdf:rest",
            ];
            let places: Vec<(usize, &str)> = names
                .iter()
                .flat_map(|name| text.match_indices(name))
                .filter(|(at, _)| text[..*at].ends_with(' '))
                .collect();
            if places.is_empty() {
                return Around::default();
            }
            // A rank after another overwrites it.
            let last = places.iter().rposition(|(_, name)| *name == "bds:rank");
            let at = last.filter(|_| r.chance(50));
            let (at, name) = places[at.unwrap_or_else(|| r.below(places.len()))];
            let values = one(r, &["", "", " :p", " :l"]);
            of("?op", &format!("{name}{values}"), put(at, name, "?op"))
        }
        _ => {
            // A search's own subject, given a node, is a statement's.
            let found = inside.iter().find(|v| v.starts_with("?o"));
            match found.filter(|_| r.chance(50)) {
                Some(v) => of(v, ":b", None),
                None => of(&inside[r.below(inside.len())], one(r, VALUES), None),
            }
        }
    }
}

/// `around` with an `EXISTS` for its `LATERAL`, and a value drawn in the `EXISTS`: evaluation then
/// puts the values outside into it.
fn drawing(r: &mut Rng, mut around: Around) -> Around {
    if let Some(values) = around.before.strip_suffix("LATERAL { ") {
        around.before = format!("{values}FILTER {}EXISTS {{ ", one(r, &["", "NOT "]));
        around.seen = Some(around.given.clone());
        around.turns = true;
    }
    if around.before.contains("EXISTS") {
        let draw = [
            "BIND(RAND() AS ?drawn)",
            "BIND(BNODE() AS ?drawn)",
            "BIND(UUID() AS ?drawn)",
            "FILTER(RAND() < 2)",
        ];
        around.after = format!(" {}{}", one(r, &draw), around.after);
    }
    around
}

fn around(r: &mut Rng, group: &Group, inside: &[String]) -> Around {
    let asked = &inside[r.below(inside.len())];
    let hit = format!("BIND(IF(BOUND({asked}), :yes, :no) AS ?hit)");
    let left = one(
        r,
        &[
            "VALUES ?x { :a :b }",
            "?x :t ?left .",
            LEFT[0],
            "VALUES ?y { :a :s }",
            "?left bds:search \"alpha\", ?x .",
            "(?y ?score ?left ?x) text:query \"alpha\" .",
        ],
    );
    let given = format!("VALUES {asked} {{ {} }}", one(r, VALUES));
    let left = if r.chance(25) { &given[..] } else { left };
    let of = |before: String, after: String| Around {
        before,
        after,
        ..Around::default()
    };
    let seen: Vec<String> = variables(left).into_iter().map(str::to_owned).collect();
    let filtering = |before: String| Around {
        seen: Some(seen.clone()),
        given: seen.clone(),
        turns: true,
        ..of(before, " }".to_owned())
    };
    match r.below(20) {
        0..=2 => Around {
            turns: true,
            ..of(format!("{left} OPTIONAL {{ "), format!(" }} {hit}"))
        },
        3 => of("{ ".to_owned(), format!(" }} UNION {{ :u :q ?x }} {hit}")),
        4 => filtering(format!("{left} MINUS {{ ")),
        5 | 6 => filtering(format!("{left} FILTER NOT EXISTS {{ ")),
        7 => filtering(format!("{left} FILTER EXISTS {{ ")),
        8 => of("GRAPH ?graph { ".to_owned(), format!(" }} {hit}")),
        9..=12 => lateral(r, group, inside),
        13 => {
            let kept: Vec<String> = (inside.iter())
                .filter(|v| ["?x", "?y"].contains(&v.as_str()))
                .cloned()
                .collect();
            let select = format!("{{ SELECT DISTINCT {} WHERE {{ ", kept.join(" "));
            Around {
                seen: Some(kept),
                ..of(select, " } }".to_owned())
            }
        }
        _ => of(String::new(), String::new()),
    }
}

/// A query (`None`: nothing to return, drawn again).
fn query(r: &mut Rng) -> Option<Query> {
    let mut group = Group::default();
    let aimed = r.chance(30);
    if aimed {
        group.aimed(r);
    } else {
        (0..1 + r.below(2)).for_each(|_| group.side(r));
        (0..r.below(4)).for_each(|_| group.between(r));
        (0..1 + r.below(2)).for_each(|_| group.side(r));
    }
    if r.chance(8) {
        let v = group.variable(r);
        group.push(Kind::Filter, format!("FILTER(BOUND({v}))"));
    }
    if r.chance(15) {
        group.exists(r);
    }
    if r.chance(if aimed { 20 } else { 60 }) {
        // A group the rewriting reads, so that the query runs as it leaves it.
        let own = one(
            r,
            &[
                "{ ?n :p [] }",
                "{ ?n :p [] }",
                "VALUES ?last { 1 } ?n :p [] .",
            ],
        );
        group.push(Kind::Other, own.to_owned());
    }
    let inside: Vec<String> = (variables(&group.text()).into_iter())
        .map(str::to_owned)
        .collect();
    if inside.is_empty() {
        return None;
    }
    let mut around = match aimed && r.chance(60) {
        true => lateral(r, &group, &inside),
        false => around(r, &group, &inside),
    };
    if r.chance(35) {
        around = drawing(r, around);
    }
    let Around {
        before,
        after,
        seen,
        given,
        replaced,
        turns,
    } = around;
    // Not drawn, a known fault: an `EXISTS` inside a `LATERAL` or another `EXISTS`, over a variable
    // that only the outside of those gives. The rewriting takes any value for it.
    let own = |v: &str| {
        let mut parts = group.parts.iter().filter(|(kind, _)| *kind != Kind::Filter);
        parts.any(|(_, text)| match text.strip_prefix("BIND") {
            Some(bind) => bind.ends_with(&format!(" AS {v})")),
            None => variables(text).contains(&v),
        })
    };
    let outside = |v: &String| {
        let mut read = group.exists.iter().map(|(_, inside, _)| variables(inside));
        read.any(|read| read.contains(&v.as_str())) && !own(v)
    };
    if given.iter().any(outside) {
        return None;
    }
    let body = format!("{before}{}{after}", group.text());
    if r.chance(20) && !before.contains("SELECT") {
        group.hidden.push(one(r, &["?x", "?y", "?z"]).to_owned());
    }
    let shown = |v: &&str| {
        let outside = seen.as_ref().is_none_or(|s| s.iter().any(|s| s == v));
        (outside || *v == "?hit") && !group.hidden.iter().any(|h| h == v)
    };
    let shown: Vec<&str> = variables(&body).into_iter().filter(shown).collect();
    if shown.is_empty() {
        return None;
    }
    // What the oracle holds to the data's terms: what the query returns, and what two inputs of
    // its joins mention.
    let filtered = before.contains("EXISTS") || before.contains("MINUS");
    let mut mentions: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    let (mut input, mut open) = (0, false);
    let around = [&before, &after].map(|text| (Kind::Other, text.clone()));
    let parts: Vec<_> = group.parts.iter().chain(&around).collect();
    for (at, (kind, text)) in parts.iter().enumerate() {
        input += usize::from(*kind != Kind::Triples || !open);
        open = match kind {
            Kind::Triples => true,
            Kind::Filter => open,
            Kind::Other => false,
        };
        let input = if *kind == Kind::Filter {
            1000 + at
        } else {
            input
        };
        // A negated group reads a variable that is unbound outside freely.
        if !(filtered && at == group.parts.len()) {
            for v in variables(text) {
                mentions.entry(v).or_default().insert(input);
            }
        }
    }
    let twice = |v: &&str| mentions.get(v).is_some_and(|inputs| inputs.len() > 1);
    let kept = |v: &&str| twice(v) || !filtered && shown.contains(v);
    let kept: Vec<&str> = variables(&body).into_iter().filter(kept).collect();
    let distinct = one(r, &["", "", "", "", "DISTINCT "]);
    let text = format!("SELECT {distinct}{} WHERE {{ {body} }}", shown.join(" "));
    let mut plain = text.clone();
    for (written, form) in &group.plain {
        plain = plain.replacen(written, form, 1);
    }
    let start = match before.contains("EXISTS { ") {
        true => "EXISTS { ",
        false => "LATERAL { ",
    };
    let put_in = |text: String| match (&replaced, text.split_once(start)) {
        (Some((at, from, to)), Some((values, rest))) => {
            let (before, rest) = rest.split_at(*at);
            let rest = match *at {
                0 => rest.replace(from, to),
                _ => rest.replacen(from, to, 1),
            };
            format!("{values}{start}{before}{rest}")
        }
        _ => text,
    };
    // The plain form with what each `EXISTS` holds, its variable free in it, or held to the data.
    let form = |plain: &str, kept: &[&str], named: bool| {
        let mut out = oracle_form(plain, kept);
        for (mark, inside, v) in &group.exists {
            let held = oracle_form(&format!("{{ {inside} }}"), &[v]);
            let held = held.trim_start_matches('{').trim_end_matches('}');
            out = out.replace(mark, if named { held } else { inside });
        }
        put_in(out)
    };
    // Before its values are put in, nothing is known of a search that reads one of them.
    let reads = |(_, text): &(Kind, String)| {
        let named = variables(text);
        searches(text) && (replaced.is_some() || given.iter().any(|v| named.contains(&v.as_str())))
    };
    let open = group.parts.iter().any(reads);
    let label = |text: &str| {
        let ends = [
            "_:m) text:query",
            "luc:score _:m",
            "_:m rdf:",
            "_:m text:query",
        ];
        ends.iter().any(|end| text.contains(end))
    };
    // An `EXISTS` holds a variable to the data's terms that is unbound outside.
    let mut unsure = (group.exists.iter()).any(|(_, _, v)| !group.sure(&group.parts, v, open));
    unsure |= filtered && (searches(&before) || before.contains("UNDEF"));
    // Nor does it read a variable predicate, whichever a LATERAL puts in.
    let predicate = given.iter().any(|v| v == "?op");
    let read = |v: &str| {
        let texts = parts
            .iter()
            .filter(|(_, text)| variables(text).contains(&v));
        shown.contains(&v) || texts.count() > 1
    };
    // Where copies don't count, a path to an end nobody reads says nothing either. A draw sees each.
    let mut draws = ["RAND()", "UUID()", "BNODE()"].iter();
    let set = filtered && !draws.any(|draw| body.contains(draw));
    let counts = group.twice || !group.away.is_empty();
    let away = |end: &&str| {
        let end = format!("{end} ");
        parts.iter().filter(|(_, text)| text.contains(&end)).count() > 1 || read(end.trim_end())
    };
    let path = counts && !set || group.away.iter().any(away);
    let named = group.named || predicate || path || group.apart(open, read);
    let named = named || open && label(&group.text());
    let stated = predicate || plain.contains("; text:query");
    let floor = |labels: bool, exists: bool| {
        let mut held = kept.clone();
        let mut plain = plain.clone();
        if labels {
            held.push("?label");
            plain = plain.replace("_:m ", "?label ").replace("_:m)", "?label)");
        }
        if exists && filtered {
            held.extend(variables(&before));
        }
        Floor::Named(form(&plain, &held, exists))
    };
    let mut floors = Vec::new();
    if named && stated {
        let form = form(&plain, &kept, false).replace(LEFT[0], LEFT[1]);
        floors.push(Floor::Stated(form));
    } else if named {
        floors.push(floor(true, false));
        floors.extend(unsure.then(|| floor(true, true)));
    }
    floors.extend(unsure.then(|| floor(false, true)));
    let alone = before.is_empty() && distinct.is_empty();
    Some(Query {
        header: names(&shown),
        oracle: form(&plain, &kept, false),
        one: alone
            && floors.is_empty()
            && group.parts.iter().all(|(kind, _)| *kind == Kind::Triples),
        grows: distinct.is_empty()
            && !turns
            && !before.contains("SELECT")
            && group.exists.is_empty(),
        floors,
        text: put_in(text),
    })
}

/// What came of a query.
pub(super) enum Judged {
    /// The text is refused: a label used again across a group in braces.
    Refused,
    /// Its answer is too large to hold against another.
    Large,
    /// What is wrong, by route, and whether the printed query was among them.
    Told { wrong: Vec<String>, printed: bool },
}

/// The answers of `query` in `world` against the oracle's.
pub(super) fn judge(world: &World, query: &Query) -> Judged {
    let Ok(parsed) = parse(&query.text) else {
        return Judged::Refused;
    };
    let right = world.expected(&query.oracle, true, &query.header);
    if right.rows.len() > 1500 {
        return Judged::Large;
    }
    let mut wrong = Vec::new();
    let mut fault = |route: &str, what: &str, got: &Result<Answer, String>, right: &Answer| {
        let got = got.as_ref().map_or_else(String::clone, Answer::short);
        let cut = |text: String| text.chars().take(400).collect::<String>();
        wrong.push(format!(
            "{route}: {what}\n    today: {}\n    right: {}",
            cut(got),
            cut(right.short())
        ));
    };
    let off = world.expected(&query.oracle, false, &query.header);
    for (route, got) in world.routes(&query.text, false) {
        if got.as_ref() != Ok(&off) {
            fault(route, "other rows with the rewriting off", &got, &off);
        }
    }
    let request = SparqlQueryRequest::all(format!("{PREFIXES}{}", query.text));
    let told = world.on.execute_query(&request).ok();
    let told = told.and_then(|r| r.completeness).map(|c| c.header());
    let told = told.unwrap_or_default();
    let printed = world
        .on
        .print_query(&format!("{PREFIXES}{}", query.text), PrintForm::Paths);
    let printed = match printed {
        // Standard SPARQL 1.1 has no text search: the printer refuses one.
        Ok(Printed::Query { text, .. }) if searches(&query.text) => {
            Some(("print", Err(format!("printed, with a text search: {text}"))))
        }
        Ok(Printed::Query { text, .. }) => Some((
            "print",
            SparqlParser::new()
                .parse_query(&text)
                .map_err(|e| format!("{text}: {e}"))
                .and_then(|q| evaluate(&world.data.snapshot(), &q, &QueryOptions::default())),
        )),
        _ => None,
    };
    let floors = query.floors(world);
    let told = told.split(';').next().unwrap_or_default();
    let compared = printed.is_some();
    for (route, got) in world.routes(&query.text, true).into_iter().chain(printed) {
        let what = match &got {
            Err(_) => Some("refused"),
            Ok(got) => against(got, &right, &floors, told).or_else(|| copies(got, &off, query)),
        };
        if let Some(what) = what {
            fault(route, &format!("{what}, told {told}"), &got, &right);
        }
    }
    // What the rewriting keeps for itself stays out of the query that runs.
    let options = QueryOptions {
        ql: ql(true),
        ..QueryOptions::default()
    };
    let snapshot = world.data.snapshot();
    let runs = nrese_sparql::prepare_ql_query(&snapshot, &parsed, &options);
    if runs.is_ok_and(|(runs, _)| runs.to_string().contains("?written")) {
        wrong.push(format!(
            "prepared: the rewriting's own mark is in the query\n    {told}"
        ));
    }
    Judged::Told {
        wrong,
        printed: compared,
    }
}

/// How often each row comes.
fn count(answer: &Answer) -> BTreeMap<&[String], usize> {
    let mut counts = BTreeMap::new();
    (answer.rows.iter()).for_each(|row| *counts.entry(&row[..]).or_default() += 1);
    counts
}

/// How the rows of `got` are not the `right` ones, up to those only some of `right` and `floors`
/// have, or break what is `told`.
pub(super) fn against(
    got: &Answer,
    right: &Answer,
    floors: &[Answer],
    told: &str,
) -> Option<&'static str> {
    let (today, all) = (count(got), count(right));
    let mut each: Vec<_> = floors.iter().map(count).collect();
    each.push(all.clone());
    let most = |row| {
        (each.iter())
            .map(|c| c.get(row).copied().unwrap_or(0))
            .max()
    };
    if got.header != right.header {
        Some("another header")
    } else if today.keys().any(|row| most(row) == Some(0)) {
        Some("a row too many")
    } else if today.iter().any(|(row, n)| Some(*n) > most(row)) {
        Some("a row too often")
    } else if (all.keys())
        .any(|row| each.iter().all(|c| c.contains_key(row)) && !today.contains_key(row))
    {
        Some("a row missing")
    } else if told != "unsound" && today.keys().any(|row| !all.contains_key(row)) {
        Some("a wrong row")
    } else if told == "complete" && today.len() < all.len() {
        Some("a row missing")
    } else {
        None
    }
}

/// How often `got` has a row, where that is known (design §3): what the data gives alone stays,
/// and one basic graph pattern adds a row once.
fn copies(got: &Answer, off: &Answer, query: &Query) -> Option<&'static str> {
    let (today, stated) = (count(got), count(off));
    let of = |row| stated.get(row).copied().unwrap_or(0);
    if query.one && today.iter().any(|(row, n)| *n != of(row).max(1)) {
        Some("another number of a row")
    } else if query.grows && (stated.iter()).any(|(row, n)| today.get(row).is_none_or(|m| m < n)) {
        Some("a row too seldom")
    } else {
        None
    }
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// The generator of dataset `case` under the seed.
fn random(case: u64) -> Rng {
    let seed = nrese_seed::seed().unwrap_or(0);
    let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ ((seed << 20) + case + 1).wrapping_mul(0x1_0000_01b3));
    (0..20).for_each(|_| {
        r.below(2);
    });
    r
}

/// Spec: every drawn query's answer keeps what its status promises (module docs), by every route,
/// with the rewriting off and on.
#[test]
fn seeded_random_groups_answer_as_their_status_says() {
    let datasets = number("NRESE_FUZZ_CASES").unwrap_or(DATASETS);
    let (mut judged, mut faults) = (0, Vec::new());
    let (mut refused, mut large, mut unprinted, mut short) = (0, 0, 0, 0);
    for case in 0..datasets {
        let mut r = random(case);
        let data = dataset(&mut r);
        let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
        for _ in 0..QUERIES {
            let Some(query) = query(&mut r) else {
                continue;
            };
            let wrong = match judge(&world, &query) {
                Judged::Refused => {
                    refused += 1;
                    continue;
                }
                Judged::Large => {
                    large += 1;
                    continue;
                }
                Judged::Told { wrong, printed } => {
                    unprinted += usize::from(!printed);
                    wrong
                }
            };
            judged += 1;
            short += usize::from(!query.floors.is_empty());
            if !wrong.is_empty() && faults.len() < 8 {
                let wrong = wrong.join("\n  ");
                faults.push(format!("dataset {case}: {}\n  {wrong}\n{data}", query.text));
            }
        }
    }
    eprintln!(
        "random groups judged: {judged}, {short} of them may miss a row, {unprinted} without \
         their printed query; not judged: {refused} refused, {large} large"
    );
    assert!(faults.is_empty(), "{}", faults.join("\n\n"));
    assert!(judged as u64 >= datasets * QUERIES as u64 / 2, "{judged}");
}
