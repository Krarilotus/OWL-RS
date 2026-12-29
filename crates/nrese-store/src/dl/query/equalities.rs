//! Which terms a snapshot holds equal to another.

use super::*;

/// Whether `snapshot` holds `owl:sameAs` between two different terms; for a reader of some graphs
/// (`own`), in their view.
pub(super) fn equal_terms(snapshot: &Snapshot, own: Option<&Own<'_>>) -> bool {
    let Some(own) = own else {
        return Equalities::of(snapshot).is_some_and(|equalities| equalities.any());
    };
    let same_as = snapshot.lookup(NamedNodeRef::new_unchecked(OWL_SAME_AS).into());
    same_as.is_some_and(|p| {
        let pattern = any_graph(None, Some(p), None);
        let differ = |q: nrese_engine::EncodedQuad| q.object != q.subject;
        let inferred = || snapshot.quads_for_pattern_in(ReadModel::Inferred, &pattern);
        own.stated(pattern).any(differ) || (own.sees_inferred() && inferred().any(differ))
    })
}

/// Which terms a snapshot holds equal to another, its own pending ones too. Where it reads
/// equality by representatives, its classes say so; a read of `owl:sameAs` would first write
/// out every pair of a class. They are the default graph's: an equality a named graph states
/// is read as stored, as each is where the snapshot has no classes.
pub(super) struct Equalities<'s> {
    snapshot: &'s Snapshot,
    same_as: TermId,
    classes: Option<Arc<nrese_engine::EqualityClasses>>,
}

impl<'s> Equalities<'s> {
    /// `None` where the store never held `owl:sameAs`.
    pub(super) fn of(snapshot: &'s Snapshot) -> Option<Self> {
        let same_as = snapshot.lookup(NamedNodeRef::new_unchecked(OWL_SAME_AS).into())?;
        Some(Self {
            snapshot,
            same_as,
            classes: snapshot.equality_classes(),
        })
    }

    /// The pattern of the statements read as stored, of `subject` or of any; a reflexive one may
    /// be among them.
    fn stated(&self, subject: Option<TermId>) -> QuadPattern {
        let mut pattern = any_graph(subject, Some(self.same_as), None);
        if self.classes.is_some() {
            pattern.graph = nrese_engine::GraphSelector::AnyNamed;
        }
        pattern
    }

    fn unequal(&self, subject: Option<TermId>) -> bool {
        let stated = self.stated(subject);
        let mut quads = (self.snapshot).quads_for_pattern_in(ReadModel::Materialised, &stated);
        quads.any(|q| q.object != q.subject)
    }

    /// Whether any statement has to be read beside the classes, by the index's counts: a scan
    /// for the named graphs' passes the default graph's too.
    pub(super) fn beside(&self, poll: &mut Poll<'_>) -> Result<bool, nrese_exec::Stop> {
        if self.classes.is_none() {
            return Ok(true);
        }
        let mut visit = |units: u64| {
            poll.tick(usize::try_from(units).unwrap_or(usize::MAX))
                .is_ok()
        };
        let (model, stated) = (ReadModel::Materialised, self.stated(None));
        let count = (self.snapshot).count_in_visiting(model, &stated, &mut visit);
        Ok(count.ok_or(nrese_exec::Stop::Cancelled)?.at_least() > 0)
    }

    fn any(&self) -> bool {
        #[cfg(test)]
        kept_annotation_tests::probed(false);
        match &self.classes {
            Some(classes) if !classes.is_empty() => true,
            Some(_) if !(self.snapshot).exists_in(ReadModel::Materialised, &self.stated(None)) => {
                false
            }
            _ => self.unequal(None),
        }
    }

    /// Whether `term` equals another, `beside` as [`Self::beside`] says.
    pub(super) fn holds(&self, term: TermId, beside: bool) -> bool {
        #[cfg(test)]
        equality_names_tests::asked_of_a_term();
        let of_a_class =
            (self.classes.as_ref()).is_some_and(|classes| classes.class_of(term).is_some());
        of_a_class || beside && self.unequal(Some(term))
    }

    /// The terms that equal another, by their ids, and whether a blank node is among them;
    /// `None` where the classes' terms and the statements read (`beside`: [`Self::beside`]) are
    /// `most` or more. A class's size is known before its terms are read.
    pub(super) fn fewer_than(
        &self,
        most: usize,
        beside: bool,
        poll: &mut Poll<'_>,
    ) -> Result<Option<(Vec<u64>, bool)>, nrese_exec::Stop> {
        #[cfg(test)]
        if equality_names_tests::OF_EVERY_NAME.get() {
            return Ok(None);
        }
        let (mut terms, mut blank, mut read) = (Vec::new(), false, 0);
        let mut take = |term: TermId| {
            blank |= term.kind() == TermKind::BlankNode;
            terms.push(term.raw());
        };
        for (_, members) in self.classes.iter().flat_map(|classes| classes.iter()) {
            read += members.len();
            if read >= most {
                return Ok(None);
            }
            for &member in members {
                poll.tick(1)?;
                #[cfg(test)]
                equality_names_tests::walked_an_equality();
                take(TermId::from_raw(member));
            }
        }
        if beside {
            // Counted by the keys the scan passes, not by the statements it gives.
            let (counted, keys) = (self.snapshot.counted(), std::cell::RefCell::new(&mut *poll));
            // Once stopped, stopped: the scan asks again at its end, and a poll that has told its
            // stop starts a new count.
            let goes_on = std::cell::Cell::new(true);
            let visit = |units: u64| {
                let units = usize::try_from(units).unwrap_or(usize::MAX);
                goes_on.set(goes_on.get() && keys.borrow_mut().tick(units).is_ok());
                goes_on.get()
            };
            for quad in counted.quads(ReadModel::Materialised, &self.stated(None), &visit) {
                let quad = quad.map_err(|_| nrese_exec::Stop::Cancelled)?;
                #[cfg(test)]
                equality_names_tests::walked_an_equality();
                read += 1;
                if read >= most {
                    return Ok(None);
                }
                if quad.object != quad.subject {
                    take(quad.subject);
                }
            }
        }
        poll.canonical(&mut terms)?;
        Ok(Some((terms, blank)))
    }
}
