//! The strict order on object property expressions that OWL 2 DL requires (*OWL 2
//! Structural Specification* §11.2), decided in work near-linear in the role hierarchy.
//!
//! Two readings, both required:
//! - **§11.2 as printed** ([`printed_order`]) orders only property chains of two or more, on the
//!   expressions as written, and forbids a pair against the hierarchy (§11.1). Its pair is
//!   reported where it fails, as before.
//! - **SROIQ** ([`sroiq_order`], Horrocks, Kutz and Sattler 2006, Def. 2 with footnote 2, the
//!   reading OWL API and HermiT apply). Read as printed, single inclusions can close a cycle
//!   SROIQ forbids (P ⊑ A, Q ⊑ B, C∘B ⊑ P, A∘C ⊑ Q: A ⊒ C∘A∘C, whose language is not regular),
//!   and so can equivalences and inverse uppers. SROIQ reads every inclusion, on role classes
//!   (a cycle of inclusions is one role) and with a role name on the right (`w ⊑ R⁻` as
//!   `Inv(w) ⊑ R`). Where it fails and the printed reading doesn't, a property below itself is
//!   reported.
//!
//! The rest of this note is the printed reading. Each chain axiom requires its pairs
//! `lower < upper` (the scan below). The order exists
//! exactly where the least relation C that holds them and is closed under transitivity and
//! under "`(a, b)` with `b` named gives `(INV(a), b)`" is irreflexive and runs against no
//! inclusion: no `(a, b)` in C with `b →* a` in the hierarchy (§11.1). Conditions on the
//! order only forbid pairs, so the least relation decides.
//!
//! C is read off a graph of two layers over the property expressions. Layer one stands
//! for "an inverse was taken; a named upper must follow". A required pair `x < y` is an
//! edge from `x` to `y` within layer zero, and from `x` in layer one to `y` in layer zero
//! where `y` is named, else in layer one; every expression `x` has an edge to `INV(x)` in
//! layer one from both layers. `(u, v)` is in C exactly where a walk leads from `u` to `v`
//! in layer zero over at least one required pair.
//!
//! - **Irreflexive:** no strongly connected component that holds a node of layer zero holds
//!   a required pair's edge.
//! - **Against the hierarchy:** with the hierarchy's edges added in layer zero, a pair `(a,
//!   b)` in C with `b →* a` closes a cycle, so it lies in one component holding both a
//!   required pair's edge and an inclusion's. Only the uppers in such components are walked,
//!   each within its component, in the order of the uppers and the walk the reported pair
//!   has always come from: the walk never leaves a component and comes back, so its order
//!   within the component is unchanged, and so is the first pair it finds.
//!
//! Where the order is reflexive, the pair reported is `(x, x)` for the first upper `x` of
//! the required pairs, in the order of the axioms that require them, whose node in layer
//! zero lies in such a component: a closed walk from it over a required pair's edge puts
//! `(x, x)` in C. A chain of more than two whose first and last elements are its upper
//! requires that upper below itself, one required pair among the others.
//!
//! The work is linear in the axioms, but for the test against the hierarchy: each upper in a
//! component holding both a required pair's edge and an inclusion's walks that component, so
//! that part is O(Σ uₛ·eₛ) over such components (uₛ uppers, eₛ edges), polled. Sorting the k
//! uppers walked takes Θ(k log k) besides.

use std::collections::HashMap;

use nrese_exec::Stop;

use crate::mapping::ReadView;
use crate::model::{Axiom, Characteristic, ObjProp};
use crate::poll::Poll;

/// The first impossible pair in the order OWL 2 DL requires, with its work counted on `poll`;
/// `Err` where `poll` stopped it. The order of §11.2 as printed first: its pair where it
/// can't exist ([`printed_order`]). Where it can, SROIQ's ([`sroiq_order`]): a property below
/// itself. Where no chain of two or more leads into a property other than top, both exist
/// (inclusions alone close no cycle outside one role), and nothing more is read.
pub(super) fn impossible_role_order(
    ontology: &ReadView,
    poll: &mut Poll<'_>,
) -> Result<Option<(ObjProp, ObjProp)>, Stop> {
    let (required, chains) = required_pairs(ontology, poll)?;
    if !chains {
        return Ok(None);
    }
    let hierarchy = hierarchy(ontology, poll)?;
    if !required.is_empty()
        && let Some(pair) = printed_order(&required, &hierarchy, poll)?
    {
        return Ok(Some(pair));
    }
    sroiq_order(ontology, &hierarchy, poll)
}

