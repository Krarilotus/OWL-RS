/// A xorshift generator: `next(n)` is in `0..n`.
pub(crate) fn rng(seed: u64) -> impl FnMut(usize) -> usize {
    // Varied by `NRESE_FUZZ_SEED` (a number) for bug hunts over many seeds.
    let fuzz: u64 = std::env::var("NRESE_FUZZ_SEED")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut state = (seed ^ fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15)).max(1);
    move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    }
}

/// A random small ontology (one triple per line) over a vocabulary that exercises every
/// rule table: hierarchies, property axioms and characteristics, restrictions,
/// cardinalities, equality, lists and the consistency rules.
pub(crate) fn random_ontology(next: &mut dyn FnMut(usize) -> usize) -> Vec<String> {
    ontology_with(next, |_, _, _| {})
}

/// [`random_ontology`], telling `witness` each choice between constructors. Every such choice
/// goes through `choose`: one drawn with a plain `next` is invisible to the family check.
pub(crate) fn ontology_with(
    next: &mut dyn FnMut(usize) -> usize,
    mut witness: impl FnMut(&'static str, usize, usize),
) -> Vec<String> {
    let mut choose = |next: &mut dyn FnMut(usize) -> usize, name, size| {
        let choice = next(size);
        witness(name, size, choice);
        choice
    };
    const CLASS_AXIOMS: [&str; 5] = [
        "rdfs:subClassOf",
        "owl:equivalentClass",
        "owl:disjointWith",
        "owl:complementOf",
        "rdfs:subClassOf",
    ];
    const PROPERTY_AXIOMS: [&str; 5] = [
        "rdfs:subPropertyOf",
        "owl:equivalentProperty",
        "owl:inverseOf",
        "owl:propertyDisjointWith",
        "rdfs:subPropertyOf",
    ];
    const CHARACTERISTICS: [&str; 7] = [
        "owl:TransitiveProperty",
        "owl:SymmetricProperty",
        "owl:FunctionalProperty",
        "owl:InverseFunctionalProperty",
        "owl:IrreflexiveProperty",
        "owl:AsymmetricProperty",
        "owl:ObjectProperty",
    ];
    const CARDINALITY: [&str; 2] = [
        "\"1\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger>",
        "\"0\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger>",
    ];
    let class = |n: usize| format!("ex:C{n}");
    let property = |n: usize| format!("ex:p{n}");
    let individual = |n: usize| format!("ex:i{n}");
    let mut lines: Vec<String> = Vec::new();
    let list = |lines: &mut Vec<String>, name: &str, members: [String; 2]| {
        let [a, b] = members;
        lines.push(format!("_:{name}a rdf:first {a}"));
        lines.push(format!("_:{name}a rdf:rest _:{name}b"));
        lines.push(format!("_:{name}b rdf:first {b}"));
        lines.push(format!("_:{name}b rdf:rest rdf:nil"));
        format!("_:{name}a")
    };
    for n in 0..(10 + next(30)) {
        let line = match choose(next, "statement", 12) {
            0 | 1 => format!(
                "{} {} {}",
                class(next(5)),
                CLASS_AXIOMS[choose(next, "class axiom", CLASS_AXIOMS.len())],
                class(next(5))
            ),
            2 => format!(
                "{} {} {}",
                property(next(4)),
                PROPERTY_AXIOMS[choose(next, "property axiom", PROPERTY_AXIOMS.len())],
                property(next(4))
            ),
            3 => {
                let axiom = ["rdfs:domain", "rdfs:range"][choose(next, "domain or range", 2)];
                format!("{} {axiom} {}", property(next(4)), class(next(5)))
            }
            4 => format!(
                "{} rdf:type {}",
                property(next(4)),
                CHARACTERISTICS[choose(next, "characteristic", CHARACTERISTICS.len())]
            ),
            5 | 6 => format!("{} rdf:type {}", individual(next(6)), class(next(5))),
            7 => {
                // A restriction: onProperty plus a filler.
                let c = class(next(5));
                lines.push(format!("{c} owl:onProperty {}", property(next(4))));
                match choose(next, "restriction", CARDINALITY.len() + 3) {
                    0 => format!("{c} owl:someValuesFrom {}", class(next(5))),
                    1 => format!("{c} owl:allValuesFrom {}", class(next(5))),
                    2 => format!("{c} owl:hasValue {}", individual(next(6))),
                    n => format!("{c} owl:maxCardinality {}", CARDINALITY[n - 3]),
                }
            }
            8 => {
                let relation = ["owl:sameAs", "owl:differentFrom", "rdf:type"]
                    [choose(next, "equality or bottom", 3)];
                if relation == "rdf:type" {
                    format!("{} rdf:type owl:Nothing", class(next(5)))
                } else {
                    format!("{} {relation} {}", individual(next(6)), individual(next(6)))
                }
            }
            9 => {
                let name = format!("l{n}");
                match choose(next, "list axiom", 4) {
                    0 => {
                        let head = list(&mut lines, &name, [class(next(5)), class(next(5))]);
                        format!("{} owl:intersectionOf {head}", class(next(5)))
                    }
                    1 => {
                        let head = list(&mut lines, &name, [class(next(5)), class(next(5))]);
                        format!("{} owl:unionOf {head}", class(next(5)))
                    }
                    2 => {
                        let members = [property(next(4)), property(next(4))];
                        let head = list(&mut lines, &name, members);
                        format!("{} owl:propertyChainAxiom {head}", property(next(4)))
                    }
                    _ => {
                        let head = list(&mut lines, &name, [property(next(4)), property(next(4))]);
                        format!("{} owl:hasKey {head}", class(next(5)))
                    }
                }
            }
            _ => format!(
                "{} {} {}",
                individual(next(6)),
                property(next(4)),
                individual(next(6))
            ),
        };
        lines.push(line);
    }
    lines
}

/// Which graphs a dataset's schema stands in ([`random_dataset`]).
#[allow(dead_code, reason = "each crate that includes this file uses its part")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SchemaIn {
    /// The default graph, all of it; only statements about individuals stand elsewhere.
    DefaultGraph,
    /// Any graph, each statement of its own, a list's cells apart.
    AnyGraph,
}

