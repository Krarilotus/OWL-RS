//! A pattern read into the library's form of it. The standard's language, which `nrese-xsd` reads, isn't the
//! library's: `[a-z-[aeiou]]`, `[a&&b]` and `\p{IsGreek}` mean something else there.
//!
//! The classes are worked out here, and each step is counted as it is made. The library would join
//! alternatives that are classes one by one, sorting all before it each time; it is given none to join.
use nrese_xsd::owl::xpath::{self, Build, CharSet, Flags, Look, Refused};
use regex_syntax::hir::{
    self, Capture, Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind, Repetition,
};

use nrese_rdf::vocab::xsd;
use nrese_sparql_syntax::algebra::{Expression, Function};

use super::fixed::holds;
use super::{PatternError, PatternLimit};

/// How deep the parts of a pattern may nest: the library's recursions follow it.
const DEEPEST: usize = 250;
/// The steps that a range costs in a pattern, and each time it is put in order or gone through.
const KEPT: usize = 1 << 6;
const SORTED: usize = 1 << 4;
/// The ranges of all classes whose place a build has reserved, 32 bytes for each, and for each byte of
/// the text [`SPARE`] more. What is past them is reserved as they come.
const COVERED: usize = 1 << 17;
const SPARE: usize = 16;

/// The flags of XPath's functions, each any number of times; none for another letter.
pub(super) fn flags(letters: &str) -> Option<Flags> {
    let mut flags = Flags::default();
    for letter in letters.chars() {
        match letter {
            'i' => flags.cases = true,
            'm' => flags.lines = true,
            's' => flags.all = true,
            'x' => flags.spaced = true,
            'q' => flags.literal = true,
            _ => return None,
        }
    }
    Some(flags)
}

pub(super) struct Read {
    pub hir: Hir,
    /// The groups of the pattern as it is written: in `(a){0}` too, which the library leaves out.
    pub groups: usize,
    /// Whether alternatives that begin alike were kept whole, for the choice between them.
    pub whole: bool,
}

/// Reads `text` within `work` steps, 0 for any number, and what it asks of `room`; `choice`: which of its
/// alternatives matches counts, not only whether one does.
pub(super) fn read(
    text: &str,
    flags: Flags,
    choice: bool,
    work: usize,
    room: &mut dyn FnMut(usize) -> Result<(), PatternError>,
    stopped: &dyn Fn() -> bool,
) -> Result<Read, PatternError> {
    let spare = SPARE * text.len();
    let mut reader = Reader {
        left: match work {
            0 => usize::MAX,
            work => work,
        },
        covered: COVERED + spare,
        ranges: 0,
        groups: 0,
        choice,
        whole: false,
        room,
        stopped,
    };
    let Node { hir, .. } = xpath::read(text, flags, DEEPEST, &mut reader)?;
    let (groups, whole) = (reader.groups, reader.whole);
    Ok(Read { hir, groups, whole })
}

/// The longest pattern that [`construct`] looks at, uncharged: it keeps nothing of what it reads.
const JUDGED: usize = 4 << 10;

/// What a pattern written in a query has that is refused by its name, whatever the rows: such a query is
/// told before it runs, so that no plan decides whether a row meets it.
fn construct(text: &str, letters: &str) -> Option<PatternError> {
    let none = text.len() > JUDGED || !text.contains(['\\', '[', '?', '+']);
    let flags = flags(letters).filter(|_| !none)?;
    let refused = xpath::read(text, flags, DEEPEST, &mut Judge).err()?;
    refused.0.map(PatternError::Construct)
}

/// Reads a pattern for what is refused by its name, and builds nothing.
struct Judge;