/// The first impossible pair in the least strict order §11.2 as printed requires, its
/// required pairs the chains' (`required`, not empty).
fn printed_order(
    required: &[(ObjProp, ObjProp)],
    hierarchy: &HashMap<ObjProp, Vec<ObjProp>>,
    poll: &mut Poll<'_>,
) -> Result<Option<(ObjProp, ObjProp)>, Stop> {
    let mut nodes = Nodes::default();
    let mut edges = Vec::new();
    let mut required_edges = Vec::new();
    for &(lower, upper) in required {
        poll.tick(1)?;
        let (l, u) = (nodes.id(lower), nodes.id(upper));
        let rises = if matches!(upper, ObjProp::Named(_)) {
            0
        } else {
            1
        };
        required_edges.push((layer(l, 0), layer(u, 0)));
        required_edges.push((layer(l, 1), layer(u, rises)));
    }
    for (&lower, uppers) in hierarchy {
        nodes.id(lower);
        for &upper in uppers {
            nodes.id(upper);
        }
    }
    edges.extend_from_slice(&required_edges);
    for v in 0..nodes.len() {
        poll.tick(1)?;
        let inverse = layer(v ^ 1, 1);
        edges.push((layer(v, 0), inverse));
        edges.push((layer(v, 1), inverse));
    }
    let n = 2 * nodes.len() as usize;

    // The components' pass is linear in the axioms and not polled inside: its work is
    // counted on the poll before it runs.
    poll.tick(n + edges.len())?;
    let order = nrese_exec::graph::components(n, &edges);
    let mut reflexive = internal(&order.component, order.len(), &required_edges);
    let mut in_layer_zero = vec![false; order.len()];
    for x in (0..n as u32).step_by(2) {
        in_layer_zero[order.component[x as usize] as usize] = true;
    }
    for (c, zero) in in_layer_zero.into_iter().enumerate() {
        reflexive[c] &= zero;
    }
    if reflexive.contains(&true) {
        // A reflexive component holds such an upper: its required pair's edge ends in layer
        // zero, or leads on within the component to one that does (layer one is left only
        // by a required pair's edge into layer zero).
        let x = required
            .iter()
            .map(|&(_, upper)| upper)
            .find(|&upper| reflexive[order.component[layer(nodes.get(upper), 0) as usize] as usize])
            .expect("a reflexive component holds a required pair's upper in layer zero");
        return Ok(Some((x, x)));
    }

    let mut inclusion_edges = Vec::new();
    for (&lower, uppers) in hierarchy {
        for &upper in uppers {
            poll.tick(1)?;
            inclusion_edges.push((layer(nodes.get(lower), 0), layer(nodes.get(upper), 0)));
        }
    }
    edges.extend_from_slice(&inclusion_edges);
    // As above: linear, counted before it runs.
    poll.tick(n + edges.len())?;
    let joint = nrese_exec::graph::components(n, &edges);
    let holds_required = internal(&joint.component, joint.len(), &required_edges);
    let holds_inclusion = internal(&joint.component, joint.len(), &inclusion_edges);
    let mixed = |x: u32| {
        let c = joint.component[x as usize] as usize;
        holds_required[c] && holds_inclusion[c]
    };
    // C's uppers are the required pairs' (a walk ends in layer zero by a required pair's
    // edge), each walked once, in the order of the expressions.
    let mut uppers: Vec<ObjProp> = Vec::new();
    for &(_, upper) in required {
        poll.tick(1)?;
        if mixed(layer(nodes.get(upper), 0)) {
            uppers.push(upper);
        }
    }
    if uppers.is_empty() {
        return Ok(None);
    }
    poll.canonical(&mut uppers)?;

    // The walks below never leave a component: each node's inclusions and reversed required
    // pairs within its own component, in their order, kept once.
    let same = |a: u32, b: u32| joint.component[a as usize] == joint.component[b as usize];
    let mut inclusions: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    for (&lower, above) in hierarchy {
        poll.tick(above.len())?;
        let from = layer(nodes.get(lower), 0);
        let kept: Vec<_> = (above.iter().copied())
            .filter(|&upper| same(from, layer(nodes.get(upper), 0)))
            .collect();
        if !kept.is_empty() {
            inclusions.insert(lower, kept);
        }
    }
    let mut into: Vec<Vec<u32>> = vec![Vec::new(); n];
    for &(a, b) in &required_edges {
        poll.tick(1)?;
        if same(a, b) {
            into[b as usize].push(a);
        }
    }
    for v in 0..nodes.len() {
        poll.tick(1)?;
        let inverse = layer(v ^ 1, 1);
        for from in [layer(v, 0), layer(v, 1)] {
            if same(from, inverse) {
                into[inverse as usize].push(from);
            }
        }
    }
    let mut below = Stamps::new(n);
    let mut reached = Stamps::new(nodes.len() as usize);
    let mut todo = Vec::new();
    for upper in uppers {
        let u = nodes.get(upper);
        below.next();
        reached.next();
        let mut lowers_found = false;
        todo.push(upper);
        while let Some(lower) = todo.pop() {
            poll.tick(1)?;
            let x = nodes.get(lower);
            if !reached.set(x as usize) {
                continue;
            }
            if x != u {
                if !lowers_found {
                    lowers(&into, layer(u, 0), &mut below, poll)?;
                    lowers_found = true;
                }
                if below.has(layer(x, 0) as usize) {
                    return Ok(Some((lower, upper)));
                }
            }
            let next = inclusions.get(&lower).into_iter().flatten();
            for &next in next {
                poll.tick(1)?;
                todo.push(next);
            }
        }
    }
    Ok(None)
}

