//! Data for the fast suite (`benches/fast`): `perf_lab generate KIND OUT [key=value]...`.
//!
//! Every kind is deterministic for its parameters and seed, written as N-Triples (RDF 1.2
//! where it holds triple terms; the multi-graph kinds `geo4` and `social4` as N-Quads over four
//! named graphs, `ex:graph0` to `ex:graph3`, `listed` over more; `turtle` as Turtle), and computes here,
//! independently of the store, the answers the suite checks before a time counts. They go to standard output as one JSON
//! object (`expect`), with the statement count and the parameters used. Kinds that need
//! commits also write `OUT.commits.ru`: one SPARQL update per line, one commit each;
//! `support-stress` also writes its reader (`OUT.reader`) and that reader's own updates
//! (`OUT.updates.ru`, one request per line); `documents` also writes `OUT.brf` and `OUT.rdf`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};

use serde_json::{Map, Value, json};

const EX: &str = "http://example.org/fast/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const GEO: &str = "http://www.opengis.net/ont/geosparql#";

/// SplitMix64: small, fast, and the same everywhere.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Skewed towards small values: about a power law over `0..n`.
    fn skewed(&mut self, n: u64) -> u64 {
        ((n as f64).powf(self.unit()) as u64)
            .saturating_sub(1)
            .min(n - 1)
    }
}

/// An N-Triples writer that counts its statements; with `spread`, N-Quads: statement n
/// (from 1) in graph n mod 4, every third one also in the next graph (as the merged-joins
/// A-B-B-As spread the fast suite's data, 19 Oct 2026).
struct Nt {
    out: BufWriter<File>,
    count: u64,
    spread: bool,
}

impl Nt {
    fn t(&mut self, s: &str, p: &str, o: &str) -> std::io::Result<()> {
        self.count += 1;
        if !self.spread {
            return writeln!(self.out, "{s} {p} {o} .");
        }
        let g = self.count % 4;
        self.q(s, p, o, g)?;
        if self.count.is_multiple_of(3) {
            self.q(s, p, o, (g + 1) % 4)?;
        }
        Ok(())
    }

    /// A statement in named graph `ex:graph{g}`, not counted.
    fn q(&mut self, s: &str, p: &str, o: &str, g: u64) -> std::io::Result<()> {
        writeln!(self.out, "{s} {p} {o} <{EX}graph{g}> .")
    }
}

fn ex(local: impl std::fmt::Display) -> String {
    format!("<{EX}{local}>")
}

fn rdf(local: &str) -> String {
    format!("<{RDF}{local}>")
}

fn rdfs(local: &str) -> String {
    format!("<{RDFS}{local}>")
}

fn owl(local: &str) -> String {
    format!("<{OWL}{local}>")
}

fn typed(lexical: impl std::fmt::Display, datatype: &str) -> String {
    format!("\"{lexical}\"^^<{XSD}{datatype}>")
}

/// `key=value` parameters, with defaults.
struct Params(BTreeMap<String, String>);

impl Params {
    fn get(&self, key: &str, default: u64) -> u64 {
        self.0
            .get(key)
            .and_then(|v| v.replace('_', "").parse().ok())
            .unwrap_or(default)
    }
}

type Expect = Map<String, Value>;

/// `perf_lab generate KIND OUT [key=value]...`
pub fn main(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [kind, out, rest @ ..] = args else {
        return Err("usage: perf_lab generate KIND OUT [key=value]...".into());
    };
    let params = Params(
        rest.iter()
            .filter_map(|a| a.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned())))
            .collect(),
    );
    let mut nt = Nt {
        out: BufWriter::with_capacity(1 << 20, File::create(out)?),
        count: 0,
        spread: kind == "social4",
    };
    let mut rng = Rng(params.get("seed", 1));
    let commits = format!("{out}.commits.ru");
    let mut expect = match kind.as_str() {
        "social" | "social4" => social(&params, &mut rng, &mut nt, out)?,
        "geo4" => geo4(&params, &mut rng, &mut nt)?,
        "hierarchy" => hierarchy(&params, &mut rng, &mut nt)?,
        "clique" => clique(&params, &mut rng, &mut nt, &commits)?,
        "sameas" => sameas(&params, &mut nt, &commits)?,
        "eq-addon" => eq_addon(&params, &mut nt)?,
        "fed-chain" => fed_chain(&params, &mut nt)?,
        "sameas-giant" => sameas_giant(&params, &mut nt, &commits)?,
        "first-load" => first_load(&params, &commits)?,
        "dense" => dense(&params, &mut rng, &mut nt)?,
        "chain" => chain(&params, &mut nt)?,
        "layered" => layered(&params, &mut rng, &mut nt, &commits)?,
        "entities" => entities(&params, &mut rng, &mut nt, false)?,
        "entities-turtle" => entities(&params, &mut rng, &mut nt, true)?,
        "churn" => {
            gate_shapes(&params, out)?;
            churn(&params, &mut nt, &commits)?
        }
        "documents" => documents(&params, &mut nt, out)?,
        "kinds" => kinds(&params, &mut nt)?,
        "room" => room(&params, &mut nt)?,
        "classed" => classed(&params, &mut nt)?,
        "labels" => labels(&params, &mut nt)?,
        "outer" => outer(&params, &mut nt)?,
        "listed" => listed(&params, &mut nt)?,
        "pages" => pages(&params, &mut nt)?,
        "ql-memberships" => ql_memberships(&params, &mut nt, &commits)?,
        "batches" => batches(&params, &mut nt, &commits)?,
        "geo" => geo(&params, &mut rng, &mut nt)?,
        "tiny" => tiny(&params, &mut nt)?,
        "text" => text(&params, &mut rng, &mut nt, out)?,
        "vectors" => vectors(&params, &mut rng, &mut nt)?,
        "rdf12" => rdf12(&params, &mut rng, &mut nt)?,
        "turtle" => turtle(&params, &mut nt)?,
        "graph" => graph(&params, &mut rng, &mut nt)?,
        "takers" => takers(&params, &mut rng, &mut nt)?,
        "twins" => twins(&params, &mut rng, &mut nt, out)?,
        "dl-transitive" => dl_transitive(&params, &mut nt)?,
        "dl-number" => dl_number(&params, &mut nt)?,
        "dl-nominals" => dl_nominals(&params, &mut nt)?,
        "dl-datatypes" => dl_datatypes(&params, &mut nt)?,
        "dl-roles" => dl_roles(&params, &mut nt)?,
        "dl-keys" => dl_keys(&params, &mut nt)?,
        "dl-number-fragment" => dl_number_fragment(&mut nt)?,
        "el" => el(&params, &mut rng, &mut nt)?,
        "horn" => horn(&params, &mut rng, &mut nt)?,
        "support-stress" => support_stress(&params, &mut nt, out, &commits)?,
        other => return Err(format!("unknown kind {other}").into()),
    };
    nt.out.flush()?;
    expect.insert("statements".into(), json!(nt.count));
    let used: Map<String, Value> = params.0.into_iter().map(|(k, v)| (k, json!(v))).collect();
    println!(
        "{}",
        json!({"kind": kind, "params": used, "expect": expect})
    );
    Ok(())
}

/// A social network for the query shapes: people who follow each other (each person
/// closes a directed triangle and a 4-cycle with its neighbours), posts with authors,
/// dates, tags and likes, a tag hierarchy. About 27 statements per person. `paths=1` adds, after
/// all that, what the path cases ask about ([`path_ends`]), `moves=1` what the update cases
/// move ([`moves`]).
fn social(p: &Params, rng: &mut Rng, nt: &mut Nt, out: &str) -> std::io::Result<Expect> {
    let n = p.get("people", 300_000);
    let words = 5000;
    let (person, name, age, born, city, follows) = (
        ex("Person"),
        ex("name"),
        ex("age"),
        ex("born"),
        ex("city"),
        ex("follows"),
    );
    let (mut contains, mut starts, mut born_1990s, mut follow_edges) = (0u64, 0u64, 0u64, 0u64);
    let mut over_60 = 0u64;
    let paths = p.get("paths", 0) == 1;
    let mut followed = Vec::new();
    for i in 0..n {
        let u = ex(format!("u{i}"));
        nt.t(&u, &rdf("type"), &person)?;
        let text = format!("user {i} w{} w{}", rng.skewed(words), rng.skewed(words));
        contains += u64::from(text.contains("w42"));
        starts += u64::from(text.starts_with("user 7"));
        nt.t(&u, &name, &format!("\"{text}\"@en"))?;
        let years = 18 + rng.below(70);
        over_60 += u64::from(years > 60);
        nt.t(&u, &age, &typed(years, "integer"))?;
        let year = 1950 + rng.below(55);
        born_1990s += u64::from((1990..2000).contains(&year));
        let date = format!("{year}-{:02}-{:02}", 1 + rng.below(12), 1 + rng.below(28));
        nt.t(&u, &born, &typed(date, "date"))?;
        nt.t(&u, &city, &ex(format!("c{}", i % 1000)))?;
        // 1, 2 and n-3 close a directed triangle; 1, 1, 1, n-3 a 4-cycle. Five more at random.
        let mut targets = BTreeSet::from([(i + 1) % n, (i + 2) % n, (i + n - 3) % n]);
        while targets.len() < 8 {
            let t = rng.below(n);
            if t != i {
                targets.insert(t);
            }
        }
        for t in &targets {
            nt.t(&u, &follows, &ex(format!("u{t}")))?;
            follow_edges += 1;
        }
        if paths {
            followed.push(targets);
        }
    }
    let tags = 2000;
    for t in 0..tags {
        let tag = ex(format!("t{t}"));
        nt.t(&tag, &rdfs("label"), &format!("\"tag {t}\""))?;
        if t > 0 {
            nt.t(&tag, &ex("broader"), &ex(format!("t{}", (t - 1) / 10)))?;
        }
    }
    let posts = 2 * n;
    let mut titled = 0u64;
    let mut duplicates = 0u64;
    let mut used_tags = BTreeSet::new();
    for j in 0..posts {
        let post = ex(format!("p{j}"));
        nt.t(&post, &ex("author"), &ex(format!("u{}", rng.below(n))))?;
        let created = format!(
            "{}-{:02}-{:02}T{:02}:{:02}:00",
            2020 + rng.below(6),
            1 + rng.below(12),
            1 + rng.below(28),
            rng.below(24),
            rng.below(60)
        );
        nt.t(&post, &ex("created"), &typed(created, "dateTime"))?;
        let tag = rng.skewed(tags);
        used_tags.insert(tag);
        nt.t(&post, &ex("tag"), &ex(format!("t{tag}")))?;
        // Two likes; the same person twice is one statement once loaded.
        let likes = [rng.below(n), rng.below(n)];
        duplicates += u64::from(likes[0] == likes[1]);
        for like in likes {
            nt.t(&post, &ex("likes"), &ex(format!("u{like}")))?;
        }
        nt.t(&post, &ex("score"), &typed(rng.below(101), "integer"))?;
        if j % 3 == 0 {
            titled += 1;
            nt.t(&post, &ex("title"), &format!("\"post {j}\""))?;
        }
    }
    let mut e = Expect::new();
    e.insert("people".into(), json!(n));
    e.insert("posts".into(), json!(posts));
    e.insert("follows".into(), json!(follow_edges));
    e.insert("names_containing_w42".into(), json!(contains));
    e.insert("names_starting_user_7".into(), json!(starts));
    e.insert("born_in_the_1990s".into(), json!(born_1990s));
    e.insert("older_than_60".into(), json!(over_60));
    e.insert("titled_posts".into(), json!(titled));
    e.insert("tags_used".into(), json!(used_tags.len()));
    if paths {
        path_ends(&followed, nt, &mut e)?;
    }
    if p.get("moves", 0) == 1 {
        moves(n, nt, out, &mut e)?;
    }
    e.insert("distinct_statements".into(), json!(nt.count - duplicates));
    Ok(e)
}

/// The ends of the path cases, by who `followed` whom:
/// - `far`, followed by one person only, the last a breadth-first search from `u0` finds: so the
///   search finds `far` after everyone else;
/// - `apart0` to `apart999`, a ring whose members follow one person each and whom nobody outside
///   follows: a search from any person never finds them, and one from them finds everyone;
/// - `team100`, `team4000` and `team4500`, the first so many people, where there are enough. Each
///   person follows the next, so each reaches everyone, and `far`.
fn path_ends(followed: &[BTreeSet<u64>], nt: &mut Nt, e: &mut Expect) -> std::io::Result<()> {
    let mut found = vec![false; followed.len()];
    let (mut ring, mut rings, mut last, mut reached) = (vec![0], 0u64, 0, 0u64);
    while !ring.is_empty() {
        let mut next = Vec::new();
        for person in ring {
            for &other in &followed[person as usize] {
                if !std::mem::replace(&mut found[other as usize], true) {
                    next.push(other);
                    last = other;
                    reached += 1;
                }
            }
        }
        rings += u64::from(!next.is_empty());
        ring = next;
    }
    let follows = ex("follows");
    nt.t(&ex(format!("u{last}")), &follows, &ex("far"))?;
    let (people, apart) = (followed.len(), 1000);
    for i in 0..apart {
        let one = ex(format!("apart{i}"));
        nt.t(&one, &follows, &ex(format!("apart{}", (i + 1) % apart)))?;
        nt.t(&one, &follows, &ex(format!("u{}", i % people)))?;
    }
    e.insert("reached".into(), json!(reached + 1));
    e.insert("steps_to_far".into(), json!(rings + 1));
    for size in [100, 4000, 4500].into_iter().filter(|&size| size <= people) {
        for i in 0..size {
            nt.t(&ex(format!("u{i}")), &ex("in"), &ex(format!("team{size}")))?;
        }
        let pairs = size as u64 * (reached + 1);
        e.insert(format!("reached_by_team{size}"), json!(pairs));
    }
    Ok(())
}

/// Groups of 1, 1,000 and 100,000 people, where there are as many, each `at` the first of the
/// group's stages, which `next` chains, and for each group `OUT.moveN.ru`, one `DELETE/INSERT ...
/// WHERE` a line: each moves the whole group to the next stage, never back, so that every commit
/// after the first finds the same work. One person's commit takes microseconds: so many of them that
/// a short disturbance is not half the case. They end at the last stage only if every update moved
/// them.
fn moves(people: u64, nt: &mut Nt, out: &str, e: &mut Expect) -> std::io::Result<()> {
    for (size, updates) in [(1, 20_000), (1000, 200), (100_000, 20)] {
        if size > people {
            break;
        }
        let stage = |k| format!("g{size}-{k}");
        for i in 0..size {
            nt.t(&ex(format!("u{i}")), &ex("at"), &ex(stage(0)))?;
        }
        let mut file = BufWriter::new(File::create(format!("{out}.move{size}.ru"))?);
        for k in 0..updates {
            let (from, to) = (stage(k), stage(k + 1));
            nt.t(&ex(&from), &ex("next"), &ex(&to))?;
            writeln!(
                file,
                "PREFIX e: <{EX}> DELETE {{ ?p e:at e:{from} }} INSERT {{ ?p e:at e:{to} }} \
                 WHERE {{ ?p e:at e:{from} }}"
            )?;
        }
        file.flush()?;
        e.insert(format!("move{size}_updates"), json!(updates));
    }
    Ok(())
}

/// A deep class hierarchy: a tree of `fan`^`depth` classes, a spine of `spine` classes
/// under its root, and instances typed at the leaves and, one in `every`, at the spine's
/// bottom (each of those has `spine` inherited types).
fn hierarchy(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (fan, depth, spine, instances, every) = (
        p.get("fan", 4),
        p.get("depth", 7),
        p.get("spine", 1500),
        p.get("instances", 1_000_000),
        p.get("every", 1000),
    );
    let classes: u64 = (0..depth).map(|d| fan.pow(d as u32)).sum();
    let first_leaf = classes - fan.pow(depth as u32 - 1);
    let (sub, class) = (rdfs("subClassOf"), owl("Class"));
    for c in 0..classes {
        nt.t(&ex(format!("H{c}")), &rdf("type"), &class)?;
        if c > 0 {
            nt.t(
                &ex(format!("H{c}")),
                &sub,
                &ex(format!("H{}", (c - 1) / fan)),
            )?;
        }
    }
    for s in 0..spine {
        let parent = if s == 0 {
            ex("H0")
        } else {
            ex(format!("S{}", s - 1))
        };
        nt.t(&ex(format!("S{s}")), &rdf("type"), &class)?;
        nt.t(&ex(format!("S{s}")), &sub, &parent)?;
    }
    // H1's subtree: the classes whose chain of parents reaches 1.
    let under_h1 = |mut c: u64| {
        while c > 1 {
            c = (c - 1) / fan;
        }
        c == 1
    };
    let (mut on_spine, mut in_h1) = (0u64, 0u64);
    for i in 0..instances {
        let class = if i % every == 0 {
            on_spine += 1;
            format!("S{}", spine - 1)
        } else {
            let leaf = first_leaf + rng.below(classes - first_leaf);
            in_h1 += u64::from(under_h1(leaf));
            format!("H{leaf}")
        };
        nt.t(&ex(format!("x{i}")), &rdf("type"), &ex(class))?;
    }
    let mut e = Expect::new();
    e.insert("classes".into(), json!(classes + spine));
    e.insert("instances_of_root".into(), json!(instances));
    e.insert("instances_of_spine_middle".into(), json!(on_spine));
    e.insert("instances_of_h1".into(), json!(in_h1));
    Ok(e)
}

