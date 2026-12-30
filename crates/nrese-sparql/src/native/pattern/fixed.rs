//! A fixed text in a pattern where the characters before it could also be it (`\w+ing`, `\w+ing\s`):
//! there the library, which looks for the first start, reads all of a text.
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use memchr::memmem::Finder;
use nrese_exec::{Budget, Reservation};
use nrese_xsd::owl::xpath::Flags;
use regex_automata::{Anchored, Input, meta};
use regex_syntax::hir::{Class, ClassUnicode, Hir, HirKind, Literal, Look, Repetition};

use super::{build, read};

/// About as many searches as save the time that building a pattern without its run takes.
pub(super) const WORTH_IT: u32 = 1 << 12;

#[derive(Debug)]
pub(super) struct Fixed {
    pub(super) text: Finder<'static>,
    pub(super) start: Option<Start>,
}

/// Of a pattern that starts with the run and its fixed text: whether it matches is clear from a place
/// where that text stands and what follows it, however long the run is.
#[derive(Debug)]
pub(super) struct Start {
    /// What a character directly before the fixed text must be of, if the run takes one at least.
    class: Option<ClassUnicode>,
    /// The ASCII characters of the class, as bits.
    ascii: u128,
    /// Whether the fixed text ends the pattern.
    pub(super) ends: bool,
}

/// What a fixed text tells of whether its pattern matches.
#[derive(Debug, PartialEq)]
pub(super) enum Told {
    Known(bool),
    /// What follows from this place on decides ([`Shortened`]).
    From(usize),
    Nothing,
}

impl Fixed {
    /// Of a pattern read as `hir`; none for one it can't help.
    pub(super) fn of(hir: &Hir) -> Option<Self> {
        let looks = hir.properties();
        let mut all = Vec::new();
        parts_of(hir, &mut all);
        let parts = all.iter().filter(|p| !matches!(p.kind(), HirKind::Look(_)));
        let parts = Vec::from_iter(parts.copied());
        // Anchored, the library starts at one end of a text, and mostly stops there.
        let anchored = looks.look_set_prefix().contains(Look::Start)
            || looks.look_set_suffix().contains(Look::End);
        if anchored || matches!(parts.first()?.kind(), HirKind::Literal(_)) {
            return None;
        }
        // Each part is in every match: the longest is the rarest, the first of several.
        let runs = parts.windows(2).rev().filter_map(before_fixed);
        let (_, _, text) = runs.max_by_key(|(_, _, text)| text.0.len())?;
        // For one that what stands before it can't be, the library may look first itself: always at the
        // end of a pattern, and it is no loss to leave it the others.
        let is_fixed = |part: &Hir| match part.kind() {
            HirKind::Literal(_) => true,
            HirKind::Repetition(of) => of.min > 0 && matches!(of.sub.kind(), HirKind::Literal(_)),
            _ => false,
        };
        let hidden = |two: &[&Hir]| before_fixed(two).is_some() || !is_fixed(two[1]);
        let start = all.get(..2).and_then(before_fixed);
        let start = start.filter(|(run, _, first)| {
            run.min <= 1 && *first == text && parts.windows(2).all(hidden)
        });
        Some(Self {
            text: Finder::new(&text.0).into_owned(),
            start: start.map(|(run, class, _)| Start {
                class: (run.min == 1).then(|| class.clone()),
                ascii: (class.iter())
                    .flat_map(|r| r.start()..=r.end().min('\x7f'))
                    .fold(0, |bits, c| bits | 1 << u32::from(c)),
                ends: all.len() == 2,
            }),
        })
    }

    /// What it holds beside its text.
    pub(super) fn bytes(&self) -> usize {
        let class = |start: &Start| start.class.as_ref().map_or(0, |c| c.ranges().len());
        let class = self.start.as_ref().map_or(0, class);
        size_of::<Self>() + 2 * class * size_of::<regex_syntax::hir::ClassUnicodeRange>()
    }

    pub(super) fn tells(&self, text: &str) -> Told {
        let Some(mut at) = self.text.find(text.as_bytes()) else {
            return Told::Known(false);
        };
        let Some(start) = &self.start else {
            return Told::Nothing;
        };
        // To the first place that fits. Text that overlaps the last place is of the class, so it fits.
        while !start.fits(&text[..at]) {
            let Some(next) = self.text.find(&text.as_bytes()[at + 1..]) else {
                return Told::Known(false);
            };
            at += 1 + next;
        }
        match start.ends {
            true => Told::Known(true),
            false => Told::From(at),
        }
    }
}

impl Start {
    #[inline]
    fn fits(&self, before: &str) -> bool {
        let Some(class) = &self.class else {
            return true;
        };
        match before.as_bytes().last() {
            None => false,
            Some(&last) if last < 128 => (self.ascii >> last) & 1 == 1,
            Some(_) => (before.chars().next_back()).is_some_and(|c| holds(class, c)),
        }
    }
}

