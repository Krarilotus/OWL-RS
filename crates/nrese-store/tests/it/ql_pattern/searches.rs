//! Text searches beside nodes that a value from outside, or the rewriting, makes one: written shapes,
//! each changed in one place at a time, in each way that a value gets in
//! (docs/design/ql-rewriting.md §3; docs/ops/http-api.md, Full-text search).
//!
//! What is right is read off the text with the values in it ([`by_hand`]): which triples are one search,
//! and what it finds. The oracle of [`super`] reads the rest: no search and no rewriting stands in what
//! it evaluates.
//!
//! Each is asked under canonical answers too, with another name for one mention of a node: the answer
//! is the same.

use super::draws::{Floor, Judged, Query, against, judge};
use super::*;
use std::panic::AssertUnwindSafe;

/// What the word finds in every dataset.
const FOUND: &[(&str, &[&str])] = &[("\"alpha\"", &[":a", ":n"]), ("\"beta\"", &[":b"])];

const LABELS: &str = ":a a :C ; :label \"alpha\" . :b a :C ; :label \"beta\" . :c a :C .
    :n :label \"alpha\" . ";

/// Beside [`LABELS`]: nothing; the property stated, not inferred; statements that look like a search's.
const STORED: &[(&str, &str)] = &[
    ("inferred", ""),
    ("stated", ":a :p :o . :b :p :o . "),
    (
        "statements",
        ":a <http://www.ontotext.com/owlim/lucene#score> 7 ; rdf:first :b ; :q :b .
        :c <http://www.ontotext.com/owlim/lucene#score> :c ; rdf:first :a ; rdf:rest rdf:nil ;
            <http://www.ontotext.com/owlim/lucene#idx> :b .
        :a <http://www.bigdata.com/rdf/search#search> \"alpha\" . ",
    ),
];

/// Another name of `:a`.
const ALSO: &str = ":also";

/// How the values outside meet the pattern: put in, or joined.
const FRAMES: [&str; 4] = ["LATERAL", "FILTER EXISTS", "FILTER NOT EXISTS", ""];

/// What else may give the values outside an `EXISTS`, beside a `VALUES` next to it: the text shows of the first
/// that they are there, of the second not, and the others stand outside another `EXISTS`, each with something else
/// between the two.
const GIVEN: [&str; 6] = [
    "BIND",
    "OPTIONAL",
    "two levels out, a VALUES",
    "two levels out, a BIND",
    "two levels out, an OPTIONAL",
    "two levels out, nothing",
];

type Triple = [String; 3];

/// A pattern, and the solutions outside it.
#[derive(Clone)]
struct Shape {
    outside: Vec<String>,
    rows: Vec<Vec<String>>,
    triples: Vec<Triple>,
    /// Two terms of a `FILTER(sameTerm(…))` of the user's in the pattern.
    condition: Option<[String; 2]>,
}