/// A symmetric and transitive property over `components` random trees of `size` nodes:
/// each component closes to a clique of size² pairs (reflexive ones included). The
/// commits delete `deletes` tree edges of component 0, splitting it.
fn clique(p: &Params, rng: &mut Rng, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (components, size, deletes) = (
        p.get("components", 40),
        p.get("size", 300),
        p.get("deletes", 20),
    );
    let sim = ex("sim");
    nt.t(&sim, &rdf("type"), &owl("SymmetricProperty"))?;
    nt.t(&sim, &rdf("type"), &owl("TransitiveProperty"))?;
    let mut parents = vec![0u64; size as usize];
    for c in 0..components {
        for j in 1..size {
            let parent = rng.below(j);
            if c == 0 {
                parents[j as usize] = parent;
            }
            nt.t(
                &ex(format!("n{}", c * size + j)),
                &sim,
                &ex(format!("n{}", c * size + parent)),
            )?;
        }
    }
    // Deleted: tree edges of component 0, chosen at random; the rest is union-found.
    let mut deleted = BTreeSet::new();
    while (deleted.len() as u64) < deletes.min(size - 1) {
        deleted.insert(1 + rng.below(size - 1));
    }
    let mut out = BufWriter::new(File::create(commits)?);
    for &j in &deleted {
        writeln!(
            out,
            "DELETE DATA {{ <{EX}n{j}> <{EX}sim> <{EX}n{}> }}",
            parents[j as usize]
        )?;
    }
    out.flush()?;
    let mut root: Vec<usize> = (0..size as usize).collect();
    fn find(root: &mut [usize], mut x: usize) -> usize {
        while root[x] != x {
            root[x] = root[root[x]];
            x = root[x];
        }
        x
    }
    for (j, &parent) in parents.iter().enumerate().skip(1) {
        if !deleted.contains(&(j as u64)) {
            let (a, b) = (find(&mut root, j), find(&mut root, parent as usize));
            root[a] = b;
        }
    }
    let mut sizes: BTreeMap<usize, u64> = BTreeMap::new();
    for j in 0..size as usize {
        *sizes.entry(find(&mut root, j)).or_default() += 1;
    }
    // A node left without edges is in no pair, not even with itself.
    let after: u64 = sizes
        .values()
        .filter(|&&s| s > 1)
        .map(|s| s * s)
        .sum::<u64>()
        + (components - 1) * size * size;
    let mut e = Expect::new();
    e.insert("pairs".into(), json!(components * size * size));
    e.insert("pairs_after_commits".into(), json!(after));
    e.insert("commits".into(), json!(deleted.len()));
    Ok(e)
}

/// `owl:sameAs` chains of `size` individuals in `groups` groups, each with a value of its
/// own: equality spreads every value to the whole group.
fn sameas(p: &Params, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (groups, size) = (p.get("groups", 20_000), p.get("size", 10));
    // `merges=M`: commits that each join group 2k with group 2k + 1 by one sameAs.
    let merges = p.get("merges", 0).min(groups / 2);
    let mut out = BufWriter::new(File::create(commits)?);
    for k in 0..merges {
        writeln!(
            out,
            "INSERT DATA {{ <{EX}i{}_0> <{OWL}sameAs> <{EX}i{}_0> }}",
            2 * k,
            2 * k + 1
        )?;
    }
    out.flush()?;
    let same = owl("sameAs");
    for g in 0..groups {
        for j in 0..size {
            let x = ex(format!("i{g}_{j}"));
            nt.t(&x, &ex("val"), &format!("\"v{g}_{j}\""))?;
            nt.t(&x, &ex("group"), &ex(format!("G{g}")))?;
            if j + 1 < size {
                nt.t(&x, &same, &ex(format!("i{g}_{}", j + 1)))?;
            }
        }
        nt.t(
            &ex(format!("i{g}_0")),
            &ex("knows"),
            &ex(format!("i{}_0", (g + 1) % groups)),
        )?;
    }
    let mut e = Expect::new();
    e.insert("values".into(), json!(groups * size * size));
    e.insert("same_as_pairs".into(), json!(groups * size * size));
    e.insert("knows".into(), json!(groups * size * size));
    e.insert(
        "values_after_merges".into(),
        json!((groups - 2 * merges) * size * size + merges * 4 * size * size),
    );
    Ok(e)
}

/// `chains` chains of `length` nodes along a transitive property.
fn chain(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (chains, length) = (p.get("chains", 2), p.get("length", 2500));
    let anc = ex("before");
    nt.t(&anc, &rdf("type"), &owl("TransitiveProperty"))?;
    for c in 0..chains {
        for i in 0..length - 1 {
            nt.t(
                &ex(format!("k{c}_{i}")),
                &anc,
                &ex(format!("k{c}_{}", i + 1)),
            )?;
        }
    }
    let mut e = Expect::new();
    e.insert("pairs".into(), json!(chains * length * (length - 1) / 2));
    Ok(e)
}

/// A source reaching `depth` layers of `width` nodes along a transitive property, every
/// node linked to `out` random nodes of the next layer: many derivations per fact, the
/// worst case for proof-based deletion (after SSPE, Hu et al. 2018). The commits delete the
/// source's links to the first layer, one per commit, then edges inside the layers.
fn layered(p: &Params, rng: &mut Rng, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (width, depth, fanout, deletes) = (
        p.get("width", 80) as usize,
        p.get("depth", 40) as usize,
        p.get("out", 3) as usize,
        p.get("deletes", 40) as usize,
    );
    let reach = ex("reach");
    nt.t(&reach, &rdf("type"), &owl("TransitiveProperty"))?;
    let node = |l: usize, i: usize| ex(format!("l{l}_{i}"));
    let mut edges: BTreeSet<(usize, usize)> = BTreeSet::new(); // (from id, to id); source = n
    let n = width * depth;
    for i in 0..width {
        edges.insert((n, i));
    }
    for l in 0..depth - 1 {
        for i in 0..width {
            for _ in 0..fanout {
                edges.insert((
                    l * width + i,
                    (l + 1) * width + rng.below(width as u64) as usize,
                ));
            }
        }
    }
    let name = |id: usize| {
        if id == n {
            ex("source")
        } else {
            node(id / width, id % width)
        }
    };
    for &(a, b) in &edges {
        nt.t(&name(a), &reach, &name(b))?;
    }
    // The deletions: half the source's links, then random inner edges.
    let mut gone: Vec<(usize, usize)> = (0..width / 2).map(|i| (n, i)).collect();
    let inner: Vec<_> = edges.iter().filter(|e| e.0 != n).copied().collect();
    while gone.len() < deletes {
        let e = inner[rng.below(inner.len() as u64) as usize];
        if !gone.contains(&e) {
            gone.push(e);
        }
    }
    gone.truncate(deletes);
    let mut out = BufWriter::new(File::create(commits)?);
    for &(a, b) in &gone {
        let (a, b) = (name(a), name(b));
        writeln!(out, "DELETE DATA {{ {a} {reach} {b} }}")?;
    }
    out.flush()?;
    let pairs = |edges: &BTreeSet<(usize, usize)>| {
        // Reachability by bitsets, last layer first.
        let words = (n + 1).div_ceil(64);
        let mut sets = vec![vec![0u64; words]; n + 1];
        let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n + 1];
        for &(a, b) in edges {
            succ[a].push(b);
        }
        let order: Vec<usize> = (0..n).rev().chain(std::iter::once(n)).collect();
        for v in order {
            let mut set = vec![0u64; words];
            for &s in &succ[v] {
                set[s / 64] |= 1 << (s % 64);
                for (w, x) in set.iter_mut().zip(&sets[s]) {
                    *w |= x;
                }
            }
            sets[v] = set;
        }
        let total: u64 = sets
            .iter()
            .flatten()
            .map(|w| u64::from(w.count_ones()))
            .sum();
        let from_source: u64 = sets[n].iter().map(|w| u64::from(w.count_ones())).sum();
        (total, from_source)
    };
    let (total, from_source) = pairs(&edges);
    let mut kept = edges.clone();
    for e in &gone {
        kept.remove(e);
    }
    let (total_after, from_source_after) = pairs(&kept);
    let mut e = Expect::new();
    e.insert("pairs".into(), json!(total));
    e.insert("from_source".into(), json!(from_source));
    e.insert("pairs_after_commits".into(), json!(total_after));
    e.insert("from_source_after_commits".into(), json!(from_source_after));
    e.insert("commits".into(), json!(gone.len()));
    Ok(e)
}

/// The harness's entity shape (`generate`): a type, a language-tagged label, a link and a
/// date per entity. `entities-turtle` writes the same statements as Turtle, its names
/// prefixed (`ex:e1 rdf:type ex:Kind1 .`): what an upload with compact prefixes sends.
fn entities(p: &Params, rng: &mut Rng, nt: &mut Nt, turtle: bool) -> std::io::Result<Expect> {
    let n = p.get("entities", 5_000_000);
    if turtle {
        writeln!(
            nt.out,
            "@prefix ex: <{EX}> .\n@prefix rdf: <{RDF}> .\n@prefix rdfs: <{RDFS}> .\n@prefix xsd: <{XSD}> ."
        )?;
    }
    let ex = |local: String| match turtle {
        true => format!("ex:{local}"),
        false => ex(local),
    };
    let (kind, label, link, date_of) = match turtle {
        true => (
            "rdf:type".to_owned(),
            "rdfs:label".to_owned(),
            "ex:link".to_owned(),
            "ex:date".to_owned(),
        ),
        false => (
            rdf("type"),
            rdfs("label"),
            ex("link".to_owned()),
            ex("date".to_owned()),
        ),
    };
    for i in 0..n {
        let e = ex(format!("e{i}"));
        nt.t(&e, &kind, &ex(format!("Kind{}", i % 100)))?;
        nt.t(&e, &label, &format!("\"entity {i}\"@en"))?;
        nt.t(&e, &link, &ex(format!("e{}", rng.below(n))))?;
        let date = format!(
            "{}-{:02}-{:02}",
            1900 + rng.below(125),
            1 + rng.below(12),
            1 + rng.below(28)
        );
        let date = match turtle {
            true => format!("\"{date}\"^^xsd:date"),
            false => typed(date, "date"),
        };
        nt.t(&e, &date_of, &date)?;
    }
    let mut e = Expect::new();
    e.insert("entities".into(), json!(n));
    Ok(e)
}

/// What the OWL 2 QL schema reader reads per blank class expression:
/// `expressions` restrictions `_:eE` (`owl:onProperty :S{E mod 10}`,
/// `owl:someValuesFrom :A{E mod 10}`), each with `members` individuals asserted to be in it
/// (`:mE_K a _:eE`), a generating axiom `:P ⊑ ∃worksFor.Org`, 1,000 people in `P` linked by
/// `knows`. `commits` commits each add a statement and as many later remove it again:
/// `types=1` a membership of every restriction on `S0` (what the reader rescans), otherwise a
/// `knows` edge (ordinary data). After the last commit the store holds what it held before.
fn ql_memberships(p: &Params, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (expressions, members) = (p.get("expressions", 100), p.get("members", 100));
    let (changes, types) = (p.get("commits", 0), p.get("types", 0) == 1);
    let people = 1000;
    let a = rdf("type");
    for e in 0..expressions {
        let node = format!("_:e{e}");
        nt.t(&node, &a, &owl("Restriction"))?;
        nt.t(&node, &owl("onProperty"), &ex(format!("S{}", e % 10)))?;
        nt.t(&node, &owl("someValuesFrom"), &ex(format!("A{}", e % 10)))?;
        for k in 0..members {
            nt.t(&ex(format!("m{e}_{k}")), &a, &node)?;
        }
    }
    nt.t("_:works", &a, &owl("Restriction"))?;
    nt.t("_:works", &owl("onProperty"), &ex("worksFor"))?;
    nt.t("_:works", &owl("someValuesFrom"), &ex("Org"))?;
    nt.t(&ex("P"), &rdfs("subClassOf"), "_:works")?;
    for i in 0..people {
        nt.t(&ex(format!("p{i}")), &a, &ex("P"))?;
        nt.t(
            &ex(format!("p{i}")),
            &ex("knows"),
            &ex(format!("p{}", (i + 1) % people)),
        )?;
    }
    let mut out = BufWriter::new(File::create(commits)?);
    let (on, s0) = (owl("onProperty"), ex("S0"));
    for i in 0..changes {
        if types {
            writeln!(
                out,
                "INSERT {{ {} a ?e }} WHERE {{ ?e {on} {s0} }}",
                ex(format!("new{i}"))
            )?;
        } else {
            writeln!(
                out,
                "INSERT DATA {{ {} {} {} }}",
                ex(format!("new{i}")),
                ex("knows"),
                ex("p0")
            )?;
        }
    }
    for i in 0..changes {
        if types {
            writeln!(out, "DELETE WHERE {{ {} a ?e }}", ex(format!("new{i}")))?;
        } else {
            writeln!(
                out,
                "DELETE DATA {{ {} {} {} }}",
                ex(format!("new{i}")),
                ex("knows"),
                ex("p0")
            )?;
        }
    }
    let mut e = Expect::new();
    e.insert("knows".into(), json!(people));
    e.insert("people".into(), json!(people));
    e.insert("commits".into(), json!(2 * changes));
    Ok(e)
}