/// The name of what is refused, if it has one.
struct Judged(Option<&'static str>);

impl From<xpath::PatternError> for Judged {
    fn from(_: xpath::PatternError) -> Self {
        Self(None)
    }
}

impl Build for Judge {
    type Node = ();
    type Error = Judged;

    fn refused(&mut self, refused: Refused, _: usize) -> Judged {
        match refused {
            Refused::Construct(name) => Judged(Some(name)),
            Refused::Open(_) => Judged(None),
        }
    }

    fn work(&mut self, _: usize) -> Result<(), Judged> {
        Ok(())
    }

    fn class(&mut self, _: CharSet) -> Result<(), Judged> {
        Ok(())
    }

    fn concat(&mut self, _: Vec<()>) -> Result<(), Judged> {
        Ok(())
    }

    fn alternation(&mut self, _: Vec<()>) -> Result<(), Judged> {
        Ok(())
    }

    fn repeat(&mut self, (): (), _: u32, _: Option<u32>, _: bool) -> Result<(), Judged> {
        Ok(())
    }

    fn group(&mut self, (): (), _: u32, _: Option<String>) -> Result<(), Judged> {
        Ok(())
    }

    fn look(&mut self, _: Look) -> Result<(), Judged> {
        Ok(())
    }
}

/// Why the pattern that a `REGEX` or `REPLACE` is written with is refused by name, if it is.
pub(in crate::native) fn refused_as_written(expr: &Expression) -> Option<PatternError> {
    let (pattern, flags) = match expr {
        Expression::FunctionCall(Function::Regex, args) => (args.get(1), args.get(2)),
        Expression::FunctionCall(Function::Replace, args) => (args.get(1), args.get(3)),
        _ => return None,
    };
    let written = |arg: &'_ Expression| match arg {
        Expression::Literal(l) if l.language().is_none() && l.datatype() == xsd::STRING => {
            Some(l.value().to_owned())
        }
        _ => None,
    };
    let flags = flags.map_or(Some(String::new()), written)?;
    construct(&written(pattern?)?, &flags)
}

struct Reader<'a> {
    /// The steps left.
    left: usize,
    /// The ranges there is room for, and those of all classes so far.
    covered: usize,
    ranges: usize,
    groups: usize,
    choice: bool,
    whole: bool,
    room: &'a mut dyn FnMut(usize) -> Result<(), PatternError>,
    stopped: &'a dyn Fn() -> bool,
}

/// A part of a pattern, and how deep its own parts nest.
struct Node {
    hir: Hir,
    depth: usize,
}

impl Node {
    /// One that holds others, of which the deepest is `inner` deep.
    fn around(inner: usize, hir: Hir) -> Result<Self, PatternError> {
        match inner < DEEPEST {
            true => Ok(Self {
                hir,
                depth: inner + 1,
            }),
            false => Err(PatternError::Limit(PatternLimit::Nesting)),
        }
    }
}

/// The depth of the deepest, and all of them.
fn apart(nodes: Vec<Node>) -> (usize, Vec<Hir>) {
    let depth = nodes.iter().map(|node| node.depth).max().unwrap_or(0);
    (depth, nodes.into_iter().map(|node| node.hir).collect())
}