/// Each shape: the variables outside, their solutions, and the pattern's triples.
const SHAPES: &[(&str, &str, &str, &str)] = &[
    (
        "a score with a blank node",
        "",
        "",
        "?y luc:idx \"alpha\" . ?y :p _:m . ?x luc:idx \"alpha\" . ?x luc:score _:s . _:s :p _:m",
    ),
    (
        "a list's item from outside",
        "?x",
        ":a",
        "_:h rdf:first ?x . _:h rdf:rest rdf:nil . _:h luc:idx \"alpha\" . _:h :p _:m . :a :p _:m . :a luc:score ?r",
    ),
    (
        "a call's node from outside",
        "?z",
        ":a",
        "?z :p _:m . ?z luc:idx \"alpha\" . :a :p _:m . :a luc:score ?r",
    ),
    (
        "two nodes from outside",
        "?z ?y",
        ":a :a , :a :b",
        "?z :p _:m . ?z luc:idx \"alpha\" . ?y :p _:m . ?y luc:score ?r",
    ),
    (
        "an item of a search's node",
        "?w",
        "\"alpha\"",
        "?x luc:idx ?w . ?x rdf:first _:h . _:h rdf:first ?y . _:h rdf:rest rdf:nil . _:h luc:idx \"alpha\" . ?y luc:score ?r . ?y :p _:m . :a :p _:m",
    ),
    (
        "a score of one of two searches",
        "?x",
        "UNDEF , :a",
        "?x luc:idx \"alpha\" . ?x luc:score ?r . ?x :p _:m . ?y luc:idx \"alpha\" . ?y :p _:m",
    ),
    (
        "no value for either node",
        "?x ?y",
        "UNDEF UNDEF , :a UNDEF",
        "?x luc:idx \"alpha\" . ?x luc:score ?r . ?x :p _:m . ?y luc:idx \"beta\" . ?y :p _:m",
    ),
    (
        "a cell's predicate from outside",
        "?op",
        "rdf:first",
        "?y luc:idx \"alpha\" . ?y :p _:m . _:h ?op ?x . _:h rdf:rest rdf:nil . _:h luc:idx \"alpha\" . ?x :p _:m",
    ),
    (
        "a score's predicate from outside",
        "?op",
        "luc:score",
        "?y luc:idx \"alpha\" . ?y :p _:m . ?x luc:idx \"alpha\" . ?x ?op _:s . _:s :p _:m",
    ),
    (
        "a call's predicate from outside",
        "?op",
        "luc:idx",
        "?x luc:idx \"alpha\" . ?x luc:score ?r . ?x :p _:m . ?y ?op \"beta\" . ?y :p _:m",
    ),
    (
        "a list's word from outside",
        "?w",
        ":b , UNDEF , \"alpha\"",
        "_:h rdf:first ?x . _:h rdf:rest rdf:nil . _:h luc:idx ?w . _:h :p _:m . :a :p _:m",
    ),
    (
        "a list two calls share",
        "?y",
        "UNDEF",
        "?x text:query _:h . ?x :p _:m . ?x luc:idx \"alpha\" . ?x luc:score ?r . ?y text:query _:h . ?y :p _:m . _:h rdf:first \"alpha\" . _:h rdf:rest rdf:nil",
    ),
    (
        "two lists with one end",
        "?y",
        "UNDEF",
        "?x text:query _:l . ?x :p _:m . _:l rdf:first :label . _:l rdf:rest _:h . ?y text:query _:h . ?y :p _:m . _:h rdf:first \"alpha\" . _:h rdf:rest rdf:nil . ?x luc:idx \"alpha\" . ?x luc:score ?r",
    ),
    (
        "one node that a predicate makes two",
        "?op",
        "rdf:first , :q",
        "_:h ?op ?x . _:h rdf:rest rdf:nil . _:h luc:idx \"alpha\" . _:h luc:score ?r . _:h :p _:m . :a :p _:m",
    ),
    (
        "a rank that another one leaves empty",
        "?w",
        "\"alpha\"",
        ":a :p _:m . ?y :p _:m . ?l bds:search ?w . ?l bds:rank ?y . ?l bds:rank ?r",
    ),
    (
        "a second object of a call",
        "",
        "",
        "?x text:query \"alpha\" . ?x :p _:m . ?l bds:search \"beta\" . ?l bds:search ?y . ?y :p _:m",
    ),
    (
        "an option's name from outside",
        "?op",
        "bds:maxRank , bds:rank",
        "?l bds:search \"alpha\" . ?l ?op ?y . ?y :p _:m . :a :p _:m",
    ),
    (
        "an option's name from outside, on a node without one",
        "?op",
        "bds:maxRank , bds:rank",
        "_:l bds:search \"alpha\" . _:l ?op ?y . ?y :p _:m . :a :p _:m",
    ),
    (
        "a literal's call from outside",
        "?op",
        "bds:search",
        "?l ?op \"alpha\" . ?l :p _:m . :a :p _:m",
    ),
    (
        "two nodes without a name",
        "?w",
        "\"alpha\"",
        "_:x luc:idx ?w . _:x luc:score ?r . _:x :label ?l . _:x :p _:m . _:y luc:idx \"alpha\" . _:y :p _:m",
    ),
    (
        "a score on a constant",
        "?z",
        "UNDEF",
        ":a luc:idx \"alpha\" . :a :p _:m . :a luc:score ?r . ?z :p _:m",
    ),
];

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