/// A small university-like schema and `people` people, and commits that each add a
/// person with types and links and later remove them: after the last commit the store
/// holds what it held before, so the closure must too. `schema=N`: N more classes in a
/// tree of fan 8 under `Person`, which no commit touches; `delete=0`: the adding commits
/// only; `links=1`: each commit is one statement, a new person's membership of one of 50 clubs,
/// each with a founder in the data, so that none is ever empty; no statement mentions club 50;
/// `hubs=1`: three groups of 100, 10,000 and 150,000 of the students, none in two of them.
fn churn(p: &Params, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (people, changes) = (p.get("people", 200_000), p.get("changes", 1000));
    let sub = rdfs("subClassOf");
    for (a, b) in [
        ("Student", "Person"),
        ("GraduateStudent", "Student"),
        ("Professor", "Faculty"),
        ("Faculty", "Person"),
    ] {
        nt.t(&ex(a), &sub, &ex(b))?;
    }
    nt.t(&ex("advisor"), &rdfs("domain"), &ex("Student"))?;
    nt.t(&ex("advisor"), &rdfs("range"), &ex("Professor"))?;
    nt.t(&ex("advisee"), &owl("inverseOf"), &ex("advisor"))?;
    nt.t(&ex("memberOf"), &rdfs("subPropertyOf"), &ex("worksWith"))?;
    for c in 0..p.get("schema", 0) {
        let parent = match c {
            0 => ex("Person"),
            c => ex(format!("K{}", (c - 1) / 8)),
        };
        nt.t(&ex(format!("K{c}")), &sub, &parent)?;
    }
    // `violate=1`: students and professors are disjoint, and the last commit makes a
    // student a professor: the OWL 2 RL gate rejects it (cax-dw). `violate=2`: a visitor is
    // faculty or a professor (a union on the right, outside RL) and disjoint from both, and
    // the last commit adds a visitor: inconsistent only under OWL 2 DL, so only the DL gate
    // can reject it.
    let violate = p.get("violate", 0);
    if violate == 1 {
        nt.t(&ex("Student"), &owl("disjointWith"), &ex("Professor"))?;
    }
    if violate == 2 {
        let union = list(nt, "visitor", &[ex("Faculty"), ex("Professor")])?;
        nt.t("_:visitorOf", &owl("unionOf"), &union)?;
        nt.t(&ex("Visitor"), &rdfs("subClassOf"), "_:visitorOf")?;
        nt.t(&ex("Visitor"), &owl("disjointWith"), &ex("Faculty"))?;
        nt.t(&ex("Visitor"), &owl("disjointWith"), &ex("Professor"))?;
    }
    for i in 0..people {
        let x = ex(format!("s{i}"));
        nt.t(&x, &rdf("type"), &ex("GraduateStudent"))?;
        nt.t(&x, &ex("advisor"), &ex(format!("prof{}", i % 500)))?;
        nt.t(&x, &ex("memberOf"), &ex(format!("dept{}", i % 50)))?;
    }
    if p.get("hubs", 0) == 1 {
        if people < 200_000 {
            return Err(std::io::Error::other("hubs=1 needs 200,000 people"));
        }
        for (size, first) in [(100, 0), (10_000, 1_000), (150_000, 50_000)] {
            for i in first..first + size {
                let hub = ex(format!("hub{size}"));
                nt.t(&ex(format!("s{i}")), &ex("memberOf"), &hub)?;
            }
        }
    }
    let mut out = BufWriter::new(File::create(commits)?);
    let links = p.get("links", 0) == 1;
    if links {
        if p.get("existing", 0) > 0 {
            // The members counted below are those the changes leave, not a deletion tail's.
            return Err(std::io::Error::other("links=1 takes no existing=N"));
        }
        for c in 0..50 {
            nt.t(
                &ex(format!("founder{c}")),
                &ex("memberOf"),
                &ex(format!("club{c}")),
            )?;
        }
    }
    let statements = |i: u64| {
        if links {
            return format!("<{EX}new{i}> <{EX}memberOf> <{EX}club{}>", i % 50);
        }
        format!(
            "<{EX}new{i}> a <{EX}GraduateStudent> ; <{EX}advisor> <{EX}prof{}> ; <{EX}memberOf> <{EX}dept{}>",
            i % 500,
            i % 50
        )
    };
    for i in 0..changes {
        writeln!(out, "INSERT DATA {{ {} }}", statements(i))?;
    }
    let deletes = changes * p.get("delete", 1).min(1);
    for i in 0..deletes {
        writeln!(out, "DELETE DATA {{ {} }}", statements(i))?;
    }
    if violate == 1 {
        writeln!(out, "INSERT DATA {{ <{EX}s0> a <{EX}Professor> }}")?;
    }
    if violate == 2 {
        writeln!(out, "INSERT DATA {{ <{EX}guest0> a <{EX}Visitor> }}")?;
    }
    // `existing=N`: N people of the data deleted, one per commit (the deletion tail).
    for i in 0..p.get("existing", 0) {
        writeln!(
            out,
            "DELETE DATA {{ <{EX}s{i}> a <{EX}GraduateStudent> ; <{EX}advisor> <{EX}prof{}> ; <{EX}memberOf> <{EX}dept{}> }}",
            i % 500,
            i % 50
        )?;
    }
    out.flush()?;
    let mut e = Expect::new();
    if links {
        // The members of club 7 a read after each commit finds: its founder and the new people
        // there. Summed apart over the adding and the removing commits.
        let joined = |n: u64| (n + 42) / 50; // of the new people 0..n
        let adding: u64 = (1..=changes).map(|n| 1 + joined(n)).sum();
        let removing: u64 = (1..=deletes).map(|n| 1 + joined(changes) - joined(n)).sum();
        e.insert("club7_read_after_adding".into(), json!(adding));
        e.insert("club7_read_after_removing".into(), json!(removing));
    }
    e.insert("people".into(), json!(people));
    e.insert(
        "commits".into(),
        json!(changes + deletes + p.get("existing", 0)),
    );
    Ok(e)
}

/// `churn active=N inactive=M`: shapes for the cases that commit to them. Each file has the shape
/// S0 on the graduate students: one advisor, a membership, at most three nicknames. Beside it
/// `OUT.active.ttl` has N - 1 more on classes without instances, `OUT.inactive.ttl` M more on the
/// same students, switched off.
fn gate_shapes(p: &Params, out: &str) -> std::io::Result<()> {
    for (name, more) in [
        ("active", p.get("active", 0).saturating_sub(1)),
        ("inactive", p.get("inactive", 0)),
    ] {
        if more == 0 {
            continue;
        }
        let mut file = BufWriter::new(File::create(format!("{out}.{name}.ttl"))?);
        writeln!(
            file,
            "PREFIX sh: <http://www.w3.org/ns/shacl#>\nPREFIX e: <{EX}>"
        )?;
        for i in 0..=more {
            let (class, off) = match (i, name) {
                (0, _) => ("GraduateStudent".to_owned(), ""),
                (_, "active") => (format!("Unused{i}"), ""),
                _ => ("GraduateStudent".to_owned(), "sh:deactivated true ; "),
            };
            writeln!(
                file,
                "<{EX}shapes#S{i}> a sh:NodeShape ; sh:targetClass e:{class} ; {off}sh:property \
                 [ sh:path e:advisor ; sh:minCount 1 ; sh:maxCount 1 ; sh:nodeKind sh:IRI ] , \
                 [ sh:path e:memberOf ; sh:minCount 1 ; sh:nodeKind sh:IRI ] , \
                 [ sh:path e:nick ; sh:maxCount 3 ; sh:datatype <{XSD}string> ] ."
            )?;
        }
        file.flush()?;
    }
    Ok(())
}

/// For the cost of reading a format: `literals` typed literals, here as N-Triples and in
/// `OUT.brf` as Binary RDF, by the product's writer; and in `OUT.rdf` `nodes` RDF/XML nodes as real
/// data has them, ten statements each: a label with a language, a text with an entity, datatypes
/// by entity and in full, relative IRIs and a nested node. With `bad`, one node in so many has an
/// address with a space in it, which our reader doesn't take: its ten statements are lost.
fn documents(p: &Params, nt: &mut Nt, out: &str) -> std::io::Result<Expect> {
    use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};
    let (literals, nodes) = (p.get("literals", 20_000), p.get("nodes", 5_000));
    let every = p.get("bad", 0);
    let bad = |i: u64| every > 0 && i % every == every / 2;
    let file = File::create(format!("{out}.brf"))?;
    let mut brf = RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(BufWriter::new(file));
    for i in 0..literals {
        let datatype = ["integer", "date", "token"][(i % 3) as usize];
        let (s, p, o) = (ex(format!("s{i}")), ex("p"), typed(i, datatype));
        nt.t(&s, &p, &o)?;
        // Read back, not built: a typed literal isn't built alike on every release this lab runs over.
        let line = format!("{s} {p} {o} .\n");
        for quad in RdfParser::from_format(RdfFormat::NTriples).for_slice(line.as_bytes()) {
            brf.serialize_quad(&quad?)?;
        }
    }
    brf.finish()?.flush()?;
    let mut rdf = BufWriter::new(File::create(format!("{out}.rdf"))?);
    write!(
        rdf,
        r##"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE rdf:RDF [<!ENTITY xsd "{XSD}">]>
<rdf:RDF xmlns:rdf="{RDF}"
    xmlns:rdfs="{RDFS}"
    xmlns:ex="http://example.org/ns#"
    xml:base="http://example.org/data/">
"##
    )?;
    for i in 0..nodes {
        let (group, near, year) = (i % 40, (i * 7) % nodes, 1000 + i % 1000);
        let gap = if bad(i) { " " } else { "" };
        write!(
            rdf,
            r##"  <ex:Item rdf:about="item{gap}{i}">
    <rdfs:label xml:lang="en">Item number {i}, with a label of some words</rdfs:label>
    <rdfs:comment>A longer text about item {i}: what it is &amp; where it was found, as such files have it.</rdfs:comment>
    <ex:weight rdf:datatype="&xsd;decimal">{i}.25</ex:weight>
    <ex:partOf rdf:resource="http://example.org/data/collection{group}"/>
    <ex:near rdf:resource="item{near}"/>
    <ex:made>
      <ex:Making>
        <ex:year rdf:datatype="{XSD}gYear">{year}</ex:year>
        <ex:by rdf:resource="http://example.org/people/{group}"/>
      </ex:Making>
    </ex:made>
  </ex:Item>
"##
        )?;
    }
    writeln!(rdf, "</rdf:RDF>")?;
    rdf.flush()?;
    let mut e = Expect::new();
    let read = (0..nodes).filter(|&i| !bad(i)).count();
    e.insert("node_statements".into(), json!(10 * read));
    Ok(e)
}

/// `rows` statements of one predicate whose object is an IRI in every `keep`th and a literal in the
/// others: a filter on the kind of term keeps `rows / keep`.
fn kinds(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (rows, keep) = (p.get("rows", 100_000), p.get("keep", 100).max(1));
    for i in 0..rows {
        let object = match i % keep == keep - 1 {
            true => ex(format!("o{i}")),
            false => "\"drop\"".to_owned(),
        };
        nt.t(&ex(format!("x{i}")), &ex("kind"), &object)?;
    }
    let mut e = Expect::new();
    e.insert("kept".into(), json!(rows / keep));
    Ok(e)
}

/// `graphs` named graphs of `things` each, for a query that lists the last two: every thing with one
/// of `things` values, and one value that all have. The names sort as they are written, so the last
/// two graphs' things come after the others'.
fn listed(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (graphs, things) = (p.get("graphs", 512), p.get("things", 100));
    for g in 0..graphs {
        for i in 0..things {
            let thing = ex(format!("s{g:03}-{i:03}"));
            nt.q(&thing, &ex("own"), &ex(format!("o{i}")), g)?;
            nt.q(&thing, &ex("is"), &ex("all"), g)?;
            nt.count += 2;
        }
    }
    let mut e = Expect::new();
    e.insert("in_two".into(), json!(2 * things));
    Ok(e)
}

/// `foreign` statements that no question names, as the rest of a user's store: of so many things a
/// type, a title, a link and a number, each property a fifth of them, and the last fifth in properties
/// with a hundred each.
fn foreign(p: &Params, nt: &mut Nt) -> std::io::Result<()> {
    for i in 0..p.get("foreign", 0) / 5 {
        let thing = ex(format!("foreign{i}"));
        nt.t(&thing, &rdf("type"), &ex(format!("Foreign{}", i % 50)))?;
        nt.t(&thing, &ex("foreignTitle"), &format!("\"title {i}\""))?;
        nt.t(&thing, &ex("foreignLink"), &ex(format!("foreign{}", i / 2)))?;
        nt.t(&thing, &ex("foreignNumber"), &typed(i, "integer"))?;
        let (small, other) = (
            ex(format!("foreign-{}", i / 100)),
            ex(format!("other{}", i % 7)),
        );
        nt.t(&thing, &small, &other)?;
    }
    Ok(())
}

/// The axiom that generates `p`: every `C` has one, whether it is stated or not.
fn some_p(nt: &mut Nt) -> std::io::Result<()> {
    nt.t("_:r", &rdf("type"), &owl("Restriction"))?;
    nt.t("_:r", &owl("onProperty"), &ex("p"))?;
    nt.t("_:r", &owl("someValuesFrom"), &owl("Thing"))?;
    nt.t(&ex("C"), &rdfs("subClassOf"), "_:r")
}

/// For questions of a few rows under OWL 2 QL. `things` of class `C`, each with a text, every second
/// pair with a stated `p`, two in two hundred with a `few`; two have the word rare in a text, one of
/// them with no `p` but the axiom's. One more, of no class, is `few` and rare and has no `p`. Beside
/// them 20 outer rows, every second with a value, and a named subject for each value: every fourth
/// is beta, the others alpha. The answers: the `few` with a `p`, the rare with one, and the outer
/// rows for which an alpha has their value; without a value any alpha is one.
///
/// With `scarce=1` three more texts have the word scarce, two of them of subjects with a stated `p`,
/// the third's has none. Then `hits` are the texts with the word
/// rare, `beside` each of them with each `few` that has a `p`, `outputs` each with each stated `p`,
/// and `scarce` those of the scarce with one. `axioms` adds so many classes that have a property
/// nobody asks about, with a class and a property above them.
fn tiny(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    some_p(nt)?;
    let (label, few, one) = (ex("label"), ex("few"), typed(1, "integer"));
    let mut kept = 0;
    for i in 0..p.get("things", 2_000) {
        let x = ex(format!("x{i}"));
        nt.t(&x, &rdf("type"), &ex("C"))?;
        nt.t(&x, &label, &format!("\"common {i}\""))?;
        if i % 4 < 2 {
            nt.t(&x, &ex("p"), &ex(format!("y{i}")))?;
        }
        if i % 200 < 2 {
            nt.t(&x, &few, &one)?;
            kept += 1;
        }
    }
    for (x, text) in [
        ("x0", "\"rare\""),
        ("x2", "\"rare too\""),
        ("odd", "\"rare\""),
    ] {
        nt.t(&ex(x), &label, text)?;
    }
    nt.t(&ex("odd"), &few, &one)?;
    if p.get("scarce", 0) == 1 {
        for (x, text) in [("x0", "scarce"), ("x4", "scarce too"), ("odd", "scarce")] {
            nt.t(&ex(x), &label, &format!("\"{text}\""))?;
        }
    }
    for i in 0..p.get("axioms", 0) {
        let (class, property, some) = (ex(format!("D{i}")), ex(format!("q{i}")), format!("_:q{i}"));
        nt.t(&class, &rdfs("subClassOf"), &ex(format!("E{i}")))?;
        nt.t(&some, &rdf("type"), &owl("Restriction"))?;
        nt.t(&some, &owl("onProperty"), &property)?;
        nt.t(&some, &owl("someValuesFrom"), &owl("Thing"))?;
        nt.t(&class, &rdfs("subClassOf"), &some)?;
        nt.t(&property, &rdfs("subPropertyOf"), &ex(format!("r{i}")))?;
    }
    for i in 0..20 {
        let (s, m, g) = (
            ex(format!("s{i}")),
            ex(format!("m{i}")),
            ex(format!("g{i}")),
        );
        let name = if i % 4 == 0 { "beta" } else { "alpha" };
        nt.t(&m, &ex("name"), &format!("\"{name} {i}\""))?;
        nt.t(&m, &ex("p"), &g)?;
        nt.t(&s, &ex("in"), &ex("all"))?;
        if i % 2 == 0 {
            nt.t(&s, &ex("v"), &g)?;
        }
    }
    let mut e = Expect::new();
    e.insert("few".into(), json!(kept));
    e.insert("rare".into(), json!(2));
    e.insert("found".into(), json!(15));
    let stated = (0..p.get("things", 2_000)).filter(|i| i % 4 < 2).count() as u64 + 20;
    e.insert("hits".into(), json!(3));
    e.insert("beside".into(), json!(3 * kept));
    e.insert("outputs".into(), json!(3 * stated));
    e.insert("scarce".into(), json!(2));
    Ok(e)
}

/// For an EXISTS under OWL 2 QL: `rows` outer rows, every fourth with one of `values` values, every
/// fourth with one that no other statement has, half without; inside, `matches` rows of `p`, over
/// all those values, and as many of `k`, with the same subjects or, with `apart=1`, other ones but
/// for three. An axiom generates `p`, as QL rewrites it. The answers: the outer rows that have a
/// match in `p`, and those that have none in `p` and `k` together; without a value any match is one.
/// `foreign` adds so many other statements ([`foreign`]).
fn outer(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (rows, values) = (p.get("rows", 20), p.get("values", 100).max(1));
    let (matches, apart) = (p.get("matches", 20), p.get("apart", 0) == 1);
    some_p(nt)?;
    nt.t(&ex("a"), &rdf("type"), &ex("C"))?;
    let mut asked = Vec::new();
    for i in 0..rows {
        nt.t(&ex(format!("s{i}")), &ex("in"), &ex("all"))?;
        let value = match i % 4 {
            0 => Some(ex(format!("g{}", i / 4 % values))),
            2 => Some(ex(format!("none{i}"))),
            _ => None,
        };
        if let Some(value) = &value {
            nt.t(&ex(format!("s{i}")), &ex("v"), value)?;
        }
        asked.push(value);
    }
    let (mut in_p, mut in_both) = (BTreeSet::new(), BTreeSet::new());
    for i in 0..matches {
        let value = ex(format!("g{}", i % values));
        nt.t(&ex(format!("m{i}")), &ex("p"), &value)?;
        let joins = !apart || i < 3;
        let other = if joins { i } else { i + matches };
        let end = ex(format!("z{}", i % 7));
        nt.t(&ex(format!("m{other}")), &ex("k"), &end)?;
        if joins {
            in_both.insert(value.clone());
        }
        in_p.insert(value);
    }
    let matched = |inside: &BTreeSet<String>| {
        let has = |value: &&Option<String>| match value {
            Some(value) => inside.contains(value),
            None => !inside.is_empty(),
        };
        asked.iter().filter(has).count() as u64
    };
    let mut e = Expect::new();
    e.insert("in_p".into(), json!(matched(&in_p)));
    e.insert("not_in_both".into(), json!(rows - matched(&in_both)));
    foreign(p, nt)?;
    Ok(e)
}