/// The pairs each chain axiom requires (§11.2 as printed), each once, in the order of the
/// axioms, and whether any chain of two or more leads into a property other than top: none for
/// a chain into the top property or `(r r) ⊑ r`; for a longer chain whose first and last
/// elements are its upper, the upper below itself; for a chain whose first or last element is
/// the upper, the others below it; else every element below it.
fn required_pairs(
    ontology: &ReadView,
    poll: &mut Poll<'_>,
) -> Result<(Vec<(ObjProp, ObjProp)>, bool), Stop> {
    poll.tick(ontology.axioms.len())?;
    let top = ontology.builtin.top_object.map(ObjProp::Named);
    let mut pairs = Vec::new();
    let mut chains = false;
    let mut seen = std::collections::HashSet::new();
    for axiom in &ontology.axioms {
        let Axiom::SubObjectPropertyOf(chain, upper) = axiom else {
            continue;
        };
        if chain.len() < 2 || Some(*upper) == top {
            continue;
        }
        chains = true;
        poll.tick(chain.len())?;
        let last = chain.len() - 1;
        let lowers = match (chain[0] == *upper, chain[last] == *upper) {
            (true, true) if last == 1 => continue,
            (true, true) => std::slice::from_ref(upper),
            (true, false) => &chain[1..],
            (false, true) => &chain[..last],
            (false, false) => chain,
        };
        pairs.extend(
            lowers
                .iter()
                .map(|&lower| (lower, *upper))
                .filter(|&pair| seen.insert(pair)),
        );
    }
    Ok((pairs, chains))
}