impl Shape {
    fn new(outside: &str, rows: &str, triples: &str) -> Self {
        let rows = rows.split(" , ").map(words).filter(|row| !row.is_empty());
        let triple = |t: &str| words(t).try_into().expect("three terms");
        Self {
            outside: words(outside),
            rows: rows.collect(),
            triples: triples.split(" . ").map(triple).collect(),
            condition: None,
        }
    }

    fn pattern(&self) -> String {
        let triples: Vec<String> = self.triples.iter().map(|t| t.join(" ")).collect();
        let asked = self.condition.as_ref().map(asked).unwrap_or_default();
        format!("{}{asked}", triples.join(" . "))
    }

    /// The variables a query over `frame` returns: not what a score binds, which the oracle doesn't know.
    fn returned(&self, frame: &str) -> Vec<String> {
        let mut out = self.outside.clone();
        if !frame.contains("EXISTS") {
            out.extend(self.triples.iter().flatten().cloned());
        }
        let scores: Vec<&String> = (self.triples.iter())
            .filter(|t| t[1] == "luc:score" || t[1].starts_with("bds:") || t[1].starts_with('?'))
            .map(|t| &t[2])
            .collect();
        let known = |v: &String| {
            !scores.contains(&v) || self.triples.iter().any(|t| t[0] == *v || t[1] == *v)
        };
        out.retain(|v| v.starts_with('?') && known(v));
        out.sort();
        out.dedup();
        out
    }

    fn values(&self, rows: &[Vec<String>]) -> String {
        if self.outside.is_empty() {
            return String::new();
        }
        let rows: Vec<String> = rows.iter().map(|r| format!("({})", r.join(" "))).collect();
        format!(
            "VALUES ({}) {{ {} }}",
            self.outside.join(" "),
            rows.join(" ")
        )
    }

    /// The pattern, and its condition, with the values of `row` in it.
    fn put_in(&self, row: &[String]) -> (Vec<Triple>, Option<[String; 2]>) {
        let put = |term: &String| {
            let at = self.outside.iter().position(|v| v == term);
            let value = at.map(|at| &row[at]).filter(|value| *value != "UNDEF");
            value.unwrap_or(term).clone()
        };
        let triples = self.triples.iter().map(|t| t.each_ref().map(put));
        let condition = self.condition.as_ref().map(|c| c.each_ref().map(put));
        (triples.collect(), condition)
    }

    /// The shapes that differ from this one in one place, each with what was changed.
    fn changed(&self) -> Vec<(String, Self)> {
        let mut out = vec![("as written".to_owned(), self.clone())];
        let mut with = |what: String, change: &dyn Fn(&mut Self)| {
            let mut shape = self.clone();
            change(&mut shape);
            out.push((what, shape));
        };
        for (n, triple) in self.triples.iter().enumerate() {
            for end in [0, 2] {
                if [":a", ":b"].contains(&triple[end].as_str()) {
                    with(format!("a name for {} in {n}", triple[end]), &|s| {
                        s.triples[n][end] = "?v".to_owned();
                    });
                } else if triple[end].starts_with('?') {
                    with(format!(":a for {} in {n}", triple[end]), &|s| {
                        s.triples[n][end] = ":a".to_owned();
                    });
                }
            }
            // Not where nothing is searched for any more.
            let may = |t: &Triple| ["luc:idx", "text:query", "bds:search"].contains(&&*t[1]);
            let others = self.triples.iter().enumerate().filter(|(at, _)| *at != n);
            if others
                .into_iter()
                .any(|(_, t)| may(t) || t[1].starts_with('?'))
            {
                with(format!("without {}", triple.join(" ")), &|s| {
                    s.triples.remove(n);
                });
            }
        }
        for (n, row) in self.rows.iter().enumerate() {
            for (at, value) in row.iter().enumerate() {
                for other in ["UNDEF", ":a", ":b"] {
                    if value != other {
                        let name = &self.outside[at];
                        with(format!("{other} for {name} in solution {n}"), &|s| {
                            s.rows[n][at] = other.to_owned();
                        });
                    }
                }
            }
        }
        with("backwards".to_owned(), &|s| s.triples.reverse());
        with("the last first".to_owned(), &|s| s.triples.rotate_right(1));
        let called = |t: &&Triple| ["luc:idx", "text:query"].contains(&t[1].as_str());
        let mut nodes: Vec<&String> = self.triples.iter().filter(called).map(|t| &t[0]).collect();
        nodes.sort();
        nodes.dedup();
        let named = nodes.iter().filter(|node| node.starts_with('?'));
        for (n, node) in named.clone().enumerate() {
            let others = named.clone().skip(n + 1).map(|other| other.as_str());
            for other in others.chain([":a"]) {
                with(format!("and FILTER(sameTerm({node}, {other}))"), &|s| {
                    s.condition = Some([node.to_string(), other.to_owned()]);
                });
            }
        }
        for more in [
            "luc:score ?more",
            "luc:idx \"alpha\"",
            "luc:idx \"beta\"",
            ":p _:more",
        ] {
            for node in &nodes {
                with(format!("and {node} {more}"), &|s| {
                    s.triples
                        .push(words(&format!("{node} {more}")).try_into().unwrap());
                });
            }
        }
        out
    }