/// What a query holds much of at once: `texts` that share a word, and `rows` subjects, each with an object of its own and one of
/// four classes, beside a name of `long` characters.
fn room(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let long = "x".repeat(usize::try_from(p.get("long", 0)).unwrap_or(0));
    if !long.is_empty() {
        nt.t(&ex(long), &ex("named"), &ex("k"))?;
    }
    for i in 0..p.get("texts", 0) {
        nt.t(
            &ex(format!("t{i}")),
            &rdfs("label"),
            &format!("\"alpha w{i}\""),
        )?;
    }
    for i in 0..p.get("rows", 0) {
        let s = ex(format!("s{i:05}"));
        nt.t(&s, &ex("own"), &ex(format!("o{i:05}")))?;
        nt.t(&s, &ex("in"), &ex(format!("c{}", i % 4)))?;
    }
    Ok(Expect::new())
}

/// `things`, each with a number (`id`) and a class out of a tree of 39 (`K1` its top). The even ones are in `C` too, the odd ones have
/// a `p`, so none has both. An axiom says that whatever is in `C` has some `other`, which no thing states; with `reached=1` one more
/// says that whatever has a `p` is in `C`.
fn classed(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (kind, sub) = (rdf("type"), rdfs("subClassOf"));
    nt.t("_:r", &kind, &owl("Restriction"))?;
    nt.t("_:r", &owl("onProperty"), &ex("other"))?;
    nt.t("_:r", &owl("someValuesFrom"), &owl("Thing"))?;
    nt.t(&ex("C"), &sub, "_:r")?;
    if p.get("reached", 0) == 1 {
        nt.t(&ex("p"), &rdfs("domain"), &ex("C"))?;
    }
    for k in 2..40 {
        nt.t(&ex(format!("K{k}")), &sub, &ex(format!("K{}", k / 2)))?;
    }
    for i in 0..p.get("things", 4_000) {
        let x = ex(format!("x{i}"));
        nt.t(&x, &kind, &ex(format!("K{}", i % 39 + 1)))?;
        nt.t(&x, &ex("id"), &typed(i, "integer"))?;
        match i % 2 {
            0 => nt.t(&x, &kind, &ex("C"))?,
            _ => nt.t(&x, &ex("p"), &ex(format!("g{i}")))?,
        }
    }
    Ok(Expect::new())
}

/// `rows` short texts, a name, a mail address and four words each, under one predicate; the first
/// `bare` of them have in the address's place a word that ends in `q0z` to `q9z`, so no `@`. And
/// their length once every word is cut at its last `ing` ([`length_cut`]), and how many hold a word
/// in `ing` with a word in small letters after it ([`ing_then_small`]).
fn labels(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    const NAMES: [&str; 8] = [
        "Anna", "Boris", "Carla", "Dmitri", "Elena", "Farid", "Greta", "Hugo",
    ];
    const WORDS: [&str; 16] = [
        "Holmes", "report", "building", "the", "commerce", "annual", "meeting", "of", "station",
        "north", "painting", "in", "river", "Berlin", "survey", "minutes",
    ];
    let rows = p.get("rows", 5_000);
    let bare = p.get("bare", 0).min(rows);
    let (mut length, mut followed) = (0, 0u64);
    for i in 0..rows {
        let second = NAMES[(i / 8 % 8) as usize].to_lowercase();
        let first = NAMES[(i % 8) as usize];
        let mut text = match i < bare {
            true => format!("{first} {second}q{}z", i % 10),
            false => format!("{first} {second}{i}@mail{}.example.org", i % 7),
        };
        let mut rng = Rng(i);
        for _ in 0..4 {
            text.push(' ');
            text.push_str(WORDS[rng.below(16) as usize]);
        }
        length += length_cut(&text);
        followed += u64::from(ing_then_small(&text));
        nt.t(&ex(format!("l{i}")), &rdfs("label"), &format!("\"{text}\""))?;
    }
    let mut e = Expect::new();
    e.insert("length_cut".into(), json!(length));
    e.insert("ing_then_small".into(), json!(followed));
    e.insert("bare".into(), json!(bare));
    e.insert("with_address".into(), json!(rows - bare));
    Ok(e)
}

/// Whether `\w+ing\s[a-z]+` is somewhere in `text`, whose words one blank parts.
fn ing_then_small(text: &str) -> bool {
    let words: Vec<&str> = text.split(' ').collect();
    words.windows(2).any(|pair| {
        let ends = pair[0].strip_suffix("ing");
        let before = ends.and_then(|word| word.chars().last());
        before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && pair[1].starts_with(|c: char| c.is_ascii_lowercase())
    })
}

/// The characters of `text` once `\w+ing` is one character wherever it matches: in each run of
/// word characters, all up to its last `ing` that has something before it.
fn length_cut(text: &str) -> usize {
    let word = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    let cut = |run: &str| match run.rfind("ing") {
        Some(at) if at > 0 => 1 + run.len() - (at + 3),
        _ => run.len(),
    };
    text.split(word).map(cut).sum::<usize>() + text.chars().filter(|&c| word(c)).count()
}

/// For pages over joins: `rows` subjects with one `own` row each, and as many `pair` rows, every
/// `partners`th of them with the same subject (0: none). `pair` has 6,000 rows more, so that a join
/// starts from `own`. `near`, a subproperty of `own`, has `inferred` rows of other subjects; of
/// `both` rows half are stated, half only under `other`, its subproperty: with reasoning `own` and
/// `both` hold rows of both kinds.
fn pages(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (rows, partners) = (p.get("rows", 100_000), p.get("partners", 3));
    let (inferred, both) = (p.get("inferred", 0), p.get("both", 0));
    let sub = rdfs("subPropertyOf");
    nt.t(&ex("near"), &sub, &ex("own"))?;
    nt.t(&ex("other"), &sub, &ex("both"))?;
    for i in 0..rows {
        let own = ex(format!("x{i}"));
        nt.t(&own, &ex("own"), &ex(format!("o{i}")))?;
        let partner = partners > 0 && i % partners == partners - 1;
        let other = ex(format!("z{i}"));
        let object = ex(format!("w{}", i % 10));
        nt.t(if partner { &own } else { &other }, &ex("pair"), &object)?;
    }
    for i in 0..if rows > 0 { 6_000 } else { 0 } {
        nt.t(&ex(format!("u{i}")), &ex("pair"), &ex("w"))?;
    }
    for i in 0..inferred {
        nt.t(&ex(format!("y{i}")), &ex("near"), &ex(format!("o{i}")))?;
    }
    for i in 0..both {
        let p = if i % 2 == 0 { "both" } else { "other" };
        let object = ex(format!("b{}", i * 7 % both));
        nt.t(&ex(format!("b{i}")), &ex(p), &object)?;
    }
    let mut e = Expect::new();
    e.insert("own".into(), json!(rows));
    e.insert("own_with_inferred".into(), json!(rows + inferred));
    e.insert("both".into(), json!(both));
    Ok(e)
}

/// Points with WKT geometries in [0, 100)², none on a query square's edge; the expected
/// counts of four squares.
fn geo(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let n = p.get("points", 1_000_000);
    let squares = [(10.5, 20.5), (40.25, 45.25), (0.75, 50.75), (77.0, 99.0)];
    let mut inside = [0u64; 4];
    for i in 0..n {
        // Four decimals plus half a step: never on an edge at a whole or half number.
        let x = rng.below(1_000_000) as f64 / 10_000.0 + 0.00005;
        let y = rng.below(1_000_000) as f64 / 10_000.0 + 0.00005;
        for (k, (lo, hi)) in squares.iter().enumerate() {
            inside[k] += u64::from(x > *lo && x < *hi && y > *lo && y < *hi);
        }
        let point = ex(format!("pt{i}"));
        let geometry = ex(format!("g{i}"));
        nt.t(&point, &format!("<{GEO}hasGeometry>"), &geometry)?;
        nt.t(
            &geometry,
            &format!("<{GEO}asWKT>"),
            &format!("\"POINT({x:.5} {y:.5})\"^^<{GEO}wktLiteral>"),
        )?;
    }
    let mut e = Expect::new();
    for (k, count) in inside.iter().enumerate() {
        e.insert(format!("within_{k}"), json!(count));
    }
    Ok(e)
}

/// `geo`'s points over four named graphs, point i's two statements in graph i mod 4, and the
/// four squares as geometries of their own (`ex:sq0` to `ex:sq3`) in every graph: the access
/// paths of GeoSPARQL over several graphs (`GRAPH <g>`, `GRAPH ?g`, `FROM`). The answers, per
/// graph and square: the points inside (`within_g{g}_{k}`) and, with each square within and
/// containing itself (OGC: within holds for equal geometries), what the fast suite's geo4
/// queries count.
fn geo4(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let n = p.get("points", 1_000_000);
    let squares = [(10.5, 20.5), (40.25, 45.25), (0.75, 50.75), (77.0, 99.0)];
    let mut inside = [[0u64; 4]; 4];
    let (has, wkt) = (format!("<{GEO}hasGeometry>"), format!("<{GEO}asWKT>"));
    for i in 0..n {
        let x = rng.below(1_000_000) as f64 / 10_000.0 + 0.00005;
        let y = rng.below(1_000_000) as f64 / 10_000.0 + 0.00005;
        let g = i % 4;
        for (k, (lo, hi)) in squares.iter().enumerate() {
            inside[g as usize][k] += u64::from(x > *lo && x < *hi && y > *lo && y < *hi);
        }
        nt.count += 2;
        nt.q(&ex(format!("pt{i}")), &has, &ex(format!("g{i}")), g)?;
        let point = format!("\"POINT({x:.5} {y:.5})\"^^<{GEO}wktLiteral>");
        nt.q(&ex(format!("g{i}")), &wkt, &point, g)?;
    }
    for g in 0..4 {
        for (k, (lo, hi)) in squares.iter().enumerate() {
            let polygon = format!(
                "\"POLYGON(({lo} {lo}, {hi} {lo}, {hi} {hi}, {lo} {hi}, {lo} {lo}))\"^^<{GEO}wktLiteral>"
            );
            nt.count += 1;
            nt.q(&ex(format!("sq{k}")), &wkt, &polygon, g)?;
        }
    }
    let mut e = Expect::new();
    for (g, row) in inside.iter().enumerate() {
        for (k, count) in row.iter().enumerate() {
            e.insert(format!("within_g{g}_{k}"), json!(count));
        }
    }
    // The queries of benches/fast/queries/geo4 and geo4-relations: a square is within (and
    // contains) itself, no other square is within square 1 or 3, the squares have no
    // hasGeometry; GRAPH ?g gives one solution per graph a statement is in (each square is in
    // all four). A relation pattern answers features too, each where its geometry is (GeoSPARQL
    // query rewriting, as the engine evaluates it): a point counts twice, in its own graph.
    let all = |k: usize| inside.iter().map(|row| row[k]).sum::<u64>();
    e.insert("graph0_filter_sq0".into(), json!(inside[0][0]));
    e.insert(
        "from01_filter_sq1".into(),
        json!(inside[0][1] + inside[1][1] + 1),
    );
    e.insert("graphvar_filter_sq3".into(), json!(all(3) + 4));
    e.insert("from01_join_sq1".into(), json!(inside[0][1] + inside[1][1]));
    e.insert("graph1_within_sq1".into(), json!(2 * inside[1][1] + 1));
    e.insert("graphvar_within_sq1".into(), json!(2 * all(1) + 4));
    e.insert(
        "from23_sq3_contains".into(),
        json!(2 * (inside[2][3] + inside[3][3]) + 1),
    );
    Ok(e)
}

/// Documents of 5 to 12 words from a skewed vocabulary; how many contain given words, and
/// words with a given prefix. `transaction=1` adds [`transaction`]'s files.
fn text(p: &Params, rng: &mut Rng, nt: &mut Nt, out: &str) -> std::io::Result<Expect> {
    let (docs, vocabulary) = (p.get("docs", 1_000_000), p.get("vocabulary", 20_000));
    let probes = ["w3", "w77", "w1234", "w19999"];
    let mut found = [0u64; 4];
    let mut prefixed = 0u64;
    let (changed, mut texts) = (p.get("transaction", 0) == 1, Vec::new());
    for i in 0..docs {
        let words: Vec<String> = (0..5 + rng.below(8))
            .map(|_| format!("w{}", rng.skewed(vocabulary)))
            .collect();
        for (k, probe) in probes.iter().enumerate() {
            found[k] += u64::from(words.iter().any(|w| w == probe));
        }
        prefixed += u64::from(words.iter().any(|w| w.starts_with("w12")));
        let text = words.join(" ");
        nt.t(&ex(format!("d{i}")), &rdfs("label"), &format!("\"{text}\""))?;
        if changed {
            texts.push(text);
        }
    }
    let mut e = Expect::new();
    if changed {
        transaction(&texts, out)?;
    }
    for (k, probe) in probes.iter().enumerate() {
        e.insert(format!("docs_with_{probe}"), json!(found[k]));
    }
    e.insert("docs_with_prefix_w12".into(), json!(prefixed));
    Ok(e)
}

/// What a transaction changes in `texts`, the documents `d0` on: `OUT.small.ru` adds 7 documents with
/// the word and the phrase and removes 3 with only the one and 3 with only the other; `OUT.large.ru`
/// does that too, with 10,000 documents in all, the others with neither. So a query's hits, in
/// `OUT.hits.json` as published and within the transaction, are the same for both.
fn transaction(texts: &[String], out: &str) -> std::io::Result<()> {
    let (word, phrase) = ("w77", "w3 w5");
    let has = |i: usize, what: &str| format!(" {} ", texts[i]).contains(&format!(" {what} "));
    let find = |with: bool, and: bool| {
        (0..texts.len()).filter(move |&i| has(i, word) == with && has(i, phrase) == and)
    };
    let mut removed: Vec<usize> = find(true, false).take(3).collect();
    removed.extend(
        find(false, true)
            .take(3)
            .chain(find(false, false).take(2_994)),
    );
    let added = (0..7_000).map(|i| match i < 7 {
        true => format!("new{i} {phrase} {word}"),
        false => format!("new{i} w1"),
    });
    let label = |i: usize, text: &str| format!("<{EX}d{i}> <{RDFS}label> \"{text}\"");
    let removals: Vec<_> = removed.iter().map(|&i| label(i, &texts[i])).collect();
    let additions = added.enumerate();
    let additions: Vec<_> = additions
        .map(|(i, text)| label(texts.len() + i, &text))
        .collect();
    for (name, gone, new) in [("small", 6, 7), ("large", removals.len(), additions.len())] {
        let mut file = BufWriter::new(File::create(format!("{out}.{name}.ru"))?);
        for (verb, lines) in [("DELETE", &removals[..gone]), ("INSERT", &additions[..new])] {
            for some in lines.chunks(100) {
                writeln!(file, "{verb} DATA {{ {} }}", some.join(" . "))?;
            }
        }
        file.flush()?;
    }
    let mut hits = Map::new();
    for (name, what) in [("word", word), ("phrase", phrase)] {
        let row = |i: usize| ex(format!("d{i}"));
        let published: Vec<usize> = (0..texts.len()).filter(|&i| has(i, what)).collect();
        let kept = published
            .iter()
            .filter(|i| !removed[..6].contains(i))
            .copied();
        let pending: Vec<_> = kept.chain(texts.len()..texts.len() + 7).map(row).collect();
        let published: Vec<_> = published.into_iter().map(row).collect();
        let both = json!({"published": published, "pending": pending});
        hits.insert(name.into(), both);
    }
    std::fs::write(format!("{out}.hits.json"), Value::from(hits).to_string())
}

