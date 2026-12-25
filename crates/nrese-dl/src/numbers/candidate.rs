//! Layer 3 of the number module (docs/design/owl2-dl.md#number-reasoning-layers): a
//! compressed model built from the counts, **untrusted**. One proxy per counted class
//! stands for its elements (a multiplicity, the classes they are in, the individual where
//! the class is a singleton); one block per property stands for its edges between two
//! proxies, as a biregular relation (every element of `from` has `out_degree` edges into
//! `to`, every element of `to` has `in_degree` from `from`).
//!
//! The construction is a heuristic: it may build a candidate that isn't a model, and it
//! declines (`None`) where it can't build one. Neither means anything about the ontology:
//! only layer 4's validator may turn a candidate into "consistent", and a construction that
//! fails falls back to the search, never to "inconsistent".

use std::collections::BTreeSet;

use hashbrown::{HashMap, HashSet};
use nrese_exec::Stop;
use nrese_owl::{Poll, Term};

use super::Ticks;
use super::closure::Counts;
use super::edges::Edges;
use super::problem::{Dir, Expr, NumberProblem};

/// Elements that agree on every class and every block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    /// The named classes they are in, sorted.
    pub classes: Vec<Term>,
    /// The individual, where the proxy is a singleton class's one element.
    pub individual: Option<Term>,
    pub multiplicity: u64,
}

/// The edges of `property` (as written, not inverted) from `from` to `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub property: Term,
    pub from: usize,
    pub to: usize,
    pub out_degree: u64,
    pub in_degree: u64,
}

/// A compressed interpretation, not yet checked against anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedModelCandidate {
    pub proxies: Vec<Proxy>,
    pub blocks: Vec<Block>,
}

impl CompressedModelCandidate {
    /// The elements it stands for.
    pub fn elements(&self) -> u64 {
        self.proxies.iter().map(|p| p.multiplicity).sum()
    }
}

/// A candidate for `p`'s counts, if one can be built.
pub fn construct(p: &NumberProblem, counts: &Counts) -> Option<CompressedModelCandidate> {
    construct_within(p, counts, &mut Poll::unstopped()).expect("never stops")
}

/// [`construct`], each inclusion, assertion, count, proxy, domain and block a unit of
/// `poll`'s, and in the labels' fixpoint each inclusion's proxy: a stop is the `Err`.
pub fn construct_within(
    p: &NumberProblem,
    counts: &Counts,
    poll: &mut Poll<'_>,
) -> Result<Option<CompressedModelCandidate>, Stop> {
    let mut ticks = Ticks::new(poll);
    let candidate = built(p, counts, &mut ticks);
    ticks.end(candidate)
}

/// [`construct_within`]'s work, counted by `ticks`: a stop ends it with `None`.
fn built(
    p: &NumberProblem,
    counts: &Counts,
    ticks: &mut Ticks<'_, '_>,
) -> Option<CompressedModelCandidate> {
    if !p.complete() {
        return None;
    }
    // Singleton classes and their individuals.
    let mut singleton: HashMap<Term, Term> = HashMap::new();
    let mut singles: HashSet<Term> = HashSet::new();
    for i in &p.inclusions {
        ticks.tick(1)?;
        if let (Expr::Class(c), Expr::Nominal(a)) = (i.sub, i.sup) {
            singleton.insert(c, a);
        }
    }
    for &a in singleton.values() {
        ticks.tick(1)?;
        singles.insert(a);
    }
    // Every asserted individual must be a singleton class's: an individual of its own
    // would need its own proxy, and its successors.
    for &(_, a, _) in &p.assertions {
        ticks.tick(1)?;
        if !singles.contains(&a) {
            return None;
        }
    }
    let mut proxies: Vec<Proxy> = Vec::new();
    let mut labels = Vec::new();
    let mut of_class: HashMap<Term, usize> = HashMap::new();
    let mut sized: Vec<(Term, u64)> = Vec::new();
    for (u, &v) in &counts.values {
        ticks.tick(1)?;
        if let super::closure::Unknown::Size(c) = u
            && v > 0
        {
            sized.push((*c, v));
        }
    }
    ticks.sort(&mut sized)?;
    for (c, v) in sized {
        ticks.tick(1)?;
        of_class.insert(c, proxies.len());
        labels.push(BTreeSet::from([c]));
        proxies.push(Proxy {
            classes: Vec::new(),
            individual: singleton.get(&c).copied().filter(|_| v == 1),
            multiplicity: v,
        });
    }
    // One block per property with known edges, domain and range.
    let mut domain: HashMap<Dir, Term> = HashMap::new();
    for &(d, c, _) in &p.domains {
        ticks.tick(1)?;
        domain.extend(c.map(|c| (d, c)));
    }
    let mut blocks = Vec::new();
    let mut index = Edges::default();
    let mut properties: Vec<(Term, u64)> = Vec::new();
    for (u, &v) in &counts.values {
        ticks.tick(1)?;
        if let super::closure::Unknown::Edges(t) = u
            && v > 0
        {
            properties.push((*t, v));
        }
    }
    ticks.sort(&mut properties)?;
    for (t, edges) in properties {
        ticks.tick(1)?;
        let (Some(from), Some(to)) = (domain.get(&(t, false)), domain.get(&(t, true))) else {
            return None;
        };
        let (&from, &to) = (of_class.get(from)?, of_class.get(to)?);
        let (fm, tm) = (proxies[from].multiplicity, proxies[to].multiplicity);
        if edges % fm != 0 || edges % tm != 0 {
            return None;
        }
        let block = Block {
            property: t,
            from,
            to,
            out_degree: edges / fm,
            in_degree: edges / tm,
        };
        index.add(block);
        blocks.push(block);
    }
    // Labels: a class wherever an inclusion's left side holds, to a fixpoint.
    loop {
        let mut changed = false;
        for i in &p.inclusions {
            ticks.tick(1)?;
            let Expr::Class(d) = i.sup else {
                continue;
            };
            for x in 0..proxies.len() {
                ticks.tick(1)?;
                if !labels[x].contains(&d) && holds(&proxies, &labels, &index, x, i.sub) {
                    changed |= labels[x].insert(d);
                }
            }
        }
        if !changed {
            break;
        }
    }
    for (p, classes) in proxies.iter_mut().zip(labels) {
        for class in classes {
            ticks.tick(1)?;
            p.classes.push(class);
        }
    }
    Some(CompressedModelCandidate { proxies, blocks })
}

