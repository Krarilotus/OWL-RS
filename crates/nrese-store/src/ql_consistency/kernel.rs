//! Compile the witness theory and enumerate its violated constraints.

use std::collections::{BTreeMap, BTreeSet};

use nrese_xsd::owl::Value;

use super::datatype::{self, QlDatatype};
use super::kept::Heap;

const TOP_OBJECT: &str = "http://www.w3.org/2002/07/owl#topObjectProperty";
const BOTTOM_OBJECT: &str = "http://www.w3.org/2002/07/owl#bottomObjectProperty";
const BOTTOM_DATA: &str = "http://www.w3.org/2002/07/owl#bottomDataProperty";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Role {
    pub name: String,
    pub inv: bool,
}

impl Role {
    pub fn new(name: &str, inv: bool) -> Role {
        let builtin = name == TOP_OBJECT || name == BOTTOM_OBJECT;
        Role {
            name: name.to_owned(),
            inv: inv && !builtin,
        }
    }
    pub fn inverse(&self) -> Role {
        Role::new(&self.name, !self.inv)
    }
    /// The lossless identity: the full name, and the inverse flag.
    pub fn id(&self) -> String {
        if self.inv {
            format!("inverse({})", id(&self.name))
        } else {
            id(&self.name)
        }
    }
}

/// A name's lossless identity in keys and helper symbols: an IRI as `<iri>`
/// (an IRI holds no `<` or `>`), a blank as `_:label` (no IRI starts `_:`).
pub fn id(n: &str) -> String {
    if n.starts_with("_:") {
        n.to_owned()
    } else {
        format!("<{n}>")
    }
}

/// A basic class expression of the kernel.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Concept {
    Top,
    Bottom,
    Named(String),
    Exists(Role),
    /// A data existential whose range is a sorted intersection of datatypes.
    DataExists(String, Vec<QlDatatype>),
}