/// Embeddings of `dim` dimensions with a kind each, and the exact cosine 10 nearest of
/// kind 3 to five query vectors (`OUT` lists the query vectors in `expect`).
fn vectors(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, dim, kinds) = (
        p.get("items", 200_000) as usize,
        p.get("dim", 64) as usize,
        p.get("kinds", 10) as usize,
    );
    let mut data: Vec<Vec<f32>> = Vec::with_capacity(n);
    for i in 0..n {
        let v: Vec<f32> = (0..dim).map(|_| rng.unit() as f32 * 2.0 - 1.0).collect();
        let item = ex(format!("item{i}"));
        nt.t(
            &item,
            &ex("embedding"),
            &format!(
                "\"{}\"^^<{}>",
                nrese_engine::vector::lexical(&v),
                nrese_engine::vector::DATATYPE
            ),
        )?;
        nt.t(&item, &ex("kind"), &ex(format!("k{}", i % kinds)))?;
        data.push(v);
    }
    let cosine = |a: &[f32], b: &[f32]| {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        dot / (na * nb)
    };
    let mut e = Expect::new();
    for q in 0..5 {
        let query: Vec<f32> = (0..dim).map(|_| rng.unit() as f32 * 2.0 - 1.0).collect();
        let mut scored: Vec<(f32, usize)> = (0..n)
            .filter(|i| i % kinds == 3)
            .map(|i| (cosine(&query, &data[i]), i))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        e.insert(
            format!("query_{q}"),
            json!(nrese_engine::vector::lexical(&query)),
        );
        e.insert(
            format!("nearest_{q}"),
            json!(
                scored[..10]
                    .iter()
                    .map(|(_, i)| format!("item{i}"))
                    .collect::<Vec<_>>()
            ),
        );
    }
    Ok(e)
}

/// Turtle (not N-Triples), for the Turtle parser alone (`perf_lab --parse-turtle`): `entities`
/// subjects. `nested=0`: four flat IRI triples each. `nested=1`: one statement each using
/// every Turtle and RDF 1.2 bracket: a blank-node property list holding a two-item list, a
/// triple term, a reified triple and an annotation, 13 triples:
///
/// ```turtle
/// <s> <p> [ <q> <o> ; <r> ( <a> <b> ) ] ;
///     <t> <<( <a> <b> <o> )>> ;
///     <u> << <a> <b> <o> >> ;
///     <v> <o> {| <w> <x> |} .
/// ```
///
/// (`[ … ]` 3 triples, the list 4, `<t>` 1, the reified triple 2, `<v>` 1, its annotation 2.)
fn turtle(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, nested) = (p.get("entities", 250_000), p.get("nested", 0) != 0);
    let (a, b, x) = (ex("a"), ex("b"), ex("x"));
    let [pp, q, r, t, u, v, w] = ["p", "q", "r", "t", "u", "v", "w"].map(ex);
    for i in 0..n {
        let (s, o) = (ex(format!("s{i}")), ex(format!("o{i}")));
        if nested {
            writeln!(
                nt.out,
                "{s} {pp} [ {q} {o} ; {r} ( {a} {b} ) ] ;\n    {t} <<( {a} {b} {o} )>> ;\n    \
                 {u} << {a} {b} {o} >> ;\n    {v} {o} {{| {w} {x} |}} ."
            )?;
            nt.count += 13;
        } else {
            for p in [&pp, &q, &r, &t] {
                writeln!(nt.out, "{s} {p} {o} .")?;
            }
            nt.count += 4;
        }
    }
    let mut e = Expect::new();
    e.insert("entities".into(), json!(n));
    Ok(e)
}

/// Statements with reifiers (RDF 1.2 triple terms) that carry a source and a confidence.
fn rdf12(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, sources) = (p.get("statements", 1_000_000), p.get("sources", 100));
    let mut by_source = vec![0u64; sources as usize];
    let mut confident = 0u64;
    for i in 0..n {
        let (s, o) = (
            ex(format!("a{}", i / 4)),
            ex(format!("b{}", rng.below(n / 4))),
        );
        let rel = ex("rel");
        nt.t(&s, &rel, &o)?;
        let r = ex(format!("r{i}"));
        nt.t(&r, &rdf("reifies"), &format!("<<( {s} {rel} {o} )>>"))?;
        let source = (i % sources) as usize;
        by_source[source] += 1;
        nt.t(&r, &ex("source"), &ex(format!("src{source}")))?;
        let confidence = rng.below(100);
        confident += u64::from(confidence >= 90);
        nt.t(
            &r,
            &ex("confidence"),
            &typed(format!("0.{confidence:02}"), "decimal"),
        )?;
    }
    let mut e = Expect::new();
    e.insert("reifiers".into(), json!(n));
    e.insert("from_source_7".into(), json!(by_source[7]));
    e.insert("confident".into(), json!(confident));
    Ok(e)
}

/// A random directed graph (`edge`), for transitive closure as user rules (N3) and as a
/// Datalog program for Nemo; the closure's size computed by a search from every node.
fn graph(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, m) = (p.get("nodes", 2000) as usize, p.get("edges", 3000) as usize);
    let mut edges = BTreeSet::new();
    while edges.len() < m {
        let (a, b) = (rng.below(n as u64) as usize, rng.below(n as u64) as usize);
        edges.insert((a, b));
    }
    let mut succ = vec![Vec::new(); n];
    for &(a, b) in &edges {
        succ[a].push(b);
        nt.t(&ex(format!("v{a}")), &ex("edge"), &ex(format!("v{b}")))?;
    }
    let mut pairs = 0u64;
    let mut seen = vec![usize::MAX; n];
    for start in 0..n {
        let mut stack = succ[start].clone();
        while let Some(v) = stack.pop() {
            if seen[v] != start {
                seen[v] = start;
                pairs += 1;
                stack.extend(&succ[v]);
            }
        }
    }
    let mut e = Expect::new();
    e.insert("edges".into(), json!(edges.len()));
    e.insert("path_pairs".into(), json!(pairs));
    Ok(e)
}

/// People who each take three things in a row of a ring of courses and, after them, a quarter as
/// many clubs; every twentieth of them is no `Person`. `students`: the people who take a course.
fn takers(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (people, courses) = (p.get("people", 20_000), p.get("courses", 4000));
    let ring = courses + courses / 4;
    let mut students = 0u64;
    for c in 0..ring {
        let class = if c < courses { "Course" } else { "Club" };
        nt.t(&ex(format!("c{c}")), &rdf("type"), &ex(class))?;
    }
    for i in 0..people {
        let (u, person, start) = (ex(format!("u{i}")), i % 20 != 0, rng.below(ring));
        let class = if person { "Person" } else { "Guest" };
        nt.t(&u, &rdf("type"), &ex(class))?;
        let mut takes = false;
        for c in (0..3).map(|k| (start + k) % ring) {
            nt.t(&u, &ex("takesCourse"), &ex(format!("c{c}")))?;
            takes |= c < courses;
        }
        students += u64::from(person && takes);
    }
    let mut e = Expect::new();
    e.insert("students".into(), json!(students));
    Ok(e)
}

/// Blank nodes that canonicalisation must not branch on: one node with `twins` equal
/// children, and `rings` rings of `ring` nodes (automorphisms that aren't twins). Also
/// writes `OUT.shuffled.nt`, the same graph with other labels in another order: both
/// canonicalise to the same quads.
fn twins(p: &Params, rng: &mut Rng, nt: &mut Nt, out: &str) -> std::io::Result<Expect> {
    let (twins, rings, ring) = (p.get("twins", 2000), p.get("rings", 50), p.get("ring", 12));
    let mut lines = Vec::new();
    for i in 0..twins {
        lines.push(format!("_:root {} _:c{i}", ex("child")));
        lines.push(format!("_:c{i} {} \"same\"", ex("v")));
    }
    for r in 0..rings {
        for i in 0..ring {
            lines.push(format!(
                "_:r{r}_{i} {} _:r{r}_{}",
                ex("next"),
                (i + 1) % ring
            ));
        }
        lines.push(format!("_:r{r}_0 {} \"ring\"", ex("v")));
    }
    for line in &lines {
        nt.count += 1;
        writeln!(nt.out, "{line} .")?;
    }
    // Relabelled (a suffix on every label) and shuffled.
    let mut shuffled: Vec<String> = lines.iter().map(|l| l.replace("_:", "_:x")).collect();
    for i in (1..shuffled.len()).rev() {
        shuffled.swap(i, rng.below(i as u64 + 1) as usize);
    }
    let mut other = BufWriter::new(File::create(format!("{out}.shuffled.nt"))?);
    for line in &shuffled {
        writeln!(other, "{line} .")?;
    }
    other.flush()?;
    Ok(Expect::new())
}

/// Writes `node a owl:Restriction ; owl:onProperty property` and returns the node.
fn restriction(nt: &mut Nt, id: &str, property: &str) -> std::io::Result<String> {
    let node = format!("_:{id}");
    nt.t(&node, &rdf("type"), &owl("Restriction"))?;
    nt.t(&node, &owl("onProperty"), property)?;
    Ok(node)
}

/// An RDF list of `items`; returns its head.
fn list(nt: &mut Nt, id: &str, items: &[String]) -> std::io::Result<String> {
    let mut next = rdf("nil");
    for (i, item) in items.iter().enumerate().rev() {
        let cell = format!("_:{id}_{i}");
        nt.t(&cell, &rdf("first"), item)?;
        nt.t(&cell, &rdf("rest"), &next)?;
        next = cell;
    }
    Ok(next)
}

/// Definitions `C_i ≡ ∃hasPart.D_i` over a transitive `hasPart`, with `D_i ⊑
/// ∃hasPart.D_(i+1)` around a cycle and an instance of each `D_i` (the shape of
/// ore_ont_10212). Consistent; Horn once `∃R.D ⊑ C` over a transitive R is read as
/// `D ⊑ ∀R⁻.C`, so the tableau never branches.
fn dl_transitive(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let n = p.get("definitions", 400);
    let has_part = ex("hasPart");
    nt.t(&has_part, &rdf("type"), &owl("ObjectProperty"))?;
    nt.t(&has_part, &rdf("type"), &owl("TransitiveProperty"))?;
    for i in 0..n {
        let (c, d) = (ex(format!("C{i}")), ex(format!("D{i}")));
        let r = restriction(nt, &format!("def{i}"), &has_part)?;
        nt.t(&r, &owl("someValuesFrom"), &d)?;
        nt.t(&c, &owl("equivalentClass"), &r)?;
        let s = restriction(nt, &format!("next{i}"), &has_part)?;
        nt.t(&s, &owl("someValuesFrom"), &ex(format!("D{}", (i + 1) % n)))?;
        nt.t(&d, &rdfs("subClassOf"), &s)?;
        nt.t(&ex(format!("a{i}")), &rdf("type"), &d)?;
    }
    let mut e = Expect::new();
    e.insert("answer".into(), json!("consistent"));
    // Every D has a part in every other, so all C are one class and every D is below each of them.
    e.insert("subsumptions".into(), json!(2 * n * n - n));
    Ok(e)
}

/// Qualified number restrictions that must be met exactly: every `A` has at least `n`
/// R-successors in `B = B1 ⊔ B2` (disjoint), at most n/2 in each; `individuals` instances
/// of A. Consistent for even n; `over=1` asks for n+1 and is inconsistent.
fn dl_number(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, individuals, over) = (p.get("n", 12), p.get("individuals", 20), p.get("over", 0));
    let r = ex("R");
    nt.t(&r, &rdf("type"), &owl("ObjectProperty"))?;
    let (a, b, b1, b2) = (ex("A"), ex("B"), ex("B1"), ex("B2"));
    let nni = |k: u64| typed(k, "nonNegativeInteger");
    let at_least = restriction(nt, "atleast", &r)?;
    nt.t(&at_least, &owl("minQualifiedCardinality"), &nni(n + over))?;
    nt.t(&at_least, &owl("onClass"), &b)?;
    nt.t(&a, &rdfs("subClassOf"), &at_least)?;
    let union = list(nt, "union", &[b1.clone(), b2.clone()])?;
    nt.t(&b, &owl("unionOf"), &union)?;
    nt.t(&b1, &owl("disjointWith"), &b2)?;
    for (id, class) in [("most1", &b1), ("most2", &b2)] {
        let at_most = restriction(nt, id, &r)?;
        nt.t(&at_most, &owl("maxQualifiedCardinality"), &nni(n / 2))?;
        nt.t(&at_most, &owl("onClass"), class)?;
        nt.t(&a, &rdfs("subClassOf"), &at_most)?;
    }
    for i in 0..individuals {
        nt.t(&ex(format!("x{i}")), &rdf("type"), &a)?;
    }
    let mut e = Expect::new();
    e.insert(
        "answer".into(),
        json!(if over > 0 || n % 2 == 1 {
            "inconsistent"
        } else {
            "consistent"
        }),
    );
    Ok(e)
}

/// Nominals: a class of `colours` named colours, all different; `nodes` individuals in a
/// ring, each with exactly one colour from the class and a colour of its own differing
/// from its successor's. Consistent with at least two colours (an even ring).
fn dl_nominals(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (colours, nodes) = (p.get("colours", 3), p.get("nodes", 60));
    let has = ex("hasColour");
    nt.t(&has, &rdf("type"), &owl("ObjectProperty"))?;
    nt.t(&has, &rdf("type"), &owl("FunctionalProperty"))?;
    let names: Vec<String> = (0..colours).map(|c| ex(format!("colour{c}"))).collect();
    let one_of = list(nt, "colours", &names)?;
    let colour = ex("Colour");
    nt.t(&colour, &owl("oneOf"), &one_of)?;
    let members = list(nt, "different", &names)?;
    nt.t("_:alldiff", &rdf("type"), &owl("AllDifferent"))?;
    nt.t("_:alldiff", &owl("distinctMembers"), &members)?;
    let node = ex("Node");
    let some = restriction(nt, "some", &has)?;
    nt.t(&some, &owl("someValuesFrom"), &colour)?;
    nt.t(&node, &rdfs("subClassOf"), &some)?;
    // A colour per node, differing from the next node's: as `differentFrom` on fresh
    // colour individuals equated to the class by the functional property.
    for i in 0..nodes {
        let x = ex(format!("n{i}"));
        nt.t(&x, &rdf("type"), &node)?;
        nt.t(&x, &has, &ex(format!("c{i}")))?;
    }
    for i in 0..nodes {
        nt.t(
            &ex(format!("c{i}")),
            &owl("differentFrom"),
            &ex(format!("c{}", (i + 1) % nodes)),
        )?;
    }
    let mut e = Expect::new();
    let colourable = colours >= 3 || (colours == 2 && nodes % 2 == 0);
    e.insert(
        "answer".into(),
        json!(if colourable {
            "consistent"
        } else {
            "inconsistent"
        }),
    );
    Ok(e)
}

/// At least `n` values of `xsd:byte` (W3C I5.8-002's shape): consistent up to 256, and
/// inconsistent above.
fn dl_datatypes(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let n = p.get("n", 256);
    let dp = ex("dp");
    nt.t(&dp, &rdf("type"), &owl("DatatypeProperty"))?;
    let r = restriction(nt, "bytes", &dp)?;
    nt.t(
        &r,
        &owl("minQualifiedCardinality"),
        &typed(n, "nonNegativeInteger"),
    )?;
    nt.t(&r, &owl("onDataRange"), &format!("<{XSD}byte>"))?;
    nt.t(&ex("x"), &rdf("type"), &r)?;
    let mut e = Expect::new();
    e.insert(
        "answer".into(),
        json!(if n <= 256 {
            "consistent"
        } else {
            "inconsistent"
        }),
    );
    Ok(e)
}

/// A large role hierarchy of transitive roles under `partOf`, and `DisjointClasses(A_i,
/// ∃partOf.B_i)` axioms: the universal each one needs walks the automaton of `partOf`,
/// which must stay a few states (ore_ont_1066's shape).
fn dl_roles(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (roles, axioms) = (p.get("roles", 60), p.get("axioms", 200));
    let part_of = ex("partOf");
    nt.t(&part_of, &rdf("type"), &owl("TransitiveProperty"))?;
    for r in 1..roles {
        let role = ex(format!("part{r}"));
        nt.t(&role, &rdf("type"), &owl("ObjectProperty"))?;
        if r % 2 == 0 {
            nt.t(&role, &rdf("type"), &owl("TransitiveProperty"))?;
        }
        let parent = if r < 2 {
            part_of.clone()
        } else {
            ex(format!("part{}", r / 2))
        };
        nt.t(&role, &rdfs("subPropertyOf"), &parent)?;
    }
    for i in 0..axioms {
        let some = restriction(nt, &format!("p{i}"), &part_of)?;
        nt.t(&some, &owl("someValuesFrom"), &ex(format!("B{i}")))?;
        nt.t(&ex(format!("A{i}")), &owl("disjointWith"), &some)?;
        let role = ex(format!("part{}", 1 + i % (roles - 1)));
        nt.t(&ex(format!("a{i}")), &role, &ex(format!("b{i}")))?;
        nt.t(
            &ex(format!("b{i}")),
            &rdf("type"),
            &ex(format!("B{}", (i + 1) % axioms)),
        )?;
    }
    let mut e = Expect::new();
    e.insert("answer".into(), json!("consistent"));
    Ok(e)
}

