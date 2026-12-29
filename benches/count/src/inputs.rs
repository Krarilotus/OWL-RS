//! The cases' data, as N-Triples lines: the same for the same parameters, on every host.

const NS: &str = "urn:count:";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";

pub fn iri(local: impl std::fmt::Display) -> String {
    format!("<{NS}{local}>")
}

pub fn class(n: usize) -> String {
    iri(format!("C{n}"))
}

fn rdf(local: &str) -> String {
    format!("<{RDF}{local}>")
}

fn owl(local: &str) -> String {
    format!("<{OWL}{local}>")
}

fn triple(s: &str, p: &str, o: &str) -> String {
    format!("{s} {p} {o} .")
}

fn typed(s: &str, class: &str) -> String {
    triple(s, &rdf("type"), class)
}

fn below(sub: &str, sup: &str) -> String {
    triple(sub, &format!("<{RDFS}subClassOf>"), sup)
}

/// `classes` classes, each below the next, and `members` members of the lowest.
pub fn chain(classes: usize, members: usize) -> Vec<String> {
    (1..classes)
        .map(|c| below(&class(c - 1), &class(c)))
        .chain((0..members).map(|m| typed(&iri(format!("x{m}")), &class(0))))
        .collect()
}

pub fn node(n: usize) -> String {
    iri(format!("n{n}"))
}

/// A ring where each node knows the next two, and every third node is known by the second after it,
/// which closes a triangle.
pub fn ring(nodes: usize) -> Vec<String> {
    let knows = |a: usize, b: usize| triple(&node(a), &iri("knows"), &node(b % nodes));
    (0..nodes)
        .flat_map(|a| [knows(a, a + 1), knows(a, a + 2)])
        .chain((0..nodes).step_by(3).map(|a| knows(a + 2, a)))
        .collect()
}

/// The ring's triangles, for seven nodes or more, a multiple of three: a, a + 1, a + 2 from every
/// third node a, each from its three corners. No other three steps of +1, +2 and -2 come back to
/// their start.
pub fn triangles(nodes: usize) -> Vec<Vec<usize>> {
    (0..nodes)
        .step_by(3)
        .flat_map(|a| [[a, a + 1, a + 2], [a + 1, a + 2, a], [a + 2, a, a + 1]])
        .map(Vec::from)
        .collect()
}

/// The ring's paths of two steps, for as many nodes. Of each three nodes in a row the first is known
/// by three and knows two, the second by two and two, the third by two and three: 6 + 4 + 6 paths.
pub fn two_steps(nodes: usize) -> Vec<Vec<usize>> {
    let mut rows = Vec::new();
    for b in 0..nodes {
        let (mut from, mut to) = (vec![b + nodes - 1, b + nodes - 2], vec![b + 1, b + 2]);
        match b % 3 {
            0 => from.push(b + 2),
            1 => {}
            _ => to.push(b - 2),
        }
        for a in from {
            rows.extend(to.iter().map(|c| vec![a % nodes, b, c % nodes]));
        }
    }
    rows
}

/// SplitMix64, the perf lab's generator, from its seed 1.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

/// `_:id a owl:Restriction` on `property`, with `more`.
fn restriction(id: &str, property: &str, more: &[(&str, &str)]) -> Vec<String> {
    let node = format!("_:{id}");
    let mut out = vec![
        typed(&node, &owl("Restriction")),
        triple(&node, &owl("onProperty"), property),
    ];
    out.extend(more.iter().map(|(p, o)| triple(&node, &owl(p), o)));
    out
}

/// The perf lab's `horn` ontology (`perf_lab generate horn classes=N`) under names of our own: a
/// random tree of classes, some with an existential, some with a universal over the inverse.
pub fn horn(classes: usize) -> Vec<String> {
    let (r, inverse) = (iri("r"), iri("rInv"));
    let mut rng = Rng(1);
    let mut out = vec![
        typed(&r, &owl("ObjectProperty")),
        typed(&inverse, &owl("ObjectProperty")),
        triple(&inverse, &owl("inverseOf"), &r),
    ];
    for i in 0..classes {
        out.push(typed(&class(i), &owl("Class")));
        if i == 0 {
            continue;
        }
        out.push(below(&class(i), &class(rng.below(i))));
        let (id, property, filler) = match rng.below(10) {
            0..=2 => (format!("s{i}"), &r, "someValuesFrom"),
            3..=4 => (format!("u{i}"), &inverse, "allValuesFrom"),
            _ => continue,
        };
        let target = class(rng.below(classes));
        out.extend(restriction(&id, property, &[(filler, &target)]));
        out.push(below(&class(i), &format!("_:{id}")));
    }
    out
}

/// The perf lab's `dl-number` ontology: each of `individuals` has at least `n` successors in B, the
/// union of the disjoint B1 and B2, and at most half as many in each.
pub fn numbers(n: usize, individuals: usize) -> Vec<String> {
    let [r, a, b, b1, b2] = ["R", "A", "B", "B1", "B2"].map(iri);
    let count =
        |k: usize| format!("\"{k}\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger>");
    let (least, most) = (count(n), count(n / 2));
    let mut out = vec![
        typed(&r, &owl("ObjectProperty")),
        triple(&b, &owl("unionOf"), "_:u0"),
        triple("_:u0", &rdf("first"), &b1),
        triple("_:u0", &rdf("rest"), "_:u1"),
        triple("_:u1", &rdf("first"), &b2),
        triple("_:u1", &rdf("rest"), &rdf("nil")),
        triple(&b1, &owl("disjointWith"), &b2),
    ];
    for (id, limit, k, on) in [
        ("least", "minQualifiedCardinality", &least, &b),
        ("most1", "maxQualifiedCardinality", &most, &b1),
        ("most2", "maxQualifiedCardinality", &most, &b2),
    ] {
        out.extend(restriction(id, &r, &[(limit, k), ("onClass", on)]));
        out.push(below(&a, &format!("_:{id}")));
    }
    out.extend((0..individuals).map(|i| typed(&iri(format!("x{i}")), &a)));
    out
}

/// `individuals` of one class, which is a part of the union of two disjoint ones, each with `values` texts of
/// its own under as many data properties.
pub fn values(individuals: usize, values: usize) -> Vec<String> {
    let [b, b1, b2] = ["B", "B1", "B2"].map(iri);
    let property = |k: usize| iri(format!("v{k}"));
    let mut out = vec![
        triple(&b, &owl("unionOf"), "_:u0"),
        triple("_:u0", &rdf("first"), &b1),
        triple("_:u0", &rdf("rest"), "_:u1"),
        triple("_:u1", &rdf("first"), &b2),
        triple("_:u1", &rdf("rest"), &rdf("nil")),
        triple(&b1, &owl("disjointWith"), &b2),
    ];
    for k in 0..values {
        out.push(typed(&property(k), &owl("DatatypeProperty")));
        let text = "<http://www.w3.org/2001/XMLSchema#string>";
        out.push(triple(&property(k), &format!("<{RDFS}range>"), text));
    }
    for i in 0..individuals {
        let x = iri(format!("x{i}"));
        out.push(typed(&x, &b1));
        out.extend((0..values).map(|k| triple(&x, &property(k), &format!("\"value {k} of {i}\""))));
    }
    out
}