    /// The shapes with another name for one mention of `:a`.
    fn renamed(&self) -> Vec<(String, Self)> {
        let mentions = |shape: &mut Self, at: usize| {
            let terms = shape.rows.iter_mut().flatten();
            let mut terms = terms.chain(shape.triples.iter_mut().flatten());
            let mention = terms.by_ref().filter(|term| *term == ":a").nth(at);
            mention.map(|term| *term = ALSO.to_owned())
        };
        let other = |at| {
            let mut shape = self.clone();
            mentions(&mut shape, at).map(|()| (format!("another name for :a, mention {at}"), shape))
        };
        (0..).map_while(other).collect()
    }

    /// The query over `frame`, with its oracle form.
    fn query(&self, frame: &str) -> Query {
        self.query_given(frame, "VALUES")
            .expect("a `VALUES` gives all")
    }

    /// The same with the values outside given in another way ([`GIVEN`]), if it can give them.
    fn query_given(&self, frame: &str, given: &str) -> Option<Query> {
        let outside = match given {
            "OPTIONAL" => format!("OPTIONAL {{ {} }}", self.values(&self.rows)),
            "BIND" => {
                let [row] = &self.rows[..] else { return None };
                if row.contains(&"UNDEF".to_owned()) {
                    return None;
                }
                let binds = self.outside.iter().zip(row);
                binds
                    .map(|(v, value)| format!("BIND({value} AS {v}) "))
                    .collect()
            }
            _ => self.values(&self.rows),
        };
        let returned = self.returned(frame);
        let head = match returned.is_empty() {
            true => "SELECT DISTINCT (1 AS ?one)".to_owned(),
            false => format!("SELECT DISTINCT {}", returned.join(" ")),
        };
        let group = |values: &str, pattern: &str| match frame {
            "" => format!("{values} {pattern}"),
            frame => format!("{values} {frame} {{ {pattern} }}"),
        };
        let body = match given.strip_prefix("two levels out, ") {
            Some(between) => {
                let between = match between {
                    "a VALUES" => "VALUES ?k { 1 }",
                    "a BIND" => "BIND(1 AS ?k)",
                    "an OPTIONAL" => "OPTIONAL { :a :none ?k }",
                    _ => "",
                };
                let inner = group(between, &self.pattern());
                format!("{outside} FILTER EXISTS {{ {inner} }}")
            }
            None => group(&outside, &self.pattern()),
        };
        let text = format!("{head} WHERE {{ {body} }}");
        let none = [vec!["UNDEF".to_owned(); self.outside.len()]];
        let rows = match self.rows.is_empty() {
            true => &none[..],
            false => &self.rows[..],
        };
        let each: Vec<String> = (rows.iter().enumerate())
            .map(|(n, row)| {
                let (put, condition) = match frame {
                    "" => (self.triples.clone(), self.condition.clone()),
                    _ => self.put_in(row),
                };
                let condition = condition.as_ref().map(asked).unwrap_or_default();
                let values = self.values(std::slice::from_ref(row));
                // A label stands in one group only.
                let put = by_hand(&put).replace("_:", &format!("_:of{n}"));
                let put = format!("{put} {condition}");
                match frame.contains("EXISTS") {
                    true => format!("{{ {} }}", group(&values, &put)),
                    false => format!("{{ {values} {put} }}"),
                }
            })
            .collect();
        let right = format!("{head} WHERE {{ {} }}", each.join(" UNION "));
        let kept: Vec<&str> = returned.iter().map(String::as_str).collect();
        let held = oracle_form(&right, &kept);
        // An EXISTS returns what stands outside it. A variable that has no value there is free inside, and
        // may stand for an individual without a name, which the answer may miss.
        let (oracle, floors) = match frame.contains("EXISTS") {
            true if rows.iter().flatten().any(|value| value == "UNDEF") => {
                (right, vec![Floor::Named(held)])
            }
            true => (right, Vec::new()),
            false => (held, Vec::new()),
        };
        let header = match returned.is_empty() {
            true => vec!["one".to_owned()],
            false => names(&kept),
        };
        Some(Query {
            text,
            oracle,
            header,
            floors,
            one: false,
            grows: false,
        })
    }
}