/// Keys over transitive (non-simple) properties: `HasKey(A (r_0 .. r_(properties-1)) ())`,
/// `members` named instances of A, each reaching the same `z` through every r_p, and
/// `DifferentIndividuals(a0 a1)`. The key equates every pair of members, so two or more
/// members contradict the difference: inconsistent; one member is consistent (PR #48's
/// timing inputs, written by perf_lab instead of a job's environment).
fn dl_keys(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (members, properties) = (p.get("members", 100), p.get("properties", 1).max(1));
    let (a, z) = (ex("A"), ex("z"));
    nt.t(&a, &rdf("type"), &owl("Class"))?;
    nt.t(&z, &rdf("type"), &owl("NamedIndividual"))?;
    let roles: Vec<String> = (0..properties).map(|r| ex(format!("r{r}"))).collect();
    for role in &roles {
        nt.t(role, &rdf("type"), &owl("ObjectProperty"))?;
        nt.t(role, &rdf("type"), &owl("TransitiveProperty"))?;
    }
    let key = list(nt, "key", &roles)?;
    nt.t(&a, &owl("hasKey"), &key)?;
    for i in 0..members {
        let x = ex(format!("a{i}"));
        nt.t(&x, &rdf("type"), &owl("NamedIndividual"))?;
        nt.t(&x, &rdf("type"), &a)?;
        for role in &roles {
            nt.t(&x, role, &z)?;
        }
    }
    if members >= 2 {
        nt.t(&ex("a0"), &owl("differentFrom"), &ex("a1"))?;
    }
    let mut e = Expect::new();
    e.insert(
        "answer".into(),
        json!(if members >= 2 {
            "inconsistent"
        } else {
            "consistent"
        }),
    );
    Ok(e)
}

/// The number shortcut's supported fragment (PR #38's timing input): `D ≡ {d}`, `D ≡ =2 p⁻`,
/// `N ≡ ∃p.D`, `N ≡ =3 q⁻`, `NM ≡ ∃q.N`, p and q functional with named domains and ranges.
/// A model: d, two N with p to d, three NM with q to each N. Consistent.
fn dl_number_fragment(nt: &mut Nt) -> std::io::Result<Expect> {
    let (d_class, n_class, nm_class, d) = (ex("D"), ex("N"), ex("NM"), ex("d"));
    let (pr, qr) = (ex("p"), ex("q"));
    for class in [&d_class, &n_class, &nm_class] {
        nt.t(class, &rdf("type"), &owl("Class"))?;
    }
    nt.t(&d, &rdf("type"), &owl("NamedIndividual"))?;
    for role in [&pr, &qr] {
        nt.t(role, &rdf("type"), &owl("ObjectProperty"))?;
        nt.t(role, &rdf("type"), &owl("FunctionalProperty"))?;
    }
    let one = list(nt, "one", std::slice::from_ref(&d))?;
    nt.t("_:oneOf", &rdf("type"), &owl("Class"))?;
    nt.t("_:oneOf", &owl("oneOf"), &one)?;
    nt.t(&d_class, &owl("equivalentClass"), "_:oneOf")?;
    // `=k r⁻` (unqualified): a restriction on the inverse of r.
    fn exactly(nt: &mut Nt, id: &str, role: &str, k: u64) -> std::io::Result<String> {
        let inverse = format!("_:{id}_inverse");
        nt.t(&inverse, &owl("inverseOf"), role)?;
        let node = restriction(nt, id, &inverse)?;
        nt.t(&node, &owl("cardinality"), &typed(k, "nonNegativeInteger"))?;
        Ok(node)
    }
    let two = exactly(nt, "twoP", &pr, 2)?;
    nt.t(&d_class, &owl("equivalentClass"), &two)?;
    let some_p = restriction(nt, "someP", &pr)?;
    nt.t(&some_p, &owl("someValuesFrom"), &d_class)?;
    nt.t(&n_class, &owl("equivalentClass"), &some_p)?;
    let three = exactly(nt, "threeQ", &qr, 3)?;
    nt.t(&n_class, &owl("equivalentClass"), &three)?;
    let some_q = restriction(nt, "someQ", &qr)?;
    nt.t(&some_q, &owl("someValuesFrom"), &n_class)?;
    nt.t(&nm_class, &owl("equivalentClass"), &some_q)?;
    nt.t(&pr, &rdfs("domain"), &n_class)?;
    nt.t(&pr, &rdfs("range"), &d_class)?;
    nt.t(&qr, &rdfs("domain"), &nm_class)?;
    nt.t(&qr, &rdfs("range"), &n_class)?;
    let mut e = Expect::new();
    e.insert("answer".into(), json!("consistent"));
    Ok(e)
}

/// A random OWL 2 EL ontology of `classes` classes: a subclass DAG, existentials,
/// definitions by conjunctions, a role hierarchy with a transitive role and a chain.
/// Every class and property is declared: OWL API readers (ELK, Konclude, HermiT through the
/// DL kit) drop axioms about undeclared terms, and so classified a weaker ontology.
fn el(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, roles) = (p.get("classes", 100_000), p.get("roles", 12));
    for r in 0..roles {
        nt.t(&ex(format!("r{r}")), &rdf("type"), &owl("ObjectProperty"))?;
    }
    for r in 1..roles {
        nt.t(
            &ex(format!("r{r}")),
            &rdfs("subPropertyOf"),
            &ex(format!("r{}", r / 2)),
        )?;
    }
    // A transitive role low in the hierarchy (a transitive top role chains every existential
    // to every other: a quadratic closure, not EL's typical shape).
    nt.t(
        &ex(format!("r{}", roles - 1)),
        &rdf("type"),
        &owl("TransitiveProperty"),
    )?;
    // The chain is regular by default (r1 ∘ r2 ⊑ r1, with r2 ⊑ r1), so HermiT and Openllet
    // take the ontology too. `irregular=1` puts it under r3 instead: r3 ⊑ r1 makes the role
    // hierarchy irregular, outside OWL 2 DL and OWL 2 EL alike (Structural Specification
    // §11.2, which Profiles §2.2.6 keeps for EL); HermiT refuses it.
    let chain = list(nt, "chain", &[ex("r1"), ex("r2")])?;
    let implied = if p.get("irregular", 0) == 1 {
        "r3"
    } else {
        "r1"
    };
    nt.t(&ex(implied), &owl("propertyChainAxiom"), &chain)?;
    for i in 0..n {
        let a = ex(format!("A{i}"));
        nt.t(&a, &rdf("type"), &owl("Class"))?;
        if i == 0 {
            continue;
        }
        nt.t(&a, &rdfs("subClassOf"), &ex(format!("A{}", rng.below(i))))?;
        let roll = rng.below(100);
        if roll < 30 {
            let some = restriction(nt, &format!("e{i}"), &ex(format!("r{}", rng.below(roles))))?;
            nt.t(
                &some,
                &owl("someValuesFrom"),
                &ex(format!("A{}", rng.below(n))),
            )?;
            nt.t(&a, &rdfs("subClassOf"), &some)?;
        } else if roll < 40 && i > 2 {
            let some = restriction(nt, &format!("d{i}"), &ex(format!("r{}", rng.below(roles))))?;
            nt.t(
                &some,
                &owl("someValuesFrom"),
                &ex(format!("A{}", rng.below(i))),
            )?;
            let parts = list(
                nt,
                &format!("and{i}"),
                &[ex(format!("A{}", rng.below(i))), some],
            )?;
            let and = format!("_:i{i}");
            nt.t(&and, &owl("intersectionOf"), &parts)?;
            let d = ex(format!("D{i}"));
            nt.t(&d, &rdf("type"), &owl("Class"))?;
            nt.t(&d, &owl("equivalentClass"), &and)?;
        }
    }
    Ok(Expect::new())
}

/// A Horn ontology beyond EL: inverse roles and universals over them, for the context core
/// and the hypertableau.
fn horn(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let n = p.get("classes", 20_000);
    let r = ex("r");
    // Declared, as in `el`.
    for property in [&r, &ex("rInv")] {
        nt.t(property, &rdf("type"), &owl("ObjectProperty"))?;
    }
    nt.t(&ex("rInv"), &owl("inverseOf"), &r)?;
    for i in 0..n {
        let a = ex(format!("A{i}"));
        nt.t(&a, &rdf("type"), &owl("Class"))?;
        if i == 0 {
            continue;
        }
        nt.t(&a, &rdfs("subClassOf"), &ex(format!("A{}", rng.below(i))))?;
        match rng.below(10) {
            0..=2 => {
                let some = restriction(nt, &format!("s{i}"), &r)?;
                nt.t(
                    &some,
                    &owl("someValuesFrom"),
                    &ex(format!("A{}", rng.below(n))),
                )?;
                nt.t(&a, &rdfs("subClassOf"), &some)?;
            }
            3..=4 => {
                let all = restriction(nt, &format!("u{i}"), &ex("rInv"))?;
                nt.t(
                    &all,
                    &owl("allValuesFrom"),
                    &ex(format!("A{}", rng.below(n))),
                )?;
                nt.t(&a, &rdfs("subClassOf"), &all)?;
            }
            _ => {}
        }
    }
    Ok(Expect::new())
}

/// One giant `owl:sameAs` class of `size` individuals (two chains joined by one bridge
/// link, as erroneous LOD links make them), each with a value, beside `groups` small
/// classes of 10. The commit deletes the bridge: the class splits in two.
fn sameas_giant(p: &Params, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let (size, groups) = (p.get("size", 20_000), p.get("groups", 5_000));
    let same = owl("sameAs");
    let half = size / 2;
    for j in 0..size {
        let x = ex(format!("g{j}"));
        nt.t(&x, &ex("val"), &format!("\"g{j}\""))?;
        if j + 1 < size && j + 1 != half {
            nt.t(&x, &same, &ex(format!("g{}", j + 1)))?;
        }
    }
    let (left, right) = (ex(format!("g{}", half - 1)), ex(format!("g{half}")));
    nt.t(&left, &same, &right)?;
    for g in 0..groups {
        for j in 0..10 {
            let x = ex(format!("s{g}_{j}"));
            nt.t(&x, &ex("val"), &format!("\"s{g}_{j}\""))?;
            if j < 9 {
                nt.t(&x, &same, &ex(format!("s{g}_{}", j + 1)))?;
            }
        }
    }
    let mut out = BufWriter::new(File::create(commits)?);
    writeln!(out, "DELETE DATA {{ {left} {same} {right} }}")?;
    out.flush()?;
    let mut e = Expect::new();
    e.insert("values".into(), json!(size * size + groups * 100));
    e.insert(
        "values_after_split".into(),
        json!(2 * half * half + groups * 100),
    );
    e.insert("giant_values".into(), json!(size));
    Ok(e)
}

/// A first commit into an empty store, as a data-modelling application loads its
/// ontologies (its A/B harness's subclass chain, 21 Oct 2026): `classes` classes in a
/// `rdfs:subClassOf` chain and `individuals` members of the last, as one INSERT DATA; with
/// `ranged=1`, also a property with a range and one literal value, whose conclusion (the
/// literal's type) no store holds (PR #46). The data file stays empty.
fn first_load(p: &Params, commits: &str) -> std::io::Result<Expect> {
    let (classes, individuals) = (p.get("classes", 250), p.get("individuals", 400));
    let t = |s: &str, p: &str, o: &str| format!("{s} {p} {o} .");
    let mut statements = Vec::new();
    for n in 0..classes {
        let class = ex(format!("C{n}"));
        statements.push(t(&class, &rdf("type"), &owl("Class")));
        if n > 0 {
            statements.push(t(&class, &rdfs("subClassOf"), &ex(format!("C{}", n - 1))));
        }
    }
    let last = ex(format!("C{}", classes - 1));
    for i in 0..individuals {
        statements.push(t(&ex(format!("i{i}")), &rdf("type"), &last));
    }
    if p.get("ranged", 0) == 1 {
        statements.push(t(&ex("note"), &rdfs("range"), &format!("<{XSD}string>")));
        statements.push(t(&ex("i0"), &ex("note"), "\"x\""));
    }
    let mut out = BufWriter::new(File::create(commits)?);
    writeln!(out, "INSERT DATA {{ {} }}", statements.join(" "))?;
    out.flush()?;
    let mut e = Expect::new();
    e.insert("members".into(), json!(individuals));
    Ok(e)
}

/// Two directed graphs on `nodes` nodes with `degree` out-edges each: `u` with uniform
/// targets, `s` with targets skewed towards a few hubs (the high length ratios that make
/// intersections gallop). Their directed triangles, counted here.
fn dense(p: &Params, rng: &mut Rng, nt: &mut Nt) -> std::io::Result<Expect> {
    let (n, degree) = (
        p.get("nodes", 50_000) as usize,
        p.get("degree", 12) as usize,
    );
    let mut e = Expect::new();
    for (name, skewed) in [("u", false), ("s", true)] {
        let mut out: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); n];
        for (a, targets) in out.iter_mut().enumerate() {
            while targets.len() < degree {
                let b = if skewed {
                    rng.skewed(n as u64) as usize
                } else {
                    rng.below(n as u64) as usize
                };
                if b != a {
                    targets.insert(b);
                }
            }
        }
        let predicate = ex(name);
        for (a, targets) in out.iter().enumerate() {
            for &b in targets {
                nt.t(&ex(format!("v{a}")), &predicate, &ex(format!("v{b}")))?;
            }
        }
        // Directed triangles a -> b -> c -> a, each counted once per starting node.
        let mut triangles = 0u64;
        for (a, targets) in out.iter().enumerate() {
            for &b in targets {
                for &c in &out[b] {
                    triangles += u64::from(out[c].contains(&a));
                }
            }
        }
        e.insert(format!("triangles_{name}"), json!(triangles));
    }
    Ok(e)
}

/// The churn schema and people, and commits of growing size: `sizes` people added in one
/// commit each (1, 10, 100, ...), then removed again in one commit each, from the largest.
/// The sweep of delta against store size that decides when maintenance beats
/// rematerialisation (R3-S2's missing experiment).
fn batches(p: &Params, nt: &mut Nt, commits: &str) -> std::io::Result<Expect> {
    let people = p.get("people", 200_000);
    let steps = p.get("steps", 5) as u32;
    // The schema and data are churn's; its own commits are not written.
    let base = Params(BTreeMap::from([
        ("people".to_owned(), people.to_string()),
        ("changes".to_owned(), "0".to_owned()),
    ]));
    churn(&base, nt, &format!("{commits}.unused"))?;
    let _ = std::fs::remove_file(format!("{commits}.unused"));
    let person = |i: u64| {
        format!(
            "<{EX}batch{i}> a <{EX}GraduateStudent> ; <{EX}advisor> <{EX}prof{}> ; <{EX}memberOf> <{EX}dept{}> .",
            i % 500,
            i % 50
        )
    };
    let mut out = BufWriter::new(File::create(commits)?);
    let mut first = 0u64;
    let mut ranges = Vec::new();
    for step in 0..steps {
        let size = 10u64.pow(step);
        ranges.push((first, first + size));
        let body: Vec<String> = (first..first + size).map(person).collect();
        writeln!(out, "INSERT DATA {{ {} }}", body.join(" "))?;
        first += size;
    }
    for &(from, to) in ranges.iter().rev() {
        let body: Vec<String> = (from..to).map(person).collect();
        writeln!(out, "DELETE DATA {{ {} }}", body.join(" "))?;
    }
    out.flush()?;
    let mut e = Expect::new();
    e.insert("people".into(), json!(people));
    e.insert("commits".into(), json!(2 * steps));
    Ok(e)
}

/// Equality added to LUBM (loaded beside it): `one=1` asserts one `owl:sameAs` between two
/// of LUBM 10's graduate students; `depth=D` adds `chains` functional-property cascades of
/// depth D: `a fp b1`, `a fp c1` equate b1 and c1, whose own `fp` values then equate, D
/// levels down, so each merge triggers the next.
fn eq_addon(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (one, depth, chains) = (p.get("one", 0), p.get("depth", 0), p.get("chains", 1000));
    let lubm = |local: &str| format!("<http://www.Department0.University0.edu/{local}>");
    if one > 0 {
        nt.t(
            &lubm("GraduateStudent1"),
            &owl("sameAs"),
            &lubm("GraduateStudent2"),
        )?;
    }
    let fp = ex("fp");
    if depth > 0 {
        nt.t(&fp, &rdf("type"), &owl("FunctionalProperty"))?;
    }
    for c in 0..if depth > 0 { chains } else { 0 } {
        nt.t(&ex(format!("a{c}")), &fp, &ex(format!("b{c}_1")))?;
        nt.t(&ex(format!("a{c}")), &fp, &ex(format!("c{c}_1")))?;
        for d in 1..depth {
            nt.t(
                &ex(format!("b{c}_{d}")),
                &fp,
                &ex(format!("b{c}_{}", d + 1)),
            )?;
            nt.t(
                &ex(format!("c{c}_{d}")),
                &fp,
                &ex(format!("c{c}_{}", d + 1)),
            )?;
        }
    }
    let mut e = Expect::new();
    // Each cascade equates b_d with c_d at every depth: `depth` classes of two per chain,
    // and the asserted pair: sameAs pairs (reflexive included) are 4 per class.
    e.insert("same_as_pairs".into(), json!(4 * depth * chains + 4 * one));
    Ok(e)
}