/// The order of SROIQ (Horrocks, Kutz and Sattler 2006, Def. 2 with footnote 2), where §11.2 as
/// printed admits one: `Some((r, r))` for a property `r` it would need below itself, else
/// `None`. Read on role classes and role names:
/// - **One role per cycle (footnote 2):** properties in one strongly connected component of
///   `hierarchy` ([`role_classes`]) are one role. Every other expression is a class of its own;
///   the class of `INV(x)` mirrors that of `x`, as the hierarchy holds each inclusion's inverse.
/// - **A role name on the right (Def. 2):** `w ⊑ R⁻` is read `Inv(w) ⊑ R`, `Inv(w)` the
///   reversed chain of inverses; `S ⊑ R⁻` is `S⁻ ⊑ R`.
/// - **Def. 2's forms, on classes:** no pair for `R R ⊑ R`, `S ⊑ R` with S in R's class, or
///   `S ⊑ R` with S in R⁻'s; for `R w ⊑ R` or `w R ⊑ R` the elements of w below R; for `R w
///   R ⊑ R` (no form) R below itself; else every element below R.
/// - **The order:** a strict order with `S ≺ R` iff `Inv(S) ≺ R`. A pair `s ≺ r` is an edge
///   from the class of s and one from the class of `Inv(s)` to the class of r; the order exists
///   exactly where no strongly connected component holds such an edge.
///
/// The pair reported is `(r, r)` for the first upper `r`, in the order of the axioms, whose
/// class lies in such a component. Linear in the axioms, counted on `poll`.
fn sroiq_order(
    ontology: &ReadView,
    hierarchy: &HashMap<ObjProp, Vec<ObjProp>>,
    poll: &mut Poll<'_>,
) -> Result<Option<(ObjProp, ObjProp)>, Stop> {
    let mut classes = role_classes(hierarchy, poll)?;
    let mut next = classes.values().max().map_or(0, |&c| c + 1);
    poll.tick(ontology.axioms.len())?;
    let mut pairs: Vec<(ObjProp, ObjProp)> = Vec::new();
    for axiom in &ontology.axioms {
        let Axiom::SubObjectPropertyOf(chain, upper) = axiom else {
            continue;
        };
        // Into top or its inverse (top too): no order needed.
        if ontology.builtin.top_object == Some(upper.named()) {
            continue;
        }
        poll.tick(chain.len())?;
        let (w, r): (Vec<ObjProp>, ObjProp) = match *upper {
            ObjProp::Named(_) => (chain.clone(), *upper),
            ObjProp::Inverse(_) => (
                chain.iter().rev().map(|p| p.inverse()).collect(),
                upper.inverse(),
            ),
        };
        let rc = class_of(&mut classes, &mut next, r);
        let inverse_rc = class_of(&mut classes, &mut next, r.inverse());
        let wc: Vec<u32> = (w.iter())
            .map(|&p| class_of(&mut classes, &mut next, p))
            .collect();
        let lowers: Vec<ObjProp> = match (w.as_slice(), wc.as_slice()) {
            ([_], [c]) if *c == rc || *c == inverse_rc => Vec::new(),
            (_, [a, b]) if *a == rc && *b == rc => Vec::new(),
            (_, [first, .., last]) if *first == rc && *last == rc => vec![r],
            ([_, rest @ ..], [first, ..]) if *first == rc => rest.to_vec(),
            ([rest @ .., _], [.., last]) if *last == rc => rest.to_vec(),
            (all, _) => all.to_vec(),
        };
        pairs.extend(lowers.into_iter().map(|s| (s, r)));
    }
    if pairs.is_empty() {
        return Ok(None);
    }
    let mut edges = Vec::with_capacity(2 * pairs.len());
    let mut upper_classes = Vec::with_capacity(pairs.len());
    for &(s, r) in &pairs {
        poll.tick(1)?;
        let rc = class_of(&mut classes, &mut next, r);
        edges.push((class_of(&mut classes, &mut next, s), rc));
        edges.push((class_of(&mut classes, &mut next, s.inverse()), rc));
        upper_classes.push(rc);
    }
    let n = next as usize;
    // Linear, counted before it runs.
    poll.tick(n + edges.len())?;
    let order = nrese_exec::graph::components(n, &edges);
    let cyclic = internal(&order.component, order.len(), &edges);
    for (&(_, r), &rc) in pairs.iter().zip(&upper_classes) {
        poll.tick(1)?;
        if cyclic[order.component[rc as usize] as usize] {
            return Ok(Some((r, r)));
        }
    }
    Ok(None)
}

/// The class of `p` in `classes`, a new one numbered `next` (then counted on) where it has none.
fn class_of(classes: &mut HashMap<ObjProp, u32>, next: &mut u32, p: ObjProp) -> u32 {
    *classes.entry(p).or_insert_with(|| {
        *next += 1;
        *next - 1
    })
}

/// The hierarchy §11.1's `→` gives, each inclusion with its inverses': single inclusions,
/// equivalences, inverse properties, symmetric properties.
fn hierarchy(
    ontology: &ReadView,
    poll: &mut Poll<'_>,
) -> Result<HashMap<ObjProp, Vec<ObjProp>>, Stop> {
    poll.tick(ontology.axioms.len())?;
    let mut hierarchy: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    let mut include = |lower: ObjProp, upper: ObjProp| {
        for (a, b) in [(lower, upper), (lower.inverse(), upper.inverse())] {
            hierarchy.entry(a).or_default().push(b);
        }
    };
    for axiom in &ontology.axioms {
        match axiom {
            Axiom::SubObjectPropertyOf(chain, upper) if chain.len() == 1 => {
                poll.tick(1)?;
                include(chain[0], *upper)
            }
            Axiom::EquivalentObjectProperties(ps) => {
                for pair in ps.windows(2) {
                    poll.tick(1)?;
                    include(pair[0], pair[1]);
                    include(pair[1], pair[0]);
                }
            }
            Axiom::InverseObjectProperties(a, b) => {
                poll.tick(1)?;
                include(*a, b.inverse());
                include(b.inverse(), *a);
            }
            Axiom::ObjectCharacteristic(Characteristic::Symmetric, p) => {
                poll.tick(1)?;
                include(*p, p.inverse())
            }
            _ => {}
        }
    }
    Ok(hierarchy)
}