impl Reader<'_> {
    fn step(&mut self, steps: usize) -> Result<(), PatternError> {
        if (self.stopped)() {
            return Err(PatternError::Stopped);
        }
        let left = self.left.checked_sub(steps);
        self.left = left.ok_or(PatternError::Limit(PatternLimit::Work))?;
        Ok(())
    }

    /// Any one of `branches`: neighbours that are classes become one, since each takes one character and
    /// the same follows; and what all begin with is taken off them. Where the choice counts, only as far as
    /// that ends in one place: `a*(ab)|a*b` finds "ab" behind an `a` in "aab", `a*(?:(ab)|b)` its `b`.
    fn alternatives(&mut self, branches: Vec<Hir>) -> Result<Hir, PatternError> {
        let mut all: Vec<Hir> = Vec::with_capacity(branches.len());
        let mut run: Vec<ClassUnicodeRange> = Vec::new();
        for hir in branches {
            if let HirKind::Class(Class::Unicode(class)) = hir.kind() {
                run.extend_from_slice(class.ranges());
                continue;
            }
            all.extend(self.joined(&mut run)?);
            all.push(hir);
        }
        all.extend(self.joined(&mut run)?);
        let shared = shared(&all);
        let taken = match self.choice {
            true => (0..shared)
                .take_while(|&at| ends_in_one_place(&all, at))
                .count(),
            false => shared,
        };
        if taken == 0 {
            if shared > 0 {
                // The library takes off whatever all begin with: this one, which never matches, has no beginning.
                self.whole = true;
                all.push(Hir::fail());
            }
            return Ok(Hir::alternation(all));
        }
        let (mut front, mut rest) = (Vec::new(), Vec::with_capacity(all.len()));
        for hir in all {
            let HirKind::Concat(mut parts) = hir.into_kind() else {
                unreachable!("each has parts, or none are shared")
            };
            rest.push(Hir::concat(parts.split_off(taken)));
            if front.is_empty() {
                front = parts;
            }
        }
        front.push(self.alternatives(rest)?);
        Ok(Hir::concat(front))
    }

    /// The class of all ranges in `run`, if there are any.
    fn joined(&mut self, run: &mut Vec<ClassUnicodeRange>) -> Result<Option<Hir>, PatternError> {
        if run.is_empty() {
            return Ok(None);
        }
        self.step(SORTED * run.len())?;
        let class = ClassUnicode::new(std::mem::take(run));
        Ok(Some(Hir::class(Class::Unicode(class))))
    }
}

/// Whether what all of `branches` have as part `at` ends in one place, wherever it begins: it is steady by
/// itself, or a run of characters of which none can follow it.
fn ends_in_one_place(branches: &[Hir], at: usize) -> bool {
    let Some(shared) = part(&branches[0], at) else {
        return false;
    };
    if is_steady(shared) {
        return true;
    }
    let HirKind::Repetition(of) = shared.kind() else {
        return false;
    };
    only(&of.sub).is_some_and(|run| {
        let mut following = branches.iter().map(|branch| part(branch, at + 1));
        following.all(|next| next.is_some_and(|next| begins_apart(next, &run)))
    })
}

fn part(hir: &Hir, at: usize) -> Option<&Hir> {
    match hir.kind() {
        HirKind::Concat(parts) => parts.get(at),
        _ => None,
    }
}

/// Whether `hir` ends in one place at most, wherever it begins.
fn is_steady(hir: &Hir) -> bool {
    match hir.kind() {
        // However it matches, it ends where it begins.
        _ if hir.properties().maximum_len() == Some(0) => true,
        HirKind::Literal(_) | HirKind::Class(_) => true,
        HirKind::Repetition(of) => of.max == Some(of.min) && is_steady(&of.sub),
        HirKind::Concat(parts) => parts.iter().all(is_steady),
        _ => false,
    }
}

/// Whether `hir` begins with a character, and with none of `run`.
fn begins_apart(hir: &Hir, run: &ClassUnicode) -> bool {
    match hir.kind() {
        HirKind::Literal(text) => {
            let text = std::str::from_utf8(&text.0).ok();
            let first = text.and_then(|text| text.chars().next());
            first.is_some_and(|c| !holds(run, c))
        }
        HirKind::Class(Class::Unicode(class)) => {
            let mut both = class.clone();
            both.intersect(run);
            both.ranges().is_empty()
        }
        HirKind::Repetition(of) => of.min > 0 && begins_apart(&of.sub, run),
        HirKind::Capture(group) => begins_apart(&group.sub, run),
        HirKind::Concat(parts) => parts.first().is_some_and(|first| begins_apart(first, run)),
        HirKind::Alternation(all) => all.iter().all(|hir| begins_apart(hir, run)),
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(Class::Bytes(_)) => false,
    }
}