/// A transitive property `p` fed over several rounds: of each chain's edges, a third are
/// asserted as `p`, a third as its inverse `r`, and a third through a property chain
/// `h ∘ h ⊑ p` whose `h` edges come from `g ⊑ h` and the inverse of `hInv`. The modules
/// then close `p` again in each round that rules add to it.
fn fed_chain(p: &Params, nt: &mut Nt) -> std::io::Result<Expect> {
    let (chains, length) = (p.get("chains", 2), p.get("length", 1500));
    let (pp, r, h) = (ex("p"), ex("r"), ex("h"));
    nt.t(&pp, &rdf("type"), &owl("TransitiveProperty"))?;
    nt.t(&r, &owl("inverseOf"), &pp)?;
    nt.t(&ex("g"), &rdfs("subPropertyOf"), &h)?;
    nt.t(&ex("hInv"), &owl("inverseOf"), &h)?;
    let chain = list(nt, "hh", &[h.clone(), h.clone()])?;
    nt.t(&pp, &owl("propertyChainAxiom"), &chain)?;
    for c in 0..chains {
        let n = |i: u64| ex(format!("n{c}_{i}"));
        for i in 0..length {
            let (a, b) = (n(i), n(i + 1));
            match i % 3 {
                0 => nt.t(&a, &pp, &b)?,
                1 => nt.t(&b, &r, &a)?,
                _ => {
                    let m = ex(format!("m{c}_{i}"));
                    nt.t(&a, &ex("g"), &m)?;
                    nt.t(&b, &ex("hInv"), &m)?;
                }
            }
        }
    }
    let mut e = Expect::new();
    e.insert("pairs".into(), json!(chains * length * (length + 1) / 2));
    Ok(e)
}

/// Support graph sets under strain (`support_family`, shared with the store's tests), as
/// N-Quads, from the parameters `Family::from_params` reads. `OUT.reader` names the graphs of
/// one of the targets' sets, drawn from the seed; `OUT.commits.ru` adds a statement, then
/// 1,000, of new subjects. The answers are the family's oracle's for that reader, before and
/// after the commits.
fn support_stress(p: &Params, nt: &mut Nt, out: &str, commits: &str) -> std::io::Result<Expect> {
    use crate::support_family::{EX, Family, Quad, members_of_d};
    let params = p.0.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    let family = Family::from_params(params)
        .ok_or_else(|| std::io::Error::other("support-stress: a parameter isn't a number"))?;
    let (shape, subjects) = (family.shape, family.subjects);
    let mut quads = family.quads();
    for quad in &quads {
        writeln!(nt.out, "{}", quad.nquad())?;
        nt.count += 1;
    }
    let reader = family.reader();
    let lines: String = reader.iter().map(|graph| format!("{graph}\n")).collect();
    std::fs::write(format!("{out}.reader"), lines)?;
    let probe = format!("{EX}x0");
    let answers = |quads: &[Quad]| {
        let members = members_of_d(quads, &reader);
        (members.contains(&probe).to_string(), members.len())
    };
    let (seen, count) = answers(&quads);
    // New subjects' statements: the first alone, then the next thousand.
    let mut new = (subjects..).flat_map(|j| family.subject(j));
    let one: Vec<Quad> = new.by_ref().take(1).collect();
    let thousand: Vec<Quad> = new.take(1000).collect();
    let update = |quads: &[Quad]| -> String {
        let data: String = quads
            .iter()
            .map(|q| match &q.g {
                Some(g) => format!("GRAPH <{g}> {{ <{}> <{}> <{}> }} ", q.s, q.p, q.o),
                None => format!("<{}> <{}> <{}> . ", q.s, q.p, q.o),
            })
            .collect();
        format!("INSERT DATA {{ {data}}}")
    };
    std::fs::write(
        commits,
        format!("{}\n{}\n", update(&one), update(&thousand)),
    )?;
    // The reader's own updates (`perf_lab --support-updates`), into the first of its graphs,
    // after the commits: they write markers only, so `ex:D` stays as it is, and each leaves one
    // marker per member of it (`marked`, `seen`: the count after the commits).
    std::fs::write(
        format!("{out}.updates.ru"),
        crate::support::updates(&reader[0]),
    )?;
    quads.extend(one);
    quads.extend(thousand);
    let (seen_after, count_after) = answers(&quads);
    let mut e = Expect::new();
    e.insert("sets".into(), json!(shape.sets()));
    e.insert("graphs".into(), json!(family.graphs.len()));
    e.insert("reader_graphs".into(), json!(reader.len()));
    e.insert("probe".into(), json!(seen));
    e.insert("count".into(), json!(count));
    e.insert("probe_after_commits".into(), json!(seen_after));
    e.insert("count_after_commits".into(), json!(count_after));
    e.insert("marked".into(), json!(count_after));
    e.insert("seen".into(), json!(count_after));
    Ok(e)
}

/// The data of the page, text and reading cases, read back from the files.
#[cfg(test)]
mod page_text_and_document_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::File;
    use std::io::BufWriter;

    use nrese_rdf_io::{RdfFormat, RdfParser};

    use super::{Expect, Nt, Params};

    /// What `generate KIND` with `params` leaves at its path and beside it, under each of `ends`.
    fn written(kind: &str, params: &[&str], ends: &[&str]) -> Vec<Vec<u8>> {
        let dir = tempfile::tempdir().expect("a directory");
        let file = dir.path().join("data").to_string_lossy().into_owned();
        let args = [&[kind, &file], params].concat();
        super::main(&args.iter().map(|&a| a.to_owned()).collect::<Vec<_>>()).expect("written");
        let read = |end: &&str| std::fs::read(format!("{file}{end}")).expect("a file");
        ends.iter().map(read).collect()
    }

    fn statements(bytes: &[u8], format: RdfFormat) -> Vec<String> {
        let parser = RdfParser::from_format(format).for_slice(bytes);
        parser
            .map(|quad| quad.expect("readable").to_string())
            .collect()
    }

    /// Spec: the Binary RDF file holds the N-Triples file's statements, and the RDF/XML file ten
    /// statements a node.
    #[test]
    fn documents_hold_the_same_literals_twice_and_ten_statements_a_node() {
        let params = ["literals=30", "nodes=12"];
        let files = written("documents", &params, &["", ".brf", ".rdf"]);
        let plain = statements(&files[0], RdfFormat::NTriples);
        assert_eq!(plain.iter().collect::<BTreeSet<_>>().len(), 30);
        assert_eq!(statements(&files[1], RdfFormat::BinaryRdf), plain);
        let nodes = statements(&files[2], RdfFormat::RdfXml);
        assert_eq!(nodes.iter().collect::<BTreeSet<_>>().len(), 12 * 10);
        // One node in four can't be read; the others are the same as before.
        let some = written("documents", &["literals=0", "nodes=12", "bad=4"], &[".rdf"]);
        let whole = String::from_utf8(files[2].clone()).expect("text");
        let some = String::from_utf8(some[0].clone()).expect("text");
        assert_eq!(some.matches("about=\"item ").count(), 3);
        assert_eq!(some.replace("about=\"item ", "about=\"item"), whole);
    }

    /// Spec: of the `own` rows every `partners`th has a partner in `pair`, or none does; `pair` is the
    /// larger, so a join starts from `own`. The rows that only reasoning adds are other ones, half of
    /// `both`'s. What a case doesn't ask for isn't written.
    #[test]
    fn pages_have_the_partners_and_kinds_they_are_asked_for() {
        let subjects = |params: &[&str]| {
            let files = written("pages", params, &[""]);
            let mut rows: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for line in String::from_utf8(files[0].clone()).expect("text").lines() {
                let mut terms = line.split(' ').map(str::to_owned);
                let (s, p) = (terms.next().expect("a subject"), terms.next().expect("one"));
                rows.entry(p).or_default().push(s);
            }
            move |p: &str| rows.get(&super::ex(p)).cloned().unwrap_or_default()
        };
        for (partners, wanted) in [("partners=3", 400), ("partners=0", 0)] {
            let rows = subjects(&["rows=1200", partners, "inferred=50"]);
            let (own, pair) = (rows("own"), rows("pair"));
            assert_eq!(own.len(), 1200);
            assert!(pair.len() > own.len());
            assert_eq!(own.iter().filter(|s| pair.contains(s)).count(), wanted);
            assert_eq!(rows("near").len(), 50);
            assert!(!rows("near").iter().any(|s| own.contains(s)));
            assert!(rows("both").is_empty() && rows("other").is_empty());
        }
        let rows = subjects(&["rows=0", "both=80"]);
        assert!(rows("own").is_empty() && rows("pair").is_empty());
        assert_eq!((rows("both").len(), rows("other").len()), (40, 40));
        assert!(!rows("both").iter().any(|s| rows("other").contains(s)));
    }

    type Generator = fn(&Params, &mut Nt) -> std::io::Result<Expect>;

    /// What `generator` says of its data, and the statements: subject, predicate and the rest.
    fn answered(generator: Generator, params: &[(&str, u64)]) -> (Expect, Vec<[String; 3]>) {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("data");
        let owned = |&(key, value): &(&str, u64)| (key.to_owned(), value.to_string());
        let mut nt = Nt {
            out: BufWriter::new(File::create(&path).expect("a file")),
            count: 0,
            spread: false,
        };
        let expect = generator(&Params(params.iter().map(owned).collect()), &mut nt);
        drop(nt);
        let text = std::fs::read_to_string(&path).expect("text");
        let terms = |line: &str| {
            let mut terms = line
                .trim_end_matches(" .")
                .splitn(3, ' ')
                .map(str::to_owned);
            [(); 3].map(|()| terms.next().expect("a term"))
        };
        (
            expect.expect("generated"),
            text.lines().map(terms).collect(),
        )
    }

    /// Spec: one object in `keep` is an IRI.
    #[test]
    fn kinds_keep_one_in_so_many() {
        let (expect, lines) = answered(super::kinds, &[("rows", 300), ("keep", 100)]);
        let kept = lines.iter().filter(|[_, _, o]| !o.contains('"')).count();
        assert_eq!((lines.len(), kept, &expect["kept"]), (300, 3, &3.into()));
    }

    /// Spec: the answers are those of the patterns read by their definition, row by row: a row
    /// without a value takes any match. Some rows pass and some fail, so that a filter that is left
    /// out, always true or always false shows.
    #[test]
    fn outer_rows_know_which_of_them_have_a_match() {
        for (apart, answers) in [(0, (30, 10)), (1, (30, 17))] {
            let params = [
                ("rows", 40),
                ("values", 10),
                ("matches", 60),
                ("apart", apart),
            ];
            let (expect, lines) = answered(super::outer, &params);
            let of = |p: &str| {
                let p = super::ex(p);
                let rows = lines.iter().filter(move |line| line[1] == p);
                rows.map(|[s, _, o]| (s, o)).collect::<Vec<_>>()
            };
            let (asked, values, inner, others) = (of("in"), of("v"), of("p"), of("k"));
            let found = |both: bool| {
                let has = |row: &&(&String, &String)| {
                    let value = values.iter().find(|(s, _)| *s == row.0).map(|(_, o)| *o);
                    inner.iter().any(|(m, o)| {
                        value.is_none_or(|value| value == *o)
                            && (!both || others.iter().any(|(other, _)| other == m))
                    })
                };
                asked.iter().filter(has).count()
            };
            assert_eq!((found(false), asked.len() - found(true)), answers);
            assert_eq!(expect["in_p"], answers.0);
            assert_eq!(expect["not_in_both"], answers.1);
        }
    }

    /// Spec: the answers are those of the three questions read by their definition, where a `C` has a
    /// `p` by the axiom. Each question has a row that fails, and one is answered by the axiom alone.
    #[test]
    fn tiny_questions_have_the_answers_their_data_says() {
        let (expect, lines) = answered(super::tiny, &[("things", 600)]);
        let of = |p: &str| {
            let p = super::ex(p);
            let rows = lines.iter().filter(move |line| line[1] == p);
            rows.map(|[s, _, o]| (s, o)).collect::<Vec<_>>()
        };
        let (stated, names, values) = (of("p"), of("name"), of("v"));
        let has_p = |s: &String| stated.iter().any(|(x, _)| *x == s);
        let class = [super::rdf("type"), super::ex("C")];
        let is_c = |s: &String| {
            lines
                .iter()
                .any(|[x, p, o]| x == s && [p, o] == [&class[0], &class[1]])
        };
        let few: Vec<_> = of("few").into_iter().map(|(s, _)| s).collect();
        let rare = of("label").into_iter().filter(|(_, o)| o.contains("rare"));
        let rare: Vec<_> = rare.map(|(s, _)| s).collect();
        let with_p = |of: &[&String]| of.iter().filter(|s| has_p(s) || is_c(s)).count();
        let alpha = |m: &String| names.iter().any(|(x, o)| *x == m && o.contains("alpha"));
        let outer = of("in");
        let found = outer.iter().filter(|(s, _)| {
            let value = values.iter().find(|(x, _)| x == s).map(|(_, o)| *o);
            let mut inner = stated.iter().filter(|(m, _)| alpha(m));
            inner.any(|(_, o)| value.is_none_or(|value| value == *o))
        });
        let found = found.count();
        assert_eq!((few.len(), with_p(&few)), (7, 6));
        assert_eq!((rare.len(), with_p(&rare)), (3, 2));
        assert_eq!(rare.iter().filter(|s| has_p(s)).count(), 1);
        assert_eq!((outer.len(), found), (20, 15));
        assert_eq!(
            [&expect["few"], &expect["rare"], &expect["found"]],
            [6, 2, 15]
        );
    }

    /// Spec: the texts to search in change no answer to the three questions, and the searches' answers are
    /// those of their definition: every hit alone, with each `few` that has a `p`, with each statement
    /// of `p`; and of the scarce, those with a `p`, both stated. The axioms name nothing that is asked.
    #[test]
    fn more_texts_and_axioms_leave_the_tiny_questions_as_they_are() {
        let (plain, few_lines) = answered(super::tiny, &[("things", 600)]);
        let (expect, lines) = answered(
            super::tiny,
            &[("things", 600), ("scarce", 1), ("axioms", 5)],
        );
        assert!(few_lines.iter().all(|line| lines.contains(line)));
        for same in ["few", "rare", "found", "hits", "beside", "outputs"] {
            assert_eq!(plain[same], expect[same], "{same}");
        }
        let of = |p: &str| {
            let p = super::ex(p);
            let rows = lines.iter().filter(move |line| line[1] == p);
            rows.map(|[s, _, o]| (s, o)).collect::<Vec<_>>()
        };
        let (labels, stated) = (of("label"), of("p"));
        let hits = |word: &str| {
            let found = labels
                .iter()
                .filter(|(_, o)| o.split(['"', ' ']).any(|w| w == word));
            found.map(|(s, _)| *s).collect::<Vec<_>>()
        };
        let has_p = |s: &&&String| stated.iter().any(|(x, _)| x == *s);
        let (rare, scarce) = (hits("rare"), hits("scarce"));
        assert_eq!((rare.len(), scarce.len()), (3, 3));
        assert_eq!(expect["hits"], rare.len());
        assert_eq!(expect["scarce"], scarce.iter().filter(has_p).count());
        assert_eq!(expect["outputs"], rare.len() * stated.len());
        // The one `few` that is no `C` has no `p` (the test above).
        assert_eq!(expect["beside"], rare.len() * (of("few").len() - 1));
        let asked = ["p", "few", "label", "name", "in", "v", "C"].map(super::ex);
        let more = lines
            .iter()
            .filter(|line| !few_lines.contains(line) && line[1] != super::ex("label"));
        let more: Vec<_> = more.collect();
        assert_eq!(more.len(), 30);
        assert!(
            more.iter()
                .all(|line| line.iter().all(|term| !asked.contains(term)))
        );
    }

    /// Spec: with `foreign=N` a small question's data stand in a store as a user has it: N statements more, four
    /// properties with a fifth of them each and many with a hundred. They change no answer: beside the types of
    /// other classes they have no term that the small data has.
    #[test]
    fn foreign_statements_make_the_store_large_and_change_no_answer() {
        let small = [("rows", 20), ("values", 20)];
        let (plain, few) = answered(super::outer, &small);
        let (expect, lines) =
            answered(super::outer, &[&small[..], &[("foreign", 20_000)]].concat());
        assert_eq!(plain, expect);
        assert_eq!(few, lines[..few.len()]);
        let more = &lines[few.len()..];
        assert_eq!(more.len(), 20_000);
        let own: std::collections::BTreeSet<&String> = few.iter().flatten().collect();
        let mut each = std::collections::BTreeMap::<&String, usize>::new();
        for [s, p, o] in more {
            *each.entry(p).or_default() += 1;
            assert!(!own.contains(s) && !own.contains(o), "{s} {p} {o}");
            assert!(*p == super::rdf("type") || !own.contains(p), "{p}");
        }
        let mut sizes: Vec<usize> = each.into_values().collect();
        sizes.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(sizes[..4], [4_000; 4]);
        assert!(
            sizes.len() == 44 && sizes[4..].iter().all(|&n| n == 100),
            "{sizes:?}"
        );
    }

    /// Spec: as many texts with one word in common and as many subjects of four classes as asked for, and a name as long as
    /// asked for.
    #[test]
    fn room_has_what_it_is_asked_for() {
        let (_, all) = answered(super::room, &[("texts", 7), ("rows", 8), ("long", 50)]);
        assert_eq!(all.len(), 1 + 7 + 2 * 8);
        assert_eq!(all[0][0].len(), super::ex("x".repeat(50)).len());
        let of = |p: String| all.iter().filter(move |line| line[1] == p);
        assert!(of(super::rdfs("label")).all(|[_, _, o]| o.starts_with("\"alpha w")));
        assert_eq!(of(super::rdfs("label")).count(), 7);
        let classes: BTreeSet<_> = of(super::ex("in")).map(|line| &line[2]).collect();
        assert_eq!(classes.len(), 4);
        assert_eq!(answered(super::room, &[]).1.len(), 0);
    }

    /// Spec: every thing has a number and a class of the tree, whose top all classes reach; half are in `C`, the others have a `p`,
    /// and none has both.
    #[test]
    fn classed_things_are_in_a_class_or_have_a_property_and_none_has_both() {
        let (_, all) = answered(super::classed, &[("things", 78)]);
        let of = |p: String, o: Option<String>| -> BTreeSet<&str> {
            all.iter()
                .filter(|line| line[1] == p && o.as_ref().is_none_or(|o| line[2] == *o))
                .map(|line| line[0].as_str())
                .collect()
        };
        let things = of(super::ex("id"), None);
        let in_c = of(super::rdf("type"), Some(super::ex("C")));
        let with_p = of(super::ex("p"), None);
        assert_eq!((things.len(), in_c.len(), with_p.len()), (78, 39, 39));
        assert!(in_c.is_disjoint(&with_p));
        let (_, mut reached) = answered(super::classed, &[("things", 78), ("reached", 1)]);
        let domain = [super::ex("p"), super::rdfs("domain"), super::ex("C")];
        assert!(!all.contains(&domain) && reached.contains(&domain));
        reached.retain(|line| *line != domain);
        assert_eq!(reached, all);
        for k in 1..40 {
            let members = of(super::rdf("type"), Some(super::ex(format!("K{k}"))));
            assert_eq!(members.len(), 2);
            let mut class = super::ex(format!("K{k}"));
            while class != super::ex("K1") {
                let above = all
                    .iter()
                    .find(|line| line[0] == class && line[1] == super::rdfs("subClassOf"));
                class.clone_from(&above.expect("a class above")[2]);
            }
        }
    }

    /// Spec: `bare` texts have no `@` but a word that ends in `q`, a digit and `z`, every digit in
    /// turn, and no other text has a `q`; without `bare` all have an address.
    #[test]
    fn labels_have_as_many_texts_without_an_address_as_they_are_asked_for() {
        for (bare, digits) in [(0, 0), (12, 10)] {
            let (expect, lines) = answered(super::labels, &[("rows", 40), ("bare", bare)]);
            let (without, with): (Vec<_>, Vec<_>) = lines
                .iter()
                .map(|[_, _, o]| o)
                .partition(|o| !o.contains('@'));
            assert_eq!(without.len() as u64, bare);
            assert_eq!(
                (&expect["bare"], &expect["with_address"]),
                (&bare.into(), &(40 - bare).into())
            );
            let ends = |o: &&String| {
                let word = o.split(' ').nth(1).expect("a second word").to_owned();
                word[word.len() - 3..].to_owned()
            };
            let ends: BTreeSet<_> = without.iter().map(ends).collect();
            assert_eq!(ends.len(), digits);
            assert!(
                ends.iter()
                    .all(|end| end.starts_with('q') && end.ends_with('z'))
            );
            assert!(!with.iter().any(|o| o.contains('q')));
        }
    }

    /// Spec: the length the texts have once each word is cut at its last `ing` to one character.
    #[test]
    fn labels_know_their_length_without_the_words_in_ing() {
        assert_eq!(super::length_cut("the painting of a building"), 12);
        assert_eq!(super::length_cut("ing kingship outings"), 12);
    }

    /// Spec: a word that ends in `ing`, with something before it, and a small letter after the blank.
    #[test]
    fn labels_know_where_a_word_in_ing_is_followed_by_a_small_one() {
        for text in ["a building of stone", "Anna meeting in Berlin"] {
            assert!(super::ing_then_small(text), "{text}");
        }
        for text in ["the building Berlin", "ing of", "outings of", "a building"] {
            assert!(!super::ing_then_small(text), "{text}");
        }
    }
}