fn asked([one, other]: &[String; 2]) -> String {
    format!(" FILTER(sameTerm({one}, {other}))")
}

/// A pattern with its values in it, each search written as what it finds: a call is a triple whose word is
/// a literal, or a list that ends in one; it searches for its subject, or for the item of a list there; the
/// first score on the node of a `luc:` call is its own. A `bds:search` finds the literal itself; of its ranks the last
/// is given, and what else is written on it in that vocabulary asks for nothing. All else is a statement.
fn by_hand(triples: &[Triple]) -> String {
    // The items of the list at `node`, and the places of its cells.
    let list = |node: &str| {
        let (mut items, mut cells, mut node) = (Vec::new(), Vec::new(), node.to_owned());
        while node.starts_with("_:") && cells.len() < 8 {
            let cell = |p: &str| triples.iter().position(|t| t[0] == node && t[1] == p);
            let (first, rest) = (cell("rdf:first")?, cell("rdf:rest")?);
            items.push(triples[first][2].clone());
            cells.extend([first, rest]);
            node = triples[rest][2].clone();
        }
        (node == "rdf:nil" && !items.is_empty()).then_some((items, cells))
    };
    let (mut taken, mut found) = (Vec::new(), Vec::new());
    for (n, [subject, predicate, object]) in triples.iter().enumerate() {
        let (word, mut cells) = match predicate.as_str() {
            "text:query" => match list(object) {
                Some((items, cells)) => (items.last().cloned(), cells),
                None => (Some(object.clone()), Vec::new()),
            },
            "luc:idx" => (Some(object.clone()), Vec::new()),
            _ => continue,
        };
        let word = word.filter(|word| word.starts_with('"'));
        let Some(word) = word else { continue };
        let node = match list(subject) {
            Some((items, more)) => {
                cells.extend(more);
                items[0].clone()
            }
            None => subject.clone(),
        };
        taken.push(n);
        taken.extend(cells);
        found.push((node, word, predicate == "luc:idx"));
    }
    // A blank node that is found is a node of the data: a name stands for it.
    let (mut out, mut named) = (String::new(), Vec::new());
    for (n, [subject, predicate, object]) in triples.iter().enumerate() {
        let its = found
            .iter()
            .any(|(node, _, scored)| *scored && node == subject);
        let first = || {
            triples[..n]
                .iter()
                .all(|t| t[0] != *subject || t[1] != *predicate)
        };
        if predicate == "luc:score" && its && !object.starts_with("_:") && first() {
            taken.push(n);
            // A value that is no score of its.
            if !object.starts_with('?') {
                out.push_str("FILTER(false) ");
            }
        }
    }
    let literal = |n: usize| {
        let [subject, predicate, object] = &triples[n];
        let node = subject.starts_with('?') || subject.starts_with("_:");
        node && predicate == "bds:search" && object.starts_with('"')
    };
    for call in (0..triples.len()).filter(|n| literal(*n)) {
        let [node, _, word] = &triples[call];
        let its = |n: &usize| triples[*n][0] == *node && triples[*n][1].starts_with("bds:");
        let its: Vec<usize> = (0..triples.len()).filter(its).collect();
        let rank = its.iter().rfind(|n| triples[**n][1] == "bds:rank");
        match rank.map(|n| triples[*n][2].as_str()) {
            Some(rank) if rank.starts_with('?') => {
                out.push_str(&format!("VALUES {rank} {{ 1 }} "));
            }
            Some(rank) if !rank.starts_with("_:") => out.push_str("FILTER(false) "),
            _ => {}
        }
        let name = node.replace("_:", "?blank_");
        out.push_str(&format!("VALUES {name} {{ {word} }} "));
        named.push(node.clone());
        taken.extend(its);
    }
    for (node, word, _) in &found {
        let hits = FOUND.iter().find(|(w, _)| w == word).expect("a word").1;
        let name = match node.strip_prefix("_:") {
            Some(label) => {
                named.push(node.clone());
                format!("?blank_{label}")
            }
            None => node.clone(),
        };
        match name.starts_with('?') {
            true => out.push_str(&format!("VALUES {name} {{ {} }} ", hits.join(" "))),
            false if hits.contains(&name.as_str()) => {}
            false => out.push_str("FILTER(false) "),
        }
    }
    for (n, triple) in triples.iter().enumerate() {
        if !taken.contains(&n) {
            let written = triple.each_ref().map(|term| match named.contains(term) {
                true => term.replace("_:", "?blank_"),
                false => term.clone(),
            });
            out.push_str(&format!("{} . ", written.join(" ")));
        }
    }
    out
}