/// Whether `e` holds of `x`'s elements, as the construction reads it.
fn holds(proxies: &[Proxy], labels: &[BTreeSet<Term>], edges: &Edges, x: usize, e: Expr) -> bool {
    let proxy = &proxies[x];
    let degree = |d| edges.neighbours(d, x).map_or(0, |ns| ns.degree);
    match e {
        Expr::Thing => true,
        Expr::Class(a) => labels[x].contains(&a),
        Expr::Nominal(a) => proxy.individual == Some(a) && proxy.multiplicity == 1,
        // Construction emits exactly one block for a property.
        Expr::Some(d, filler) => edges.neighbours(d, x).is_some_and(|ns| {
            ns.targets
                .iter()
                .any(|&(y, n)| n > 0 && filler.is_none_or(|f| labels[y].contains(&f)))
        }),
        Expr::AtLeast(n, d) => degree(d) >= u64::from(n),
        Expr::AtMost(n, d) => degree(d) <= u64::from(n),
        Expr::Exact(n, d) => degree(d) == u64::from(n),
    }
}

#[cfg(test)]
mod tests {
    use super::super::closure::close;
    use super::super::problem::{extract, tests::product};
    use super::*;

    fn candidate(n: u32, m: u32, k: u32) -> CompressedModelCandidate {
        let p = extract(&product(n, m, k));
        let counts = close(&p).expect("closes");
        construct(&p, &counts).expect("a candidate")
    }

    /// DL-906's shape: three proxies (the nominal, `N` × 20, `NM` × 600) and a block per
    /// property with its degrees (`q`: out-degree 1 on `NM`, in-degree 30 on `N`).
    #[test]
    fn the_product_of_906_has_three_proxies() {
        let c = candidate(20, 30, 600);
        let mult: Vec<u64> = c.proxies.iter().map(|p| p.multiplicity).collect();
        assert_eq!(mult, vec![1, 20, 600], "{c:?}");
        assert_eq!(c.proxies[0].individual, Some(100));
        assert_eq!(c.elements(), 621);
        assert_eq!(c.blocks.len(), 3, "{c:?}");
        // q (12) folded with invQ (13): NM (proxy 2) → N (proxy 1).
        let q = c
            .blocks
            .iter()
            .find(|b| b.property == 12)
            .expect("q's block");
        assert_eq!((q.from, q.to, q.out_degree, q.in_degree), (2, 1, 1, 30));
    }

    /// Guard (DL-907): the candidate stands for 60,201 elements and has three proxies; no
    /// element is built.
    #[test]
    fn the_product_of_907_stays_three_proxies() {
        let c = candidate(200, 300, 60_000);
        assert_eq!(c.proxies.len(), 3);
        assert_eq!(c.elements(), 60_201);
    }

    /// An incomplete problem gives no candidate, whatever its counts.
    #[test]
    fn an_incomplete_problem_has_no_candidate() {
        let mut o = product(20, 30, 600);
        o.axioms
            .push(nrese_owl::Axiom::SameIndividual(vec![100, 101]));
        o.sources.push(Vec::new());
        let p = extract(&o);
        let counts = close(&p).expect("closes");
        assert!(construct(&p, &counts).is_none());
    }
}