/// `churn links=1`'s counts, against its own files read as a store would apply them.
#[cfg(test)]
mod churn_tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::File;
    use std::io::BufWriter;

    use super::{Expect, Nt, Params, churn};

    fn made(name: &str, params: &[(&str, &str)]) -> (std::io::Result<Expect>, String, String) {
        let path = std::env::temp_dir().join(format!("nrese-{name}-{}.nt", std::process::id()));
        let commits = format!("{}.commits.ru", path.display());
        let owned = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        let params = Params(params.iter().map(owned).collect::<BTreeMap<_, _>>());
        let mut nt = Nt {
            out: BufWriter::new(File::create(&path).expect("a file")),
            count: 0,
            spread: false,
        };
        let expect = churn(&params, &mut nt, &commits);
        drop(nt);
        let read = |p: &str| {
            let text = std::fs::read_to_string(p).unwrap_or_default();
            let _ = std::fs::remove_file(p);
            text
        };
        (expect, read(&path.display().to_string()), read(&commits))
    }

    #[test]
    fn the_members_read_after_adding_and_after_removing_are_what_the_files_leave() {
        let params = [("people", "60"), ("changes", "120"), ("links", "1")];
        let (expect, data, commits) = made("links", &params);
        let expect = expect.expect("generated");
        let member = |line: &str| {
            let (who, club) = line.split_once("memberOf> <http://example.org/fast/")?;
            let who = who.rsplit('<').nth(1)?.to_owned();
            club.starts_with("club7>").then_some(who)
        };
        let mut members: BTreeSet<String> = data.lines().filter_map(member).collect();
        assert!(!members.is_empty(), "the club is never empty");
        // Club 50 is asked for as a term no statement has, which an empty but known club is not.
        assert!(!data.contains("club50") && !commits.contains("club50"));
        let (mut adding, mut removing) = (0, 0);
        for commit in commits.lines() {
            let adds = commit.starts_with("INSERT DATA");
            match (member(commit), adds) {
                (Some(who), true) => assert!(members.insert(who)),
                (Some(who), false) => assert!(members.remove(&who)),
                (None, _) => {}
            }
            *(if adds { &mut adding } else { &mut removing }) += members.len();
        }
        assert_eq!(commits.lines().count(), 240);
        assert_eq!(expect.get("club7_read_after_adding"), Some(&adding.into()));
        assert_eq!(
            expect.get("club7_read_after_removing"),
            Some(&removing.into())
        );
    }

    #[test]
    fn links_with_a_deletion_tail_is_refused_not_miscounted() {
        let params = [("people", "60"), ("changes", "5"), ("links", "1")];
        let tail = [&params[..], &[("existing", "3")]].concat();
        assert!(made("tail", &tail).0.is_err());
    }
}

/// `churn hubs=1`'s groups, counted in the file it writes.
#[cfg(test)]
mod hubs_tests {
    /// Spec: the hubs have 100, 10,000 and 150,000 members and share none, and the students that
    /// the cases' commits add to them are in none. Fewer people than the hubs need are refused.
    #[test]
    fn each_hub_has_its_members_and_the_joining_students_are_in_none() {
        let path = std::env::temp_dir().join(format!("nrese-hubs-{}.nt", std::process::id()));
        let path = path.to_string_lossy().into_owned();
        let written = |people: &str| {
            let args = ["churn", &path, people, "changes=0", "hubs=1"].map(str::to_owned);
            let done = super::main(&args).is_ok();
            let data = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(format!("{path}.commits.ru"));
            done.then_some(data)
        };
        let data = written("people=200000").expect("written");
        let mut members = std::collections::HashSet::new();
        for hub in [100, 10_000, 150_000] {
            let end = format!("memberOf> <{}hub{hub}> .", super::EX);
            let joined = data.lines().filter(|line| line.ends_with(&end));
            let joined: Vec<_> = joined.map(|line| line.split(' ').next()).collect();
            assert_eq!(joined.len(), hub);
            assert!(joined.into_iter().all(|student| members.insert(student)));
        }
        for i in 20_000..20_020 {
            assert!(!members.contains(&Some(super::ex(format!("s{i}")).as_str())));
        }
        assert!(written("people=199999").is_none());
    }
}

/// The shapes `churn` writes for the cases that commit to them.
#[cfg(test)]
mod gate_shapes_tests {
    /// Spec: one active shape is on people of the data in either file. Beside it stand `active` - 1
    /// active ones that check nothing, or `inactive` ones on the same people, switched off. Without
    /// the parameters no such file is written, and the data is the same.
    #[test]
    fn one_shape_checks_people_and_the_others_are_idle_or_switched_off() {
        let path =
            std::env::temp_dir().join(format!("nrese-gate-shapes-{}.nt", std::process::id()));
        let path = path.to_string_lossy().into_owned();
        let written = |more: &[&str]| {
            let args = ["churn", &path, "people=3", "changes=0"];
            let args: Vec<String> = args.iter().chain(more).map(|&a| a.to_owned()).collect();
            super::main(&args).expect("written");
            ["", ".active.ttl", ".inactive.ttl", ".commits.ru"].map(|end| {
                let text = std::fs::read_to_string(format!("{path}{end}")).ok();
                let _ = std::fs::remove_file(format!("{path}{end}"));
                text
            })
        };
        let [plain, none, neither, _] = written(&[]);
        assert_eq!((none, neither), (None, None));
        let [data, active, inactive, _] = written(&["active=4", "inactive=5"]);
        assert_eq!(data, plain);
        let checks = |shapes: Option<String>| {
            let shapes = shapes.expect("the shapes written");
            let shapes = shapes
                .lines()
                .filter(|line| line.contains("a sh:NodeShape"));
            let mut kinds = [0; 3];
            for shape in shapes {
                let on_people = shape.contains("sh:targetClass e:GraduateStudent ");
                let kind = match (on_people, shape.contains("sh:deactivated true")) {
                    (true, false) => 0,
                    (false, false) => 1,
                    (_, true) => 2,
                };
                kinds[kind] += 1;
            }
            kinds
        };
        assert_eq!(checks(active), [1, 3, 0]);
        assert_eq!(checks(inactive), [1, 0, 5]);
    }
}

/// What the path cases rely on in `social ... paths=1`, searched for in the file it writes.
#[cfg(test)]
mod path_ends_tests {
    use std::collections::{HashMap, VecDeque};

    pub const PEOPLE: usize = 5000;

    pub fn written(name: &str, option: &[&str]) -> String {
        let file = std::env::temp_dir().join(format!("nrese-{name}-{}.nt", std::process::id()));
        let mut args = vec!["social".to_owned(), file.to_string_lossy().into_owned()];
        args.push(format!("people={PEOPLE}"));
        args.extend(option.iter().map(|&o| o.to_owned()));
        super::main(&args).expect("written");
        let text = std::fs::read_to_string(&file).expect("the file");
        std::fs::remove_file(&file).expect("removed");
        text
    }

    #[test]
    fn the_far_one_is_found_last_and_the_ones_apart_never() {
        let (plain, data) = (written("plain", &[]), written("path-ends", &["paths=1"]));
        let ex = |local: &str| format!("<{}{local}>", super::EX);
        let (follows, member) = (ex("follows"), ex("in"));
        let (mut followed, mut followers) = (HashMap::<_, Vec<_>>::new(), HashMap::new());
        let mut teams = HashMap::new();
        for line in data.lines() {
            let mut terms = line.splitn(4, ' ');
            let (s, p, o) = (terms.next(), terms.next(), terms.next());
            let (Some(s), Some(p), Some(o)) = (s, p, o) else {
                continue;
            };
            if p == follows {
                followed.entry(s).or_default().push(o);
                *followers.entry(o).or_insert(0) += 1;
            } else if p == member {
                *teams.entry(o).or_insert(0) += 1;
            }
        }
        // The steps to each node from u0, breadth first.
        let start = ex("u0");
        let (mut steps, mut queue) = (HashMap::new(), VecDeque::from([(start.as_str(), 0)]));
        while let Some((node, step)) = queue.pop_front() {
            for &next in followed.get(node).into_iter().flatten() {
                steps.entry(next).or_insert_with(|| {
                    queue.push_back((next, step + 1));
                    step + 1
                });
            }
        }
        let (far, apart) = (ex("far"), ex("apart500"));
        let last = steps.values().max();
        assert_eq!(steps.get(far.as_str()), last, "no one is further");
        let as_far = steps.values().filter(|&step| Some(step) == last).count();
        assert_eq!(as_far, 1, "and no one as far");
        assert_eq!(steps.get(ex("u1").as_str()), Some(&1), "a direct neighbour");
        assert_eq!(steps.get(apart.as_str()), None);
        assert!(followers[apart.as_str()] > 0, "someone does follow it");
        assert!(followed.contains_key(apart.as_str()));
        assert_eq!(steps.len(), PEOPLE + 1, "everyone else is reached");
        for size in [100, 4000, 4500] {
            assert_eq!(teams.get(ex(&format!("team{size}")).as_str()), Some(&size));
        }
        assert!(data.starts_with(&plain), "the data every other case reads");
    }
}

/// What the update cases rely on in `social ... moves=1`, followed update by update.
#[cfg(test)]
mod moves_tests {
    use super::path_ends_tests::{PEOPLE, written};
    use std::collections::{HashMap, HashSet};

    #[test]
    fn every_update_moves_the_whole_group_on_to_a_stage_nobody_held() {
        let file = std::env::temp_dir().join(format!("nrese-moves-{}.nt", std::process::id()));
        let file = file.to_string_lossy().into_owned();
        let read = |path: &str| {
            let text = std::fs::read_to_string(path).expect("written");
            std::fs::remove_file(path).expect("removed");
            text
        };
        let people = format!("people={PEOPLE}");
        super::main(&["social", &file, &people, "moves=1"].map(str::to_owned)).expect("written");
        let data = read(&file);
        let plain = written("unmoved", &[]);
        assert!(data.starts_with(&plain), "the data every other case reads");
        // How many are at each stage as loaded, by the pattern that finds them.
        let mut holders = HashMap::new();
        for (_, held) in data.lines().filter_map(|line| line.split_once(' ')) {
            let held = held.replace(&format!("<{}", super::EX), "e:");
            let held = held.trim_end_matches(" .").replace('>', "");
            *holders.entry(format!("?p {held}")).or_insert(0) += 1;
        }
        for size in [1, 1000] {
            let updates = read(&format!("{file}.move{size}.ru"));
            let (mut now, mut held) = (None, HashSet::new());
            for update in updates.lines() {
                let parts: Vec<_> = update.split(['{', '}']).map(str::trim).collect();
                let [_, from, "INSERT", to, "WHERE", matched, ""] = parts[..] else {
                    panic!("another shape: {update}");
                };
                assert_eq!(from, matched, "it deletes what it matches");
                match now {
                    None => assert_eq!(holders.get(from), Some(&size), "the whole group"),
                    Some(now) => assert_eq!(from, now, "where the update before left them"),
                }
                held.insert(from);
                assert!(!held.contains(to), "{to}: back where they were");
                assert!(!holders.contains_key(to), "{to}: others are there");
                now = Some(to);
            }
            assert!(held.len() > 2, "stages between the first and the last");
        }
    }
}