/// The pattern of a filter or a shape without its run, built once so many searches have asked for it, and
/// charged as long as that lives. Until then, and where there is no room, the whole pattern tells.
#[derive(Debug)]
pub(super) struct Shortened {
    /// The whole pattern as it was written, and what it holds.
    written: String,
    flags: Flags,
    program: usize,
    /// For what a search can do without: a refusal isn't the request's.
    beside: Arc<Budget>,
    asked: AtomicU32,
    rest: OnceLock<Option<(meta::Regex, Reservation)>>,
}

impl Shortened {
    /// The longest pattern, in bytes, that is worth it.
    pub(super) const MOST: usize = 1 << 8;

    pub(super) fn new(written: &str, flags: Flags, program: usize, beside: Arc<Budget>) -> Self {
        Self {
            written: written.to_owned(),
            flags,
            program,
            beside,
            asked: AtomicU32::new(0),
            rest: OnceLock::new(),
        }
    }

    /// Whether a text matches in which `start` fits first at `at`; none where only the whole pattern can
    /// tell.
    pub(super) fn tells(&self, start: &Start, text: &str, at: usize) -> Option<bool> {
        let Some(rest) = self.rest.get() else {
            // One thread builds it; the others don't wait.
            if self.asked.fetch_add(1, Relaxed) == WORTH_IT {
                self.build();
            }
            return None;
        };
        let (rest, _) = rest.as_ref()?;
        let from = Input::new(text).range(at..).earliest(true);
        if start.class.is_none() {
            return Some(rest.is_match(from));
        }
        // Mostly the first place tells, and then nothing need be read back for a start.
        if rest.is_match(from.clone().anchored(Anchored::Yes)) {
            return Some(true);
        }
        match rest.search(&from) {
            None => Some(false),
            Some(found) => start.fits(&text[..found.start()]).then_some(true),
        }
    }

    /// Builds it, if all such patterns of the request then take a sixteenth of what is left free at most;
    /// else so many searches later it is tried again.
    pub(super) fn build(&self) {
        let most = build::ceiling(self.written.len(), self.program);
        let mut held = Reservation::new(Arc::clone(&self.beside));
        let free = |more| self.beside.remaining().saturating_sub(more);
        let room = |more| self.beside.used() + more <= free(more) / 16;
        // Looked at first, so that nobody else is refused for it, and again with the charge made, so that
        // several at once don't pass on the same reading.
        if !room(most) || held.charge(most).is_err() || !room(0) {
            self.asked.store(0, Relaxed);
            return;
        }
        let built = self.without_run().and_then(|regex| {
            held.resize(regex.memory_usage() + super::OUTSIDE).ok()?;
            Some((regex, held))
        });
        let _ = self.rest.set(built);
    }

    /// All of the pattern but its first part; it takes no more than the whole.
    fn without_run(&self) -> Option<meta::Regex> {
        // What it takes was looked at for the whole.
        let read = read::read(
            &self.written,
            self.flags,
            false,
            0,
            &mut |_| Ok(()),
            &|| false,
        );
        let hir = read.ok()?.hir;
        let mut parts = Vec::new();
        parts_of(&hir, &mut parts);
        let rest = Hir::concat(parts.into_iter().skip(1).cloned().collect());
        build::library(&rest, false, self.program, true).ok()
    }

    #[cfg(test)]
    pub(super) fn written(&self) -> &str {
        &self.written
    }

    #[cfg(test)]
    pub(super) fn is_built(&self) -> bool {
        matches!(self.rest.get(), Some(Some(_)))
    }
}

/// What stands in every match, one after the other: the parts of `hir` and of its groups.
fn parts_of<'a>(hir: &'a Hir, parts: &mut Vec<&'a Hir>) {
    match hir.kind() {
        HirKind::Capture(group) => parts_of(&group.sub, parts),
        HirKind::Concat(all) => all.iter().for_each(|hir| parts_of(hir, parts)),
        _ => parts.push(hir),
    }
}

/// A run of one class and the fixed text after it, if the class holds all of that.
fn before_fixed<'a>(two: &[&'a Hir]) -> Option<(&'a Repetition, &'a ClassUnicode, &'a Literal)> {
    let [HirKind::Repetition(run), HirKind::Literal(text)] = [two[0].kind(), two[1].kind()] else {
        return None;
    };
    let mut repeated = Vec::new();
    parts_of(&run.sub, &mut repeated);
    let [repeated] = repeated[..] else {
        return None;
    };
    let HirKind::Class(Class::Unicode(class)) = repeated.kind() else {
        return None;
    };
    let held = |text: &str| text.chars().all(|c| holds(class, c));
    std::str::from_utf8(&text.0)
        .is_ok_and(held)
        .then_some((run, class, text))
}

/// Whether `c` is in `class`.
pub(super) fn holds(class: &ClassUnicode, c: char) -> bool {
    let ranges = class.ranges();
    let at = ranges.partition_point(|r| r.end() < c);
    ranges.get(at).is_some_and(|r| r.start() <= c)
}