/// A store of `data` that gives `:a` and [`ALSO`] one name.
fn canonical(data: &str) -> StoreService {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    std::fs::write(
        &file,
        format!("{TRIG_PREFIXES}{data} :a owl:sameAs {ALSO} ."),
    )
    .unwrap();
    let config = StoreConfig {
        ql_rewriting: nrese_store::QlRewritingMode::On,
        equality_compact: true,
        equality_canonical_answers: true,
        ..StoreConfig::in_memory()
    };
    let store = loaded(&file, config, Ruleset::Owl2Rl);
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    store
}

/// What is wrong with the answer to `text`, which is `query` with another name in it.
fn other_name(world: &World, store: &StoreService, query: &Query, text: &str) -> Option<String> {
    let right = world.expected(&query.oracle, true, &query.header);
    let request = SparqlQueryRequest::all(format!("{PREFIXES}{text}"));
    let result = match store.execute_query(&request) {
        Ok(result) => result,
        Err(e) => return Some(format!("{text}: {e}")),
    };
    let told = result.completeness.expect("a status").header();
    let (variables, rows) = solutions(&result.payload);
    let mut got = Answer::new(&variables, rows);
    let (one, other) = ("<http://e/a>", "<http://e/also>");
    for cell in got.rows.iter_mut().flatten().filter(|cell| *cell == other) {
        *cell = one.to_owned();
    }
    got.rows.sort();
    let told = told.split(';').next().unwrap_or_default();
    let what = against(&got, &right, &query.floors(world), told)?;
    Some(format!(
        "{text}\n  {what}, told {told}\n    today: {}\n    right: {}",
        got.short(),
        right.short()
    ))
}