impl Concept {
    /// The lossless identity.
    pub fn id(&self) -> String {
        match self {
            Concept::Top => "Thing".into(),
            Concept::Bottom => "Nothing".into(),
            Concept::Named(c) => id(c),
            Concept::Exists(r) => format!("exists({})", r.id()),
            Concept::DataExists(d, g) => format!(
                "data-exists({}, {})",
                id(d),
                g.iter()
                    .map(|t| id(&t.iri()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// A clause of the normalised witness theory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Clause {
    IncludeClass(Concept, Concept),
    DisjointClass(Concept, Concept),
    IncludeObjectProperty(Role, Role),
    IncludeDataProperty(String, String),
    DisjointObjectProperty(Role, Role),
    Asymmetric(Role),
    Irreflexive(Role),
    Reflexive(Role),
    DisjointDataProperty(String, String),
    DataRange(String, Vec<QlDatatype>),
    ClassAssertion(Concept, String),
    ObjectAssertion(String, String, String),
    DataAssertion(String, String, Value),
    Different(String, String),
}

impl Clause {
    pub fn abox(&self) -> bool {
        matches!(
            self,
            Clause::ClassAssertion(..)
                | Clause::ObjectAssertion(..)
                | Clause::DataAssertion(..)
                | Clause::Different(..)
        )
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Compiled {
    pub pi: BTreeMap<Concept, BTreeSet<Concept>>,
    empty: BTreeSet<Concept>,
    pub ni: BTreeSet<(Concept, Concept)>,
    dis: BTreeSet<(Role, Role)>,
    asym: BTreeSet<Role>,
    irr: BTreeSet<Role>,
    pub disd: BTreeSet<(String, String)>,
    pub rng: BTreeMap<String, BTreeSet<Vec<QlDatatype>>>,
    pub roles: BTreeSet<Role>,
    pub up: BTreeMap<Role, BTreeSet<Role>>,
    pub u: BTreeSet<Role>,
    pub diag: BTreeSet<Role>,
    pub upd: BTreeMap<String, BTreeSet<String>>,
    pub bc_data: BTreeSet<(String, Vec<QlDatatype>)>,
    bad: BTreeMap<Role, BTreeSet<String>>,
    pub t0: BTreeSet<Concept>,
}

impl Heap for Compiled {
    fn heap(&self) -> usize {
        self.pi.heap()
            + self.empty.heap()
            + self.ni.heap()
            + self.dis.heap()
            + self.asym.heap()
            + self.irr.heap()
            + self.disd.heap()
            + self.rng.heap()
            + self.roles.heap()
            + self.up.heap()
            + self.u.heap()
            + self.diag.heap()
            + self.upd.heap()
            + self.bc_data.heap()
            + self.bad.heap()
            + self.t0.heap()
    }
}

fn note_object_role(b: &Concept, out: &mut BTreeSet<Role>) {
    if let Concept::Exists(r) = b {
        out.insert(r.clone());
    }
}

/// A walk's stop, read at a unit boundary rather than per element: each element a walk
/// copies spends `1 + its name's KiB` units, and the stop is read once the spent units
/// reach [`nrese_exec::POLL_UNITS`] ([`nrese_owl::Poll`]). The bytes copied between two
/// reads are so bounded whatever the names' lengths, at a length read and an add per element.
pub(super) struct Countdown<'s>(nrese_owl::Poll<'s>);

impl<'s> Countdown<'s> {
    /// A countdown on `stop`, read at once.
    pub(super) fn new(stop: &'s dyn Fn() -> bool) -> crate::StoreResult<Self> {
        nrese_owl::Poll::new(stop)
            .map(Self)
            .map_err(|_| crate::StoreError::MaterialisationCancelled)
    }

    /// One element whose names hold `bytes`: `1 + bytes / 1024` units.
    #[inline]
    pub(super) fn spend(&mut self, bytes: usize) -> crate::StoreResult<()> {
        self.0
            .tick(1 + bytes / 1024)
            .map_err(|_| crate::StoreError::MaterialisationCancelled)
    }
}

/// The bytes of the names an element holds, which a copy of it duplicates.
pub(super) trait NameBytes {
    fn name_bytes(&self) -> usize;
}

impl NameBytes for String {
    fn name_bytes(&self) -> usize {
        self.len()
    }
}

impl NameBytes for Role {
    fn name_bytes(&self) -> usize {
        self.name.len()
    }
}

impl NameBytes for Concept {
    fn name_bytes(&self) -> usize {
        match self {
            Concept::Top | Concept::Bottom => 0,
            Concept::Named(name) | Concept::DataExists(name, _) => name.len(),
            Concept::Exists(role) => role.name.len(),
        }
    }
}

impl NameBytes for Clause {
    fn name_bytes(&self) -> usize {
        match self {
            Clause::IncludeClass(a, b) | Clause::DisjointClass(a, b) => {
                a.name_bytes() + b.name_bytes()
            }
            Clause::IncludeObjectProperty(a, b) | Clause::DisjointObjectProperty(a, b) => {
                a.name_bytes() + b.name_bytes()
            }
            Clause::Asymmetric(r) | Clause::Irreflexive(r) | Clause::Reflexive(r) => r.name_bytes(),
            Clause::IncludeDataProperty(a, b)
            | Clause::DisjointDataProperty(a, b)
            | Clause::Different(a, b)
            | Clause::DataAssertion(a, b, _) => a.len() + b.len(),
            Clause::DataRange(d, _) => d.len(),
            Clause::ClassAssertion(c, a) => c.name_bytes() + a.len(),
            Clause::ObjectAssertion(p, a, b) => p.len() + a.len() + b.len(),
        }
    }
}

/// What `start` reaches over `edges`, spending each element it copies on `countdown`.
fn reach<X: Ord + Clone + NameBytes>(
    start: &X,
    edges: &BTreeMap<X, BTreeSet<X>>,
    countdown: &mut Countdown<'_>,
) -> crate::StoreResult<BTreeSet<X>> {
    let mut seen = BTreeSet::new();
    let mut work = vec![start.clone()];
    while let Some(x) = work.pop() {
        if seen.contains(&x) {
            continue;
        }
        for next in edges.get(&x).into_iter().flatten() {
            countdown.spend(next.name_bytes())?;
            work.push(next.clone());
        }
        // Moved, not copied: taking an element copies nothing.
        seen.insert(x);
    }
    Ok(seen)
}

/// Add a copy of each element of `from` that `into` lacks, spending each on `countdown`.
fn copy_each<X: Ord + Clone + NameBytes>(
    into: &mut BTreeSet<X>,
    from: &BTreeSet<X>,
    countdown: &mut Countdown<'_>,
) -> crate::StoreResult<()> {
    for x in from {
        if !into.contains(x) {
            countdown.spend(x.name_bytes())?;
            into.insert(x.clone());
        }
    }
    Ok(())
}

/// Copy each item onto a closure's work list, spending each on `countdown`.
fn push_each<'a, T: Clone + NameBytes + 'a>(
    work: &mut Vec<Concept>,
    items: impl IntoIterator<Item = &'a T>,
    concept: impl Fn(T) -> Concept,
    countdown: &mut Countdown<'_>,
) -> crate::StoreResult<()> {
    for item in items {
        countdown.spend(item.name_bytes())?;
        work.push(concept(item.clone()));
    }
    Ok(())
}

fn ordered<T: Ord>(left: T, right: T) -> (T, T) {
    if left <= right {
        (left, right)
    } else {
        (right, left)
    }
}

impl Compiled {
    pub(super) fn new(items: &[&Clause], stop: &dyn Fn() -> bool) -> crate::StoreResult<Self> {
        Self::with_declarations(items, [], stop)
    }

    pub(super) fn with_declarations(
        items: &[&Clause],
        properties: impl IntoIterator<Item = (String, bool)>,
        stop: &dyn Fn() -> bool,
    ) -> crate::StoreResult<Self> {
        let mut pi: BTreeMap<Concept, BTreeSet<Concept>> = BTreeMap::new();
        let mut empty = BTreeSet::new();
        let mut ni = BTreeSet::new();
        let mut ri = BTreeSet::new();
        let mut di = BTreeSet::new();
        let mut dis = BTreeSet::new();
        let mut asym = BTreeSet::new();
        let mut irr = BTreeSet::new();
        let mut refl = BTreeSet::new();
        let mut disd = BTreeSet::new();
        let mut rng: BTreeMap<String, BTreeSet<Vec<QlDatatype>>> = BTreeMap::new();
        let mut roles = BTreeSet::new();
        let mut dprops: BTreeSet<String> = BTreeSet::new();
        for (name, data) in properties {
            if data {
                dprops.insert(name);
            } else {
                roles.insert(Role::new(&name, false));
            }
        }
        let mut ranges: BTreeSet<Vec<QlDatatype>> = [vec![QlDatatype::Literal]].into();
        let note_b = |b: &Concept,
                      roles: &mut BTreeSet<Role>,
                      dprops: &mut BTreeSet<String>,
                      ranges: &mut BTreeSet<Vec<QlDatatype>>| {
            note_object_role(b, roles);
            if let Concept::DataExists(d, g) = b {
                dprops.insert(d.clone());
                ranges.insert(g.clone());
            }
        };
        for it in items {
            super::check_stop(stop)?;
            match it {
                Clause::IncludeClass(a, b) => {
                    note_b(a, &mut roles, &mut dprops, &mut ranges);
                    note_b(b, &mut roles, &mut dprops, &mut ranges);
                    if b == &Concept::Bottom {
                        empty.insert(a.clone());
                    } else {
                        pi.entry(a.clone()).or_default().insert(b.clone());
                    }
                }
                Clause::DisjointClass(a, b) => {
                    note_b(a, &mut roles, &mut dprops, &mut ranges);
                    note_b(b, &mut roles, &mut dprops, &mut ranges);
                    let (x, y) = if a <= b {
                        (a.clone(), b.clone())
                    } else {
                        (b.clone(), a.clone())
                    };
                    ni.insert((x, y));
                }
                Clause::IncludeObjectProperty(a, b) => {
                    roles.insert(a.clone());
                    roles.insert(b.clone());
                    ri.insert((a.clone(), b.clone()));
                    ri.insert((a.inverse(), b.inverse()));
                }
                Clause::IncludeDataProperty(a, b) => {
                    dprops.insert(a.clone());
                    dprops.insert(b.clone());
                    di.insert((a.clone(), b.clone()));
                }
                Clause::DisjointObjectProperty(a, b) => {
                    roles.insert(a.clone());
                    roles.insert(b.clone());
                    dis.insert(ordered(a.clone(), b.clone()));
                }
                Clause::Asymmetric(r) => {
                    roles.insert(r.clone());
                    asym.insert(r.clone());
                }
                Clause::Irreflexive(r) => {
                    roles.insert(r.clone());
                    irr.insert(r.clone());
                }
                Clause::Reflexive(r) => {
                    roles.insert(r.clone());
                    refl.insert(r.clone());
                    refl.insert(r.inverse());
                }
                Clause::DisjointDataProperty(a, b) => {
                    dprops.insert(a.clone());
                    dprops.insert(b.clone());
                    disd.insert((a.clone(), b.clone()));
                    disd.insert((b.clone(), a.clone()));
                }
                Clause::DataRange(d, g) => {
                    dprops.insert(d.clone());
                    ranges.insert(g.clone());
                    rng.entry(d.clone()).or_default().insert(g.clone());
                }
                Clause::ClassAssertion(b, _) => note_b(b, &mut roles, &mut dprops, &mut ranges),
                Clause::ObjectAssertion(p, _, _) => {
                    roles.insert(Role::new(p, false));
                }
                Clause::DataAssertion(d, _, _) => {
                    dprops.insert(d.clone());
                }
                Clause::Different(..) => {}
            }
        }
        roles.insert(Role::new(TOP_OBJECT, false));
        roles.insert(Role::new(BOTTOM_OBJECT, false));
        let mut countdown = Countdown::new(stop)?;
        let mut inverses = Vec::new();
        for r in &roles {
            countdown.spend(r.name_bytes())?;
            inverses.push(r.inverse());
        }
        roles.extend(inverses);
        dprops.insert(BOTTOM_DATA.to_owned());
        // ⊑*: the role inclusions closed under inverses, top greatest, bot least.
        let topr = Role::new(TOP_OBJECT, false);
        let botr = Role::new(BOTTOM_OBJECT, false);
        let mut edges: BTreeMap<Role, BTreeSet<Role>> = BTreeMap::new();
        for (a, b) in &ri {
            countdown.spend(a.name_bytes() + b.name_bytes())?;
            edges.entry(a.clone()).or_default().insert(b.clone());
        }
        for r in &roles {
            // Two copies of `r`: its own entry, and bottom's edge to it.
            countdown.spend(2 * r.name_bytes())?;
            edges.entry(r.clone()).or_default().insert(topr.clone());
            edges.entry(botr.clone()).or_default().insert(r.clone());
        }
        let up: BTreeMap<Role, BTreeSet<Role>> = roles
            .iter()
            .map(|r| {
                countdown.spend(r.name_bytes())?;
                Ok((r.clone(), reach(r, &edges, &mut countdown)?))
            })
            .collect::<crate::StoreResult<_>>()?;
        let mut u = BTreeSet::new();
        copy_each(&mut u, &up[&topr], &mut countdown)?;
        let mut diag = BTreeSet::new();
        copy_each(&mut diag, &u, &mut countdown)?;
        for r in &refl {
            copy_each(&mut diag, &up[r], &mut countdown)?;
            copy_each(&mut diag, &up[&r.inverse()], &mut countdown)?;
        }
        let mut dedges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (a, b) in &di {
            dedges.entry(a.clone()).or_default().insert(b.clone());
        }
        for d in &dprops {
            dedges
                .entry(BOTTOM_DATA.to_owned())
                .or_default()
                .insert(d.clone());
        }
        let upd: BTreeMap<String, BTreeSet<String>> = dprops
            .iter()
            .map(|d| Ok((d.clone(), reach(d, &dedges, &mut countdown)?)))
            .collect::<crate::StoreResult<_>>()?;
        let mut bc_data = BTreeSet::new();
        for d in &dprops {
            for g in &ranges {
                bc_data.insert((d.clone(), g.clone()));
            }
        }
        let mut c = Compiled {
            pi,
            empty,
            ni,
            dis,
            asym,
            irr,
            disd,
            rng,
            roles,
            up,
            u,
            diag,
            upd,
            bc_data,
            bad: BTreeMap::new(),
            t0: BTreeSet::new(),
        };
        // Bad: the least fixpoint.
        let mut succ = BTreeMap::new();
        for r in &c.roles {
            super::check_stop(stop)?;
            succ.insert(
                r.clone(),
                c.cl_read([Concept::Exists(r.inverse())], &mut countdown)?,
            );
        }
        let mut causes: BTreeMap<Role, BTreeSet<String>> = c
            .roles
            .iter()
            .map(|r| {
                countdown.spend(r.name_bytes())?;
                let mut denials = c.pair_clash(&c.up[r], false, &mut countdown)?;
                denials.extend(c.local_clashes(&succ[r], &mut countdown)?.into_keys());
                Ok((r.clone(), denials))
            })
            .collect::<crate::StoreResult<_>>()?;
        loop {
            let mut changed = false;
            for (r, successor) in &succ {
                let inherited = successor
                    .iter()
                    .filter_map(|b| match b {
                        Concept::Exists(role) => causes.get(role),
                        _ => None,
                    })
                    .flatten()
                    .map(|denial| {
                        countdown.spend(denial.len())?;
                        Ok(denial.clone())
                    })
                    .collect::<crate::StoreResult<Vec<_>>>()?;
                let into = causes.get_mut(r).expect("every role has a successor type");
                let before = into.len();
                into.extend(inherited);
                changed |= into.len() != before;
            }
            if !changed {
                break;
            }
        }
        c.bad = causes;
        c.t0 = c.cl_read([], &mut countdown)?;
        Ok(c)
    }

    fn up_of(&self, r: &Role) -> BTreeSet<Role> {
        self.up.get(r).cloned().unwrap_or_else(|| {
            let mut s = self.u.clone();
            s.insert(r.clone());
            s
        })
    }

    /// `Req(d, F)`: the least datatype of `F` and every inherited range, or `None` (empty).
    pub fn req(&self, d: &str, f: &[QlDatatype]) -> Option<QlDatatype> {
        let mut types: Vec<QlDatatype> = f.to_vec();
        if let Some(ups) = self.upd.get(d) {
            for e in ups {
                if let Some(rs) = self.rng.get(e) {
                    for g in rs {
                        types.extend(g.iter().copied());
                    }
                }
            }
        }
        datatype::meet(&types)
    }

    /// Close the seed under positive inclusions and existential obligations.
    pub fn cl<I: IntoIterator<Item = Concept>>(&self, seed: I) -> BTreeSet<Concept> {
        let mut unstopped = Countdown(nrese_owl::Poll::unstopped());
        self.cl_read(seed, &mut unstopped)
            .expect("a stop that never reads true never stops the closure")
    }

    /// `cl`, spending each element it copies onto its work list on `countdown`.
    fn cl_read<I: IntoIterator<Item = Concept>>(
        &self,
        seed: I,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<BTreeSet<Concept>> {
        let mut t = BTreeSet::new();
        let mut work: Vec<Concept> = vec![Concept::Top];
        push_each(&mut work, &self.diag, Concept::Exists, countdown)?;
        work.extend(seed);
        while let Some(b) = work.pop() {
            if t.contains(&b) {
                continue;
            }
            if let Some(heads) = self.pi.get(&b) {
                push_each(&mut work, heads, std::convert::identity, countdown)?;
            }
            match &b {
                // `up_of` without its copy: a role's up-set can hold every role.
                Concept::Exists(r) => match self.up.get(r) {
                    Some(ups) => push_each(&mut work, ups, Concept::Exists, countdown)?,
                    None => push_each(
                        &mut work,
                        self.u.iter().chain([r]),
                        Concept::Exists,
                        countdown,
                    )?,
                },
                Concept::DataExists(d, f) => {
                    // An empty requirement is a conflict in local_clashes. The
                    // obligation still entails the generalisations of its filler.
                    let support = self.req(d, f).or_else(|| datatype::meet(f));
                    let ups = self
                        .upd
                        .get(d)
                        .cloned()
                        .unwrap_or_else(|| [d.clone()].into());
                    for (e, g) in &self.bc_data {
                        if ups.contains(e)
                            && datatype::meet(g).is_some_and(|range| {
                                range == QlDatatype::Literal
                                    || support.is_some_and(|known| datatype::within(known, range))
                            })
                        {
                            countdown.spend(e.len())?;
                            work.push(Concept::DataExists(e.clone(), g.clone()));
                        }
                    }
                }
                _ => {}
            }
            // Moved, not copied: taking an element copies nothing.
            t.insert(b);
        }
        Ok(t)
    }

    /// The seeds of an asserted `d(a, v)`: `∃d'.G` for every `d ⊑* d'` and `G ∋ val(v)`.
    pub fn data_seeds(&self, d: &str, v: &Value) -> Vec<Concept> {
        let supers = self.upd.get(d);
        self.bc_data
            .iter()
            .filter(|(e, g)| {
                supers.map_or(e == d, |properties| properties.contains(e))
                    && datatype::meet(g).is_some_and(|tg| datatype::member(v, tg))
            })
            .map(|(e, g)| Concept::DataExists(e.clone(), g.clone()))
            .collect()
    }

    fn local_clashes(
        &self,
        t: &BTreeSet<Concept>,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<Denials> {
        let mut out = Denials::new();
        if t.contains(&Concept::Bottom) {
            let denial = "bottom class".to_owned();
            record(&mut out, denial, Support::Local, countdown)?;
        }
        for left in self.empty.intersection(t) {
            record(
                &mut out,
                format!("empty class {}", left.id()),
                Support::Local,
                countdown,
            )?;
        }
        for (a, b) in &self.ni {
            if t.contains(a) && t.contains(b) {
                let (a, b) = ordered(a.id(), b.id());
                record(
                    &mut out,
                    format!("disjoint classes {a} and {b}"),
                    Support::Local,
                    countdown,
                )?;
            }
        }
        for b in t {
            if let Concept::DataExists(d, f) = b {
                let labels = self.upd.get(d);
                if labels.is_some_and(|labels| labels.contains(BOTTOM_DATA)) {
                    record(
                        &mut out,
                        "bottom data property".to_owned(),
                        Support::Requirement(b.id()),
                        countdown,
                    )?;
                }
                for (left, right) in self.disd.iter().filter(|(a, b)| a <= b) {
                    if labels.is_some_and(|labels| labels.contains(left) && labels.contains(right))
                    {
                        record(
                            &mut out,
                            disjoint_data(left, right),
                            Support::Requirement(b.id()),
                            countdown,
                        )?;
                    }
                }
                if self.req(d, f).is_none() {
                    let mut ranges = Vec::new();
                    ranges.extend(f.iter().map(|&t| (t, None)));
                    for property in labels.into_iter().flatten() {
                        for range in self.rng.get(property).into_iter().flatten() {
                            let origin = range_denial(property, range);
                            // One copy of the range's denial per datatype in it.
                            countdown.spend(range.len() * origin.len())?;
                            ranges.extend(range.iter().map(|&t| (t, Some(origin.clone()))));
                        }
                    }
                    for (index, (left, first)) in ranges.iter().enumerate() {
                        for (right, second) in &ranges[index + 1..] {
                            if datatype::meet(&[*left, *right]).is_none() {
                                let denial = match (first, second) {
                                    (Some(a), Some(b)) if a != b => {
                                        let (a, b) = ordered(a, b);
                                        format!("incompatible ranges ({a}) and ({b})")
                                    }
                                    (Some(range), _) | (_, Some(range)) => range.clone(),
                                    (None, None) => format!("empty range {}", range_id(f)),
                                };
                                let support = Support::Requirement(b.id());
                                record(&mut out, denial, support, countdown)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// All violated denials over one closed type, including the denials on generated types.
    fn clash(
        &self,
        t: &BTreeSet<Concept>,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<Denials> {
        let mut out = self.local_clashes(t, countdown)?;
        for b in t {
            if let Concept::Exists(role) = b {
                for denial in self.bad.get(role).into_iter().flatten() {
                    let support = Support::Successor(role.id());
                    record(&mut out, denial.clone(), support, countdown)?;
                }
            }
        }
        Ok(out)
    }

    /// The role denials over one edge's labels, each spent on `countdown`.
    fn pair_clash(
        &self,
        e: &BTreeSet<Role>,
        as_loop: bool,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        let mut add = |denial: String| {
            countdown.spend(denial.len())?;
            out.insert(denial);
            Ok::<(), crate::StoreError>(())
        };
        if e.contains(&Role::new(BOTTOM_OBJECT, false)) {
            add("bottom object property".to_owned())?;
        }
        for (a, b) in &self.dis {
            if (e.contains(a) && e.contains(b))
                || (e.contains(&a.inverse()) && e.contains(&b.inverse()))
            {
                let (a, b) = ordered(a.id(), b.id());
                add(format!("disjoint object properties {a} and {b}"))?;
            }
        }
        for s in &self.asym {
            if e.contains(s) && e.contains(&s.inverse()) {
                add(format!("asymmetric property {}", s.id()))?;
            }
        }
        if as_loop {
            for s in &self.irr {
                if e.contains(s) || e.contains(&s.inverse()) {
                    add(format!("irreflexive property {}", s.id()))?;
                }
            }
        }
        Ok(out)
    }

    /// Denials each model must witness before named assertions are considered.
    pub(super) fn schema_keys(
        &self,
        keys: &mut KeySupports,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        bind(keys, self.clash(&self.t0, countdown)?, &[], countdown)?;
        // Every diagonal edge carries these labels.
        for denial in self.pair_clash(&self.diag, true, countdown)? {
            countdown.spend(denial.len())?;
            keys.entry(ClashKey::new(denial, vec![]))
                .or_default()
                .insert(Support::Edge);
        }
        Ok(())
    }

    /// Whether a property assertion can participate in a role denial, even
    /// when its current endpoints and labels do not yet violate one.
    pub(super) fn constrained_edge(
        &self,
        role: &Role,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<bool> {
        let labels = self.up_of(role);
        let mut loop_labels = self.diag.clone();
        loop_labels.extend(labels.iter().cloned());
        loop_labels.extend(labels.iter().map(Role::inverse));
        let schema_loops = self.pair_clash(&self.diag, true, countdown)?;
        Ok(self
            .pair_clash(&loop_labels, true, countdown)?
            .iter()
            .any(|denial| !schema_loops.contains(denial))
            || labels.difference(&self.u).any(|r| {
                self.dis.iter().any(|(left, right)| {
                    r == left || r == right || &r.inverse() == left || &r.inverse() == right
                })
            }))
    }
}

/// A repair key identifies the denial and its named binding. A violation on a
/// generated successor binds the named source. The route and generated type
/// are supports, so additional routes do not introduce a repair key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ClashKey {
    pub denial: String,
    pub individuals: Vec<String>,
}

impl ClashKey {
    fn new(denial: String, individuals: Vec<String>) -> Self {
        Self {
            denial,
            individuals,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Support {
    Local,
    Edge,
    Successor(String),
    Requirement(String),
    RangeValue(String, Value),
    EqualValue(String, String, Value),
}

type Denials = BTreeMap<String, BTreeSet<Support>>;
pub(crate) type KeySupports = BTreeMap<ClashKey, BTreeSet<Support>>;

/// Record one denial, spending its text and its support on `countdown` first.
fn record(
    out: &mut Denials,
    denial: String,
    support: Support,
    countdown: &mut Countdown<'_>,
) -> crate::StoreResult<()> {
    countdown.spend(denial.len() + support.heap())?;
    #[cfg(test)]
    CLASH_BUILT.with(|count| count.set(count.get() + 1));
    out.entry(denial).or_default().insert(support);
    Ok(())
}

/// Bind each denial to `individuals`, spending each key on `countdown` first.
fn bind(
    keys: &mut KeySupports,
    denials: Denials,
    individuals: &[String],
    countdown: &mut Countdown<'_>,
) -> crate::StoreResult<()> {
    let names = individuals.iter().map(String::len).sum::<usize>();
    for (denial, supports) in denials {
        countdown.spend(denial.len() + names)?;
        #[cfg(test)]
        CLASH_BUILT.with(|count| count.set(count.get() + 1));
        keys.entry(ClashKey::new(denial, individuals.to_vec()))
            .or_default()
            .extend(supports);
    }
    Ok(())
}

fn disjoint_data(left: &str, right: &str) -> String {
    let (left, right) = ordered(id(left), id(right));
    format!("disjoint data properties {left} and {right}")
}

fn range_denial(property: &str, range: &[QlDatatype]) -> String {
    format!("data range {} {}", id(property), range_id(range))
}

fn range_id(range: &[QlDatatype]) -> String {
    range
        .iter()
        .map(|t| id(&t.iri()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join("⊓")
}

/// The label of a name's singleton class.
pub fn singleton(n: &str) -> String {
    format!("{{{}}}", id(n))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Atom {
    Class(Concept),
    Data(String, Value),
}

impl Ord for Atom {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Class(left), Self::Class(right)) => left.cmp(right),
            (Self::Class(_), Self::Data(..)) => Ordering::Less,
            (Self::Data(..), Self::Class(_)) => Ordering::Greater,
            (Self::Data(left, a), Self::Data(right, b)) => a.cmp(b).then_with(|| left.cmp(right)),
        }
    }
}

impl PartialOrd for Atom {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Atom {
    pub(super) fn at(clause: &Clause, source: &str) -> [Option<Self>; 2] {
        match clause {
            Clause::ClassAssertion(concept, _) => [Some(Self::Class(concept.clone())), None],
            Clause::ObjectAssertion(p, a, b) => [
                (a == source).then(|| Self::Class(Concept::Exists(Role::new(p, false)))),
                (b == source).then(|| Self::Class(Concept::Exists(Role::new(p, true)))),
            ],
            Clause::DataAssertion(p, _, value) => {
                [Some(Self::Data(p.clone(), value.clone())), None]
            }
            _ => [None, None],
        }
    }
}

/// The class and data atoms at each source and the oriented roles on each pair.
#[derive(Default)]
pub(super) struct ABox {
    atoms: BTreeMap<String, BTreeSet<Atom>>,
    edges: BTreeMap<(String, String), BTreeSet<Role>>,
    differences: KeySupports,
}

impl ABox {
    pub(super) fn add_atoms<'a>(&mut self, source: &str, atoms: impl Iterator<Item = &'a Atom>) {
        self.atoms
            .entry(source.to_owned())
            .or_default()
            .extend(atoms.cloned());
    }

    pub(super) fn add_edge(&mut self, p: &str, a: &str, b: &str) {
        let (a, b) = (singleton(a), singleton(b));
        let role = Role::new(p, false);
        if a <= b {
            self.edges
                .entry((a.clone(), b.clone()))
                .or_default()
                .insert(role.clone());
        }
        if b <= a {
            self.edges.entry((b, a)).or_default().insert(role.inverse());
        }
    }

    pub(super) fn add(&mut self, it: &Clause) {
        match it {
            Clause::ClassAssertion(b, a) => {
                self.atoms
                    .entry(singleton(a))
                    .or_default()
                    .insert(Atom::Class(b.clone()));
            }
            Clause::ObjectAssertion(p, a, b) => {
                let r = Role::new(p, false);
                let (ca, cb) = (singleton(a), singleton(b));
                self.atoms
                    .entry(ca.clone())
                    .or_default()
                    .insert(Atom::Class(Concept::Exists(r.clone())));
                self.atoms
                    .entry(cb.clone())
                    .or_default()
                    .insert(Atom::Class(Concept::Exists(r.inverse())));
                self.add_edge(p, a, b);
            }
            Clause::DataAssertion(d, a, v) => {
                self.atoms
                    .entry(singleton(a))
                    .or_default()
                    .insert(Atom::Data(d.clone(), v.clone()));
            }
            Clause::Different(a, b) => {
                let ca = singleton(a);
                if ca == singleton(b) {
                    self.differences
                        .entry(ClashKey::new(
                            "different individuals coincide".to_owned(),
                            vec![ca],
                        ))
                        .or_default()
                        .insert(Support::Local);
                }
            }
            _ => {}
        }
    }

    pub(super) fn source_closure(&self, c: &Compiled, x: &str) -> BTreeSet<Concept> {
        Self::closure_of(c, self.atoms.get(x).into_iter().flatten())
    }

    pub(super) fn closure_of<'a>(
        c: &Compiled,
        atoms: impl Iterator<Item = &'a Atom>,
    ) -> BTreeSet<Concept> {
        c.cl(atoms.flat_map(|atom| match atom {
            Atom::Class(concept) => vec![concept.clone()],
            Atom::Data(property, value) => c.data_seeds(property, value),
        }))
    }

    pub(super) fn source_keys(
        &self,
        c: &Compiled,
        x: &str,
        closure: &BTreeSet<Concept>,
        keys: &mut KeySupports,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        let Some(atoms) = self.atoms.get(x) else {
            return Ok(());
        };
        Self::keys_at(c, x, closure, atoms.iter(), keys, countdown)
    }

    pub(super) fn keys_at<'a>(
        c: &Compiled,
        x: &str,
        closure: &BTreeSet<Concept>,
        atoms: impl Iterator<Item = &'a Atom>,
        keys: &mut KeySupports,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        let denials = c.clash(closure, countdown)?;
        bind(keys, denials, &[x.to_owned()], countdown)?;
        Self::data_keys_at(c, x, atoms, keys, countdown)
    }

    pub(super) fn data_keys_at<'a>(
        c: &Compiled,
        x: &str,
        atoms: impl Iterator<Item = &'a Atom>,
        keys: &mut KeySupports,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        // Range membership and disjoint properties on asserted values.
        let disjoint_properties = std::cell::OnceCell::new();
        let mut values = BTreeMap::<&Value, Vec<&String>>::new();
        for a in atoms {
            let Atom::Data(d, v) = a else { continue };
            #[cfg(test)]
            DATA_KEY_ATOMS.with(|count| count.set(count.get() + 1));
            let Some(supers) = c.upd.get(d) else { continue };
            for e in supers {
                for g in c.rng.get(e).into_iter().flatten() {
                    if !datatype::meet(g).is_some_and(|t| datatype::member(v, t)) {
                        countdown.spend(e.len() + x.len() + d.len() + v.heap())?;
                        keys.entry(ClashKey::new(range_denial(e, g), vec![x.to_owned()]))
                            .or_default()
                            .insert(Support::RangeValue(d.clone(), v.clone()));
                    }
                }
            }
            if !c.disd.is_empty()
                && supers.iter().any(|property| {
                    disjoint_properties
                        .get_or_init(|| {
                            c.disd
                                .iter()
                                .map(|(left, _)| left.as_str())
                                .collect::<BTreeSet<_>>()
                        })
                        .contains(property.as_str())
                })
            {
                values.entry(v).or_default().push(d);
            }
        }
        let mut property_pairs = BTreeMap::new();
        for (value, properties) in values {
            for (i, &left) in properties.iter().enumerate() {
                for &right in &properties[i + 1..] {
                    #[cfg(test)]
                    super::tests::DATA_DISJOINTNESS_PAIRS.with(|count| count.set(count.get() + 1));
                    let (left, right) = (left.min(right), left.max(right));
                    let denials = match property_pairs.entry((left, right)) {
                        std::collections::btree_map::Entry::Occupied(known) => known.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let mut denials = Vec::new();
                            for a in c.upd.get(left).into_iter().flatten() {
                                for b in c.upd.get(right).into_iter().flatten() {
                                    if c.disd.contains(&(a.clone(), b.clone())) {
                                        countdown.spend(a.len() + b.len())?;
                                        denials.push(disjoint_data(a, b));
                                    }
                                }
                            }
                            entry.insert(denials)
                        }
                    };
                    let names = x.len() + left.len() + right.len() + value.heap();
                    for denial in denials {
                        countdown.spend(denial.len() + names)?;
                        keys.entry(ClashKey::new(denial.clone(), vec![x.to_owned()]))
                            .or_default()
                            .insert(Support::EqualValue(
                                left.clone(),
                                right.clone(),
                                value.clone(),
                            ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn pair_keys(
        &self,
        c: &Compiled,
        pair: &(String, String),
        keys: &mut KeySupports,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        let Some(rs) = self.edges.get(pair) else {
            return Ok(());
        };
        let (x, y) = pair;
        let looped = x == y;
        let mut labels = if looped { c.diag.clone() } else { c.u.clone() };
        for role in rs {
            labels.extend(c.up_of(role));
        }
        let names = if looped { x.len() } else { x.len() + y.len() };
        for denial in c.pair_clash(&labels, looped, countdown)? {
            countdown.spend(denial.len() + names)?;
            let individuals = if looped {
                vec![x.clone()]
            } else {
                vec![x.clone(), y.clone()]
            };
            keys.entry(ClashKey::new(denial, individuals))
                .or_default()
                .insert(Support::Edge);
        }
        Ok(())
    }

    pub(super) fn edge_keys(
        &self,
        c: &Compiled,
        keys: &mut KeySupports,
        stop: &dyn Fn() -> bool,
        countdown: &mut Countdown<'_>,
    ) -> crate::StoreResult<()> {
        merge_keys(keys, &self.differences);
        for pair in self.edges.keys() {
            super::check_stop(stop)?;
            self.pair_keys(c, pair, keys, countdown)?;
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static DATA_KEY_ATOMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The clash denials recorded and the keys bound from them.
    pub(super) static CLASH_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn merge_keys(into: &mut KeySupports, from: &KeySupports) {
    for (key, supports) in from {
        into.entry(key.clone())
            .or_default()
            .extend(supports.iter().cloned());
    }
}

#[cfg(test)]
include!("kernel_oracle_tests.rs");

/// All schema and named keys, including keys alongside an already violated denial.
#[cfg(test)]
pub(super) fn all_keys(
    items: &[&Clause],
    stop: &dyn Fn() -> bool,
) -> crate::StoreResult<KeySupports> {
    let compiled = Compiled::new(items, stop)?;
    let mut oracle = Oracle::default();
    for item in items.iter().filter(|item| item.abox()) {
        super::check_stop(stop)?;
        oracle.add(item);
    }
    let mut keys = KeySupports::new();
    compiled.schema_keys(&mut keys, &mut Countdown::new(stop)?)?;
    oracle.all_keys(&compiled, &mut keys, stop, |_, _| {})?;
    Ok(keys)
}