/// Each property expression of `hierarchy`, lower or upper, with its class: the strongly
/// connected component of the hierarchy it lies in. Two expressions share a class exactly
/// where each reaches the other by inclusions (equivalent properties, inverse properties, a
/// symmetric property and its inverse). Linear in the hierarchy, counted on `poll`.
fn role_classes(
    hierarchy: &HashMap<ObjProp, Vec<ObjProp>>,
    poll: &mut Poll<'_>,
) -> Result<HashMap<ObjProp, u32>, Stop> {
    let mut ids: HashMap<ObjProp, u32> = HashMap::new();
    let mut edges = Vec::new();
    for (&lower, uppers) in hierarchy {
        poll.tick(1 + uppers.len())?;
        let next = ids.len() as u32;
        let l = *ids.entry(lower).or_insert(next);
        for &upper in uppers {
            let next = ids.len() as u32;
            edges.push((l, *ids.entry(upper).or_insert(next)));
        }
    }
    // As in `impossible_role_order`: linear, counted before it runs.
    poll.tick(ids.len() + edges.len())?;
    let classes = nrese_exec::graph::components(ids.len(), &edges);
    Ok(ids
        .into_iter()
        .map(|(p, id)| (p, classes.component[id as usize]))
        .collect())
}

/// Marks in `below` every node that reaches `to`, a node of layer zero, by a walk of at least
/// one edge over `into`. Such a walk ends on a required pair's edge, as every inverse's edge
/// ends in layer one, so a node `x` of layer zero is marked exactly where `(x, to)` is in C.
fn lowers(into: &[Vec<u32>], to: u32, below: &mut Stamps, poll: &mut Poll<'_>) -> Result<(), Stop> {
    let mut todo = vec![to];
    while let Some(y) = todo.pop() {
        for &x in &into[y as usize] {
            poll.tick(1)?;
            if below.set(x as usize) {
                todo.push(x);
            }
        }
    }
    Ok(())
}

/// The node of `v` in `layer`.
fn layer(v: u32, layer: u32) -> u32 {
    2 * v + layer
}

/// Per component, whether one of `edges` lies within it.
fn internal(component: &[u32], components: usize, edges: &[(u32, u32)]) -> Vec<bool> {
    let mut holds = vec![false; components];
    for &(a, b) in edges {
        let c = component[a as usize];
        if c == component[b as usize] {
            holds[c as usize] = true;
        }
    }
    holds
}

/// The property expressions, each beside its inverse: `id ^ 1` is the inverse's id.
#[derive(Default)]
struct Nodes {
    ids: HashMap<ObjProp, u32>,
    props: Vec<ObjProp>,
}

impl Nodes {
    fn id(&mut self, p: ObjProp) -> u32 {
        if let Some(&id) = self.ids.get(&p) {
            return id;
        }
        let id = self.props.len() as u32;
        let (first, second) = match p {
            ObjProp::Named(_) => (p, p.inverse()),
            ObjProp::Inverse(_) => (p.inverse(), p),
        };
        for (at, q) in [(id, first), (id + 1, second)] {
            self.ids.insert(q, at);
            self.props.push(q);
        }
        self.ids[&p]
    }

    fn get(&self, p: ObjProp) -> u32 {
        self.ids[&p]
    }

    fn len(&self) -> u32 {
        self.props.len() as u32
    }
}

/// A set of indices cleared in constant time: those stamped with the current round.
struct Stamps {
    round: u32,
    stamps: Vec<u32>,
}

impl Stamps {
    fn new(len: usize) -> Self {
        Self {
            round: 0,
            stamps: vec![0; len],
        }
    }

    /// Empties the set.
    fn next(&mut self) {
        self.round += 1;
    }

    /// Adds `i`: false where it was in already.
    fn set(&mut self, i: usize) -> bool {
        let fresh = self.stamps[i] != self.round;
        self.stamps[i] = self.round;
        fresh
    }

    fn has(&self, i: usize) -> bool {
        self.stamps[i] == self.round
    }
}