/// Spec (docs/ops/http-api.md, Full-text search; SPARQL 1.1 §18.6): which triples are one search is what the
/// query's text says with the values from outside in it, whatever the rewriting makes one.
#[test]
fn a_search_is_what_the_text_says_with_its_values() {
    let only = std::env::var("NRESE_SEARCH_SHAPE").unwrap_or_default();
    let (mut judged, mut refused) = (0, 0);
    let mut wrong: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (stored, more) in STORED {
        let data = format!("{}{LABELS}{more}", restrictions(AXIOMS));
        let world = World::new(&data, AXIOMS);
        let canonical = canonical(&data);
        for (name, outside, rows, triples) in SHAPES.iter().filter(|s| s.0.contains(&*only)) {
            let written = Shape::new(outside, rows, triples);
            for (frame, (change, shape)) in
                (FRAMES.iter()).flat_map(|f| written.renamed().into_iter().map(move |s| (f, s)))
            {
                judged += 1;
                let (right, asked) = (written.query(frame), shape.query(frame));
                if let Some(told) = other_name(&world, &canonical, &right, &asked.text) {
                    let at = format!("{name} | {} | {stored}, canonical", frame.trim());
                    wrong
                        .entry(at)
                        .or_default()
                        .push(format!("{change}: {told}"));
                }
            }
            let changed = (written.changed().into_iter())
                .flat_map(|(change, shape)| FRAMES.map(|f| (change.clone(), f, shape.query(f))));
            // Two solutions further out: what stands between must not lose which is which.
            let mut two = written.clone();
            if let [row] = &written.rows[..] {
                two.rows.push(vec![":b".to_owned(); row.len()]);
            }
            let (written, two) = (&written, &two);
            let given = GIVEN.iter().flat_map(|given| {
                (["FILTER EXISTS", "FILTER NOT EXISTS"].into_iter()).filter_map(move |frame| {
                    let shape = match given.starts_with("two") {
                        true => two,
                        false => written,
                    };
                    let query = shape.query_given(frame, given)?;
                    Some((format!("given by {given}"), frame, query))
                })
            });
            for (change, frame, query) in changed.chain(given) {
                {
                    let judged_now =
                        std::panic::catch_unwind(AssertUnwindSafe(|| judge(&world, &query)));
                    let now = judged_now.unwrap_or_else(|_| Judged::Told {
                        wrong: vec!["it can't be judged".to_owned()],
                        printed: false,
                    });
                    match now {
                        Judged::Refused | Judged::Large => refused += 1,
                        Judged::Told { wrong: told, .. } => {
                            judged += 1;
                            if !told.is_empty() {
                                let at = format!("{name} | {} | {stored}", frame.trim());
                                let told = format!(
                                    "{change}: {}\n  by hand: {}\n  {}",
                                    query.text,
                                    query.oracle,
                                    told.join("\n  ")
                                );
                                wrong.entry(at).or_default().push(told);
                            }
                        }
                    }
                }
            }
        }
    }
    let faults: usize = wrong.values().map(Vec::len).sum();
    eprintln!("shapes judged: {judged}, {faults} wrong; not judged: {refused}");
    let mut fresh = Vec::new();
    let mut listed = known(&only);
    for (at, told) in &wrong {
        eprintln!("SHAPE {at}: {} wrong", told.len());
        for told in told {
            let change = told.split(": ").next().unwrap_or_default();
            if !listed.remove(&(at.clone(), change.to_owned())) {
                fresh.push(format!("{at} # {told}"));
            }
        }
    }
    fresh.iter().for_each(|told| eprintln!("NOT LISTED {told}"));
    listed
        .iter()
        .for_each(|(at, change)| eprintln!("LISTED, RIGHT NOW {at} # {change}"));
    assert_eq!(
        (fresh.len(), listed.len()),
        (0, 0),
        "not listed; listed and right"
    );
}

/// The shapes in `searches-wrong.txt`, each in an `EXISTS` and in a `NOT EXISTS`, or in one if it says so.
fn known(only: &str) -> BTreeSet<(String, String)> {
    let lines = include_str!("searches-wrong.txt").lines();
    let shapes = lines.filter(|l| !l.starts_with('#') && l.contains(only));
    let mut out = BTreeSet::new();
    for (at, changes) in shapes.filter_map(|l| l.split_once(" # ")) {
        let mut at = at.split(" | ");
        let (shape, stored, only) = (at.next().unwrap(), at.next().unwrap(), at.next());
        for frame in ["EXISTS", "NOT EXISTS"] {
            let here = only.is_none_or(|only| only == frame);
            for change in changes.split(" ; ").filter(|_| here) {
                let at = format!("{shape} | FILTER {frame} | {stored}");
                out.insert((at, change.to_owned()));
            }
        }
    }
    out
}
