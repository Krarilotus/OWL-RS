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
//! - in a shape that is known to miss a row ([`Query::may_miss`]), what its status promises:
//!   that much where it says `complete`, no row too many where it says `sound-only`.
//!
//! `NRESE_FUZZ_SEED` moves the cases and `NRESE_FUZZ_CASES` sets how many datasets are drawn,
//! 80 queries each.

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

/// A drawn query, its oracle form and header, and why it may miss a row.
struct Query {
    text: String,
    oracle: String,
    header: Vec<String>,
    /// The label matches stored terms only (design §3): a path to another node uses it, or a
    /// variable predicate, or a `BIND` keeps its two sides apart ([`Group::apart`]).
    may_miss: bool,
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
    if r.chance(40) {
        out.push_str(":s <http://www.ontotext.com/owlim/lucene#score> 7 . ");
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
    /// Variables a search names, and those of all that may be unbound.
    outputs: Vec<String>,
    unbound: Vec<String>,
    binds: Vec<Bind>,
    /// Variables the query doesn't return.
    hidden: Vec<String>,
    may_miss: bool,
    /// A path from the label to itself.
    loops: bool,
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

    /// Whether the `BIND`s keep what stands before them from what stands after (design §3): one
    /// draws a value; or one reads a variable of the triples before it, and one binds a variable
    /// of those after it, or reads one that is bound for certain only there. `later`: a search
    /// gets its word after the rewriting, which knows of nothing the search binds.
    fn apart(&self, later: bool) -> bool {
        let named = |parts: &[(Kind, String)]| -> BTreeSet<String> {
            let parts = parts.iter().filter(|(_, text)| !text.starts_with("BIND"));
            let names = parts.flat_map(|(_, text)| variables(text));
            names.map(str::to_owned).collect()
        };
        let text = self.text();
        let sure = |v: &String| {
            !self.unbound.contains(v) && (!later || text.contains(&format!("{v} :p ")))
        };
        let after = |bind: &Bind| named(&self.parts[bind.at..]);
        let before = |bind: &Bind| named(&self.parts[..bind.at]);
        let up = self.binds.iter().any(|bind| {
            let (before, after) = (before(bind), after(bind));
            let late = |v: &String| after.contains(v) && !(before.contains(v) && sure(v));
            after.contains(&bind.target) || bind.reads.iter().any(late)
        });
        let down = (self.binds.iter()).any(|bind| {
            let before = before(bind);
            bind.reads.iter().any(|v| before.contains(v))
        });
        // A path from the label to itself goes only beside a triple on its side of a `BIND`.
        self.binds.iter().any(|bind| bind.draws)
            || up && down
            || self.loops && !self.binds.is_empty()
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

    /// Something that may use the label.
    fn side(&mut self, r: &mut Rng) {
        let (i, node, subject) = (self.n(), self.node(r), self.subject(r));
        let mut kind = Kind::Triples;
        let text = match r.below(32) {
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
                self.may_miss = true;
                format!("{node} ?q{i} _:m .")
            }
            13 => format!("{node} ?q{i} \"alpha\" . {node} :p _:m ."),
            14 => format!(":z :t <<( {subject} :r :v )>> ."),
            15 | 16 => {
                let (unbound, rank) = (format!("?h{i}"), format!("?r{i}"));
                // Of two variables for the rank the search binds the last.
                let ranks = one(r, &["", ", ?j"]);
                self.outputs.extend([unbound.clone(), rank.clone()]);
                self.unbound.push(unbound.clone());
                self.unbound
                    .extend((!ranks.is_empty()).then(|| rank.clone()));
                let search =
                    format!("?o{i} bds:search \"alpha\", {unbound} ; bds:rank {rank}{ranks} .");
                format!("{search} {subject} :p _:m .")
            }
            17 => format!("{subject} :p _:m ; :rank {} .", self.variable(r)),
            18 | 19 => {
                let graph = format!("?g{i}");
                self.outputs.push(graph.clone());
                self.unbound.push(graph.clone());
                let call = format!("({subject} ?r{i} ?o{i} {graph}) text:query \"alpha\" .");
                format!("{call} {subject} :p _:m .")
            }
            20 => format!("({subject} ?r{i} ?o{i} _:m) text:query \"alpha\" ."),
            // A score beside its search, or in a group without one.
            21 | 22 => format!("{subject} luc:idx \"alpha\" ; :p _:m ."),
            23 => format!("{subject} :p _:m ; luc:score ?r ."),
            24 | 25 => {
                let score = one(r, &["_:m", "_:m", "?r"]);
                format!("{subject} luc:idx \"alpha\" ; luc:score {score} .")
            }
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
        self.push(kind, text);
    }

    /// Something that parts two uses of the label.
    fn between(&mut self, r: &mut Rng) {
        let i = self.n();
        let (v, other) = (self.variable(r), self.variable(r));
        let text = match r.below(17) {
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
                self.may_miss |= [":q+", "(:q*|:t*)"].contains(&path);
                self.loops = true;
                format!("_:m {path} _:m .")
            }
            5 => {
                self.may_miss = true;
                format!(
                    "_:m {} {} .",
                    one(r, &[":q*", ":q+"]),
                    one(r, &["?x", "?z", "_:o"])
                )
            }
            6 => format!("GRAPH :g {{ ?x :p _:g{i} . VALUES ?j{i} {{ 1 }} ?y :p _:g{i} }}"),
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
                self.unbound.push(graph.clone());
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

/// What a group is put into: the text before and after it, the variables that are seen outside
/// (`None`: all), and what stands for the searched word in it.
struct Around {
    before: String,
    after: String,
    seen: Option<Vec<String>>,
    word: &'static str,
}

fn around(r: &mut Rng, inside: &[String]) -> Around {
    let asked = &inside[r.below(inside.len())];
    let hit = format!("BIND(IF(BOUND({asked}), :yes, :no) AS ?hit)");
    let left = one(
        r,
        &[
            "VALUES ?x { :a :b }",
            "?x :t ?left .",
            "?x :p _:left .",
            "VALUES ?y { :a :s }",
            "?left bds:search \"alpha\", ?x .",
            "(?y ?score ?left ?x) text:query \"alpha\" .",
        ],
    );
    let of = |before: String, after: String| Around {
        before,
        after,
        seen: None,
        word: "\"alpha\"",
    };
    let filtering = |before: String| Around {
        seen: Some(variables(left).into_iter().map(str::to_owned).collect()),
        ..of(before, " }".to_owned())
    };
    match r.below(18) {
        0..=2 => of(format!("{left} OPTIONAL {{ "), format!(" }} {hit}")),
        3 => of("{ ".to_owned(), format!(" }} UNION {{ :u :q ?x }} {hit}")),
        4 => filtering(format!("{left} MINUS {{ ")),
        5 | 6 => filtering(format!("{left} FILTER NOT EXISTS {{ ")),
        7 => filtering(format!("{left} FILTER EXISTS {{ ")),
        8 => of("GRAPH ?graph { ".to_owned(), format!(" }} {hit}")),
        9 | 10 => Around {
            word: "?word",
            ..of(
                "VALUES ?word { \"alpha\" } LATERAL { ".to_owned(),
                " }".to_owned(),
            )
        },
        11 => {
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
    (0..1 + r.below(2)).for_each(|_| group.side(r));
    (0..1 + r.below(3)).for_each(|_| group.between(r));
    (0..1 + r.below(2)).for_each(|_| group.side(r));
    if r.chance(8) {
        let v = group.variable(r);
        group.push(Kind::Filter, format!("FILTER(BOUND({v}))"));
    }
    if r.chance(60) {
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
    let Around {
        before,
        after,
        seen,
        word,
    } = around(r, &inside);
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
        for v in variables(text) {
            mentions.entry(v).or_default().insert(input);
        }
    }
    let kept: Vec<&str> = (variables(&body).into_iter())
        .filter(|v| shown.contains(v) || mentions[v].len() > 1)
        .collect();
    let later = word != "\"alpha\"";
    let distinct = one(r, &["", "", "", "", "DISTINCT "]);
    let text = format!("SELECT {distinct}{} WHERE {{ {body} }}", shown.join(" "));
    let mut plain = text.clone();
    for (written, form) in &group.plain {
        plain = plain.replacen(written, form, 1);
    }
    let put_in = |text: String| match text.split_once("LATERAL") {
        Some((values, rest)) if later => {
            format!("{values}LATERAL{}", rest.replace("\"alpha\"", word))
        }
        _ => text,
    };
    Some(Query {
        header: names(&shown),
        // Before its word is put in, a list isn't known for a search's: the label in it counts.
        may_miss: group.may_miss
            || group.apart(later)
            || later && group.text().contains("_:m) text:query"),
        oracle: oracle_form(&put_in(plain), &kept),
        text: put_in(text),
    })
}

/// Whether a printed query may differ: a path before a `text:query` in one sequence, whose node
/// the printer names twice, or a label as a score, which it writes as a variable.
fn printed_apart(text: &str) -> bool {
    text.contains("/text:query") || text.contains("luc:score _:m")
}

/// What is wrong with the answers of `query` in `world`, by route; `None` if it isn't judged: the
/// text is refused (a label used again across a group in braces), or its answer is large.
fn judge(world: &World, query: &Query) -> Option<Vec<String>> {
    let parsed = parse(&query.text).ok()?;
    let right = world.expected(&query.oracle, true, &query.header);
    if right.rows.len() > 1500 {
        return None;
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
        Ok(Printed::Query { text, .. }) if !printed_apart(&query.text) => Some((
            "print",
            SparqlParser::new()
                .parse_query(&text)
                .map_err(|e| format!("{text}: {e}"))
                .and_then(|q| evaluate(&world.data.snapshot(), &q, &QueryOptions::default())),
        )),
        _ => None,
    };
    for (route, got) in world.routes(&query.text, true).into_iter().chain(printed) {
        let what = match &got {
            Err(_) => Some("refused"),
            Ok(_) if query.may_miss && told.starts_with("unsound") => None,
            Ok(got) => {
                let short = query.may_miss && told.starts_with("sound-only");
                against(got, &right, short)
            }
        };
        if let Some(what) = what {
            fault(
                route,
                &format!("{what}, told {}", told.split(';').next()?),
                &got,
                &right,
            );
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
    Some(wrong)
}

/// How `got` breaks what its status promises; `short`: it may miss a row.
fn against(got: &Answer, right: &Answer, short: bool) -> Option<&'static str> {
    let count = |answer: &Answer| {
        let mut counts: BTreeMap<Vec<String>, usize> = BTreeMap::new();
        (answer.rows.iter()).for_each(|row| *counts.entry(row.clone()).or_default() += 1);
        counts
    };
    let (today, oracle) = (count(got), count(right));
    if got.header != right.header {
        Some("another header")
    } else if today.keys().any(|row| !oracle.contains_key(row)) {
        Some("a row too many")
    } else if today.iter().any(|(row, n)| *n > oracle[row]) {
        Some("a row too often")
    } else if !short && today.len() < oracle.len() {
        Some("a row missing")
    } else {
        None
    }
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// The generator of dataset `case` under the seed.
fn random(case: u64) -> Rng {
    let seed = number("NRESE_FUZZ_SEED").unwrap_or(0);
    let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ ((seed << 20) + case + 1).wrapping_mul(0x1_0000_01b3));
    (0..20).for_each(|_| {
        r.below(2);
    });
    r
}

/// Spec: every drawn query's answer keeps what its status promises (module docs), by every route,
/// with the rewriting off and on.
#[test]
fn random_groups_answer_as_their_status_says() {
    let datasets = number("NRESE_FUZZ_CASES").unwrap_or(DATASETS);
    let (mut judged, mut faults) = (0, Vec::new());
    for case in 0..datasets {
        let mut r = random(case);
        let data = dataset(&mut r);
        let world = World::new(&format!("{}{data}", restrictions(AXIOMS)), AXIOMS);
        for _ in 0..QUERIES {
            let Some(query) = query(&mut r) else {
                continue;
            };
            let Some(wrong) = judge(&world, &query) else {
                continue;
            };
            judged += 1;
            if !wrong.is_empty() && faults.len() < 8 {
                let wrong = wrong.join("\n  ");
                faults.push(format!("dataset {case}: {}\n  {wrong}\n{data}", query.text));
            }
        }
    }
    eprintln!("random groups judged: {judged}");
    assert!(faults.is_empty(), "{}", faults.join("\n\n"));
    assert!(judged as u64 >= datasets * QUERIES as u64 / 2, "{judged}");
}
