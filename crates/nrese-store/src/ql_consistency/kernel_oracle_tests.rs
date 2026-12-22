/// The class and data atoms at each source and the oriented roles on each pair.
#[derive(Default)]
pub(super) struct Oracle {
    atoms: BTreeMap<String, BTreeSet<Atom>>,
    edges: BTreeMap<(String, String), BTreeSet<Role>>,
    differences: KeySupports,
}

impl Oracle {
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
        c.cl(self
            .atoms
            .get(x)
            .into_iter()
            .flatten()
            .flat_map(|atom| match atom {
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
        let list = atoms.iter().collect::<Vec<_>>();
        bind(keys, c.clash(closure, countdown)?, &[x.to_owned()], countdown)?;
        // Range membership and disjoint properties on asserted values.
        for a in &list {
            let Atom::Data(d, v) = a else { continue };
            for e in c.upd.get(d).cloned().unwrap_or_default() {
                for g in c.rng.get(&e).cloned().unwrap_or_default() {
                    if !datatype::meet(&g).is_some_and(|t| datatype::member(v, t)) {
                        keys.entry(ClashKey::new(range_denial(&e, &g), vec![x.to_owned()]))
                            .or_default()
                            .insert(Support::RangeValue(d.clone(), v.clone()));
                    }
                }
            }
        }
        for (i, a) in list.iter().enumerate() {
            for b in list.iter().skip(i + 1) {
                let (Atom::Data(d1, v1), Atom::Data(d2, v2)) = (a, b) else {
                    continue;
                };
                if v1 != v2 {
                    continue;
                }
                let (left_properties, right_properties) = (
                    c.upd.get(d1).cloned().unwrap_or_default(),
                    c.upd.get(d2).cloned().unwrap_or_default(),
                );
                for e1 in &left_properties {
                    for e2 in &right_properties {
                        if c.disd.contains(&(e1.clone(), e2.clone())) {
                            keys.entry(ClashKey::new(disjoint_data(e1, e2), vec![x.to_owned()]))
                                .or_default()
                                .insert(Support::EqualValue(d1.clone(), d2.clone(), v1.clone()));
                        }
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
        for denial in c.pair_clash(&labels, looped, countdown)? {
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

    pub(super) fn all_keys(
        &self,
        c: &Compiled,
        keys: &mut KeySupports,
        stop: &dyn Fn() -> bool,
        mut keep: impl FnMut(&str, BTreeSet<Concept>),
    ) -> crate::StoreResult<()> {
        merge_keys(keys, &self.differences);
        let mut countdown = Countdown::new(stop)?;
        for x in self.atoms.keys() {
            super::check_stop(stop)?;
            let closure = self.source_closure(c, x);
            self.source_keys(c, x, &closure, keys, &mut countdown)?;
            keep(x, closure);
        }
        for pair in self.edges.keys() {
            super::check_stop(stop)?;
            self.pair_keys(c, pair, keys, &mut countdown)?;
        }
        Ok(())
    }
}