/// The characters of which `hir` is one.
fn only(hir: &Hir) -> Option<ClassUnicode> {
    match hir.kind() {
        HirKind::Class(Class::Unicode(class)) => Some(class.clone()),
        HirKind::Literal(text) => {
            let mut chars = std::str::from_utf8(&text.0).ok()?.chars();
            let c = chars.next().filter(|_| chars.next().is_none())?;
            Some(ClassUnicode::new([ClassUnicodeRange::new(c, c)]))
        }
        _ => None,
    }
}

/// How many parts all of `branches` begin with.
fn shared(branches: &[Hir]) -> usize {
    let parts = |hir: &Hir| match hir.kind() {
        HirKind::Concat(parts) => parts.len(),
        _ => 0,
    };
    let [first, others @ ..] = branches else {
        return 0;
    };
    if others.is_empty() {
        return 0;
    }
    others.iter().fold(parts(first), |shared, other| {
        let (HirKind::Concat(a), HirKind::Concat(b)) = (first.kind(), other.kind()) else {
            return 0;
        };
        let alike = a.iter().zip(b).take(shared);
        alike.take_while(|(a, b)| a == b).count()
    })
}

impl From<xpath::PatternError> for PatternError {
    fn from(_: xpath::PatternError) -> Self {
        Self::Invalid
    }
}

impl Build for Reader<'_> {
    type Node = Node;
    type Error = PatternError;

    fn refused(&mut self, refused: Refused, _: usize) -> PatternError {
        match refused {
            Refused::Open(_) => PatternError::Limit(PatternLimit::Nesting),
            Refused::Construct(name) => PatternError::Construct(name),
        }
    }

    fn work(&mut self, ranges: usize) -> Result<(), PatternError> {
        self.step(SORTED * ranges)
    }

    fn class(&mut self, set: CharSet) -> Result<Node, PatternError> {
        let ranges = Vec::from_iter(set.chars().map(|(a, b)| ClassUnicodeRange::new(a, b)));
        // A character is no class, but asks for a stop: a text may have many.
        let single = matches!(ranges[..], [one] if one.start() == one.end());
        self.step(if single { 0 } else { KEPT * ranges.len() })?;
        self.ranges += ranges.len();
        if self.ranges > self.covered {
            // By an eighth more, so that few are asked for.
            let more = self.ranges + self.ranges / 8 - self.covered;
            self.covered += more;
            (self.room)(more << 5)?;
        }
        let hir = Hir::class(Class::Unicode(ClassUnicode::new(ranges)));
        Ok(Node { hir, depth: 0 })
    }

    fn concat(&mut self, parts: Vec<Node>) -> Result<Node, PatternError> {
        let (depth, parts) = apart(parts);
        Node::around(depth, Hir::concat(parts))
    }

    fn alternation(&mut self, branches: Vec<Node>) -> Result<Node, PatternError> {
        let (depth, branches) = apart(branches);
        Node::around(depth, self.alternatives(branches)?)
    }

    fn repeat(
        &mut self,
        node: Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    ) -> Result<Node, PatternError> {
        let sub = Box::new(node.hir);
        let hir = Hir::repetition(Repetition {
            min,
            max,
            greedy,
            sub,
        });
        Node::around(node.depth, hir)
    }

    fn group(
        &mut self,
        node: Node,
        number: u32,
        name: Option<String>,
    ) -> Result<Node, PatternError> {
        self.groups = self.groups.max(number as usize);
        let hir = Hir::capture(Capture {
            index: number,
            name: name.map(String::into_boxed_str),
            sub: Box::new(node.hir),
        });
        Node::around(node.depth, hir)
    }

    fn look(&mut self, look: Look) -> Result<Node, PatternError> {
        let hir = Hir::look(match look {
            Look::Start => hir::Look::Start,
            Look::End => hir::Look::End,
            Look::LineStart => hir::Look::StartLF,
            Look::LineEnd => hir::Look::EndLF,
            Look::Word => hir::Look::WordUnicode,
            Look::NotWord => hir::Look::WordUnicodeNegate,
        });
        Ok(Node { hir, depth: 0 })
    }
}