/// A statement as [`random_ontology`] writes it, and its graph: `ex:g1`, `ex:g2` or the default.
#[allow(dead_code, reason = "each crate that includes this file uses its part")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Placed {
    pub graph: Option<&'static str>,
    pub statement: String,
}

impl std::fmt::Display for Placed {
    /// TriG, given the prefixes; blank nodes of one document are the same in every graph.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.graph {
            Some(graph) => write!(f, "{graph} {{ {} }}", self.statement),
            None => write!(f, "{} .", self.statement),
        }
    }
}

/// A [`random_ontology`] with [`equivalence_cycles`] among its statements, each statement in the
/// default graph, in one of two named ones, or in two graphs at once.
#[allow(dead_code, reason = "each crate that includes this file uses its part")]
pub(crate) fn random_dataset(
    next: &mut dyn FnMut(usize) -> usize,
    schema: SchemaIn,
) -> Vec<Placed> {
    let mut statements = random_ontology(next);
    for statement in equivalence_cycles(next) {
        statements.insert(next(statements.len() + 1), statement);
    }
    let mut placed = Vec::new();
    for statement in statements {
        let data = statement.starts_with("ex:i");
        let graphs: &[Option<&'static str>] = match data || schema == SchemaIn::AnyGraph {
            false => &[None],
            true => match next(6) {
                0 | 1 => &[None],
                2 => &[Some("ex:g1")],
                3 => &[Some("ex:g2")],
                4 => &[Some("ex:g1"), Some("ex:g2")],
                _ => &[None, Some("ex:g1")],
            },
        };
        placed.extend(graphs.iter().map(|&graph| Placed {
            graph,
            statement: statement.clone(),
        }));
    }
    placed
}

/// One or two cycles that make two or three of [`random_ontology`]'s classes, or of its
/// properties, equivalent: each stated equivalent to the next, or included in the next and the
/// last in the first.
#[allow(dead_code, reason = "each crate that includes this file uses its part")]
pub(crate) fn equivalence_cycles(next: &mut dyn FnMut(usize) -> usize) -> Vec<String> {
    let mut statements = Vec::new();
    for _ in 0..1 + next(2) {
        let (name, count, axioms) = [
            ("C", 5, ["owl:equivalentClass", "rdfs:subClassOf"]),
            ("p", 4, ["owl:equivalentProperty", "rdfs:subPropertyOf"]),
        ][next(2)];
        let mut names: Vec<String> = (0..count).map(|n| format!("ex:{name}{n}")).collect();
        let members: Vec<String> = (0..2 + next(2))
            .map(|_| names.swap_remove(next(names.len())))
            .collect();
        let inclusions = next(2);
        // Inclusions need the one that closes the cycle; equivalences are symmetric without it.
        let open = usize::from(inclusions == 0 && next(2) == 0);
        for n in 0..members.len() - open {
            let (one, other) = (&members[n], &members[(n + 1) % members.len()]);
            statements.push(format!("{one} {} {other}", axioms[inclusions]));
        }
    }
    statements
}

/// `names`, each once, in an order drawn from `seed`: to be interned before the first statement, so
/// that ids don't follow the order in which the statements name their terms. A name's place depends
/// on the seed and the name alone, so fewer names keep their order.
#[allow(dead_code, reason = "each crate that includes this file uses its part")]
pub(crate) fn drawn_order<T: ToString>(names: impl IntoIterator<Item = T>, seed: u64) -> Vec<T> {
    let mut placed = std::collections::BTreeMap::new();
    for name in names {
        let text = name.to_string();
        let mut key = text
            .bytes()
            .fold(seed ^ 0xcbf2_9ce4_8422_2325, |key, byte| {
                (key ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            });
        // Names that differ in their last letter alone would stand together otherwise.
        key = (key ^ (key >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        key ^= key >> 29;
        placed.entry((key, text)).or_insert(name);
    }
    placed.into_values().collect()
}
