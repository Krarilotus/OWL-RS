//! From a pattern's text to its program, in stages that each stop at a limit, so that no text
//! makes a build hold more than [`ceiling`] or run on for long past a stop.
use std::collections::HashMap;

use regex_automata::meta;
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_syntax::ast::RepetitionRange::{Bounded, Exactly};
use regex_syntax::ast::{self, Ast, ClassSetItem, Flag, RepetitionKind};
use regex_syntax::hir::{
    self, Hir, HirKind, Look, literal::Extractor, translate::TranslatorBuilder,
};

use super::{PatternError, PatternLimit};

/// The ranges of all classes that [`ceiling`] covers, 32 bytes for each, and for each byte of the
/// text [`SPARE`] more. What is past them is reserved once it is counted, up to [`RANGES`].
const COVERED: usize = 1 << 17;
const RANGES: usize = 1 << 20;
const SPARE: usize = 16;
/// The characters whose cases are looked up, one by one, under the flag `i`: under a second.
const FOLDED: usize = 1 << 27;
/// The program, forwards; as much again backwards.
pub(super) const PROGRAM: usize = 1 << 20;
/// The program of a text built small first.
pub(super) const SMALL: usize = 1 << 17;
/// The fixed texts a search table is made of, in bytes. A table takes up to 2 KiB for each byte, and
/// one of more texts than this is slower than the search without it.
const TABLE: usize = 1 << 10;
/// A longer text gets no table, unless it is a list of words: to look for its fixed texts multiplies
/// out what is optional, up to seconds for a long one.
const AIDED: usize = 4 << 10;
/// A match of at most so many bytes makes no large table: the library takes 250 texts at most.
const SHORT_MATCH: usize = 8;
/// A text this short can't pass [`COVERED`] or [`FOLDED`], whatever its classes: none is counted.
pub(super) const SHORT: usize = 128;
/// What the tables one search fills may hold, forwards and backwards each: with less, a counted
/// class (`^\w{1,20}$`) is searched for without them.
pub(super) const LAZY: usize = 1 << 20;

/// The most that building a text of `len` bytes holds, its program within `program`: the classes,
/// the programs and a table at their limits, and the syntax trees, linear in the text. A fit, with
/// room to spare, to the most found in a search for the worst text. Were that wrong, the limit on
/// a text bounds what it is wrong by.
pub(super) fn ceiling(len: usize, program: usize) -> usize {
    (4 << 20) + 5 * program + (len << 10)
}

pub(super) struct Built {
    pub regex: meta::Regex,
    pub hir: Hir,
}

/// Builds `text`, its flags written in it, to a program of at most `program` bytes in each
/// direction, within [`ceiling`] and what it asks of `room`; `capture`: its groups are asked for.
pub(super) fn build(
    text: &str,
    capture: bool,
    program: usize,
    room: &mut dyn FnMut(usize) -> Result<(), PatternError>,
    stopped: &dyn Fn() -> bool,
) -> Result<Built, PatternError> {
    let tree = ast::parse::Parser::new()
        .parse(text)
        .map_err(|error| match error.kind() {
            ast::ErrorKind::NestLimitExceeded(_) => PatternError::Limit(PatternLimit::Nesting),
            _ => PatternError::Invalid,
        })?;
    let classes = Classes {
        text,
        flags: vec![(false, true)],
        ranges: 0,
        folded: 0,
        open: vec![Open::default()],
        seen: HashMap::new(),
        stopped,
    };
    if text.len() > SHORT {
        let ranges = ast::visit(&tree, classes)?;
        room(ranges.saturating_sub(COVERED + SPARE * text.len()) << 5)?;
    }
    let hir = TranslatorBuilder::new()
        .build()
        .translate(text, &tree)
        .map_err(|_| PatternError::Invalid)?;
    drop(tree);
    if stopped() {
        return Err(PatternError::Stopped);
    }
    let aided = text.len() <= AIDED || hir.properties().is_alternation_literal();
    let captures = match capture {
        true => WhichCaptures::All,
        false => WhichCaptures::Implicit,
    };
    let config = meta::Config::new()
        .nfa_size_limit(Some(program))
        .onepass_size_limit(Some(PROGRAM))
        .hybrid_cache_capacity(LAZY)
        // Its stack grows with the text and the groups, past what the tables of the others take.
        .backtrack(false)
        .auto_prefilter(aided && small_tables(&hir))
        .which_captures(captures);
    let regex = meta::Builder::new()
        .configure(config)
        .build_from_hir(&hir)
        .map_err(|error| match error.size_limit() {
            Some(_) => PatternError::Limit(PatternLimit::Program),
            None => PatternError::Invalid,
        })?;
    Ok(Built { regex, hir })
}

/// The states of the program forwards, with every group, as [`build`] has the library make it.
pub(super) fn states(hir: &Hir) -> usize {
    let config = thompson::NFA::config()
        .nfa_size_limit(Some(PROGRAM))
        .shrink(false)
        .which_captures(WhichCaptures::All);
    let made = thompson::Compiler::new()
        .configure(config)
        .build_from_hir(hir);
    made.map_or(PROGRAM, |made| made.states().len())
}

/// Whether every set of fixed texts the library may make a search table of is small: those the
/// pattern starts with, and those any part of its top level and what follows it start with.
fn small_tables(mut hir: &Hir) -> bool {
    // Of a pattern that only starts at a text's start it makes none, and those of a short match
    // are short.
    let matched = hir.properties();
    if matched.look_set_prefix().contains(Look::Start)
        || matched.maximum_len().is_some_and(|len| len <= SHORT_MATCH)
    {
        return true;
    }
    while let HirKind::Capture(group) = hir.kind() {
        hir = &group.sub;
    }
    let small = |hir: &Hir| {
        let texts = Extractor::new().extract(hir);
        let bytes = |texts: &[hir::literal::Literal]| texts.iter().map(|t| t.len()).sum::<usize>();
        texts.literals().map(|texts| bytes(texts) <= TABLE)
    };
    match hir.kind() {
        HirKind::Concat(parts) => {
            parts.len() <= 32
                && (0..parts.len()).all(|i| {
                    small(&parts[i]).is_none_or(|part| {
                        part && small(&Hir::concat(parts[i..].to_vec())) != Some(false)
                    })
                })
        }
        _ => small(hir) != Some(false),
    }
}

/// Counts what the classes of a syntax tree take once they are expanded, before they are: an
/// estimate, rather too high. Each with a name is expanded once here, by itself.
struct Classes<'a> {
    text: &'a str,
    /// Whether the flags `i` and `u` hold, in each open group.
    flags: Vec<(bool, bool)>,
    ranges: usize,
    folded: usize,
    /// Each open `[…]`, within one that stands for none.
    open: Vec<Open>,
    seen: HashMap<&'a str, (usize, usize)>,
    stopped: &'a dyn Fn() -> bool,
}

#[derive(Default)]
struct Open {
    /// Its characters, to look up, and the ranges their cases may add.
    characters: usize,
    cases: usize,
    /// Its ranges so far, but for those of classes with a name.
    listed: usize,
}

/// Whether the library makes a class of it; `None`: it makes nothing of it. `i`: that flag holds.
fn is_class(ast: &Ast, i: &mut bool) -> Option<bool> {
    let set = |flags: &ast::Flags, i| flags.flag_state(Flag::CaseInsensitive).unwrap_or(i);
    match ast {
        Ast::Empty(_) => None,
        Ast::Flags(flags) => {
            *i = set(&flags.flags, *i);
            None
        }
        Ast::Dot(_) | Ast::ClassUnicode(_) | Ast::ClassPerl(_) | Ast::ClassBracketed(_) => {
            Some(true)
        }
        Ast::Literal(_) => Some(*i),
        Ast::Group(group) if !group.is_capturing() => is_class(
            &group.ast,
            &mut group.flags().map_or(*i, |flags| set(flags, *i)),
        ),
        Ast::Repetition(of) => match (is_class(&of.ast, i), &of.op.kind) {
            (None, _) | (_, RepetitionKind::Range(Exactly(0) | Bounded(0, 0))) => None,
            (sub, RepetitionKind::Range(Exactly(1) | Bounded(1, 1))) => sub,
            _ => Some(false),
        },
        Ast::Concat(all) => {
            let mut parts = all.asts.iter().filter_map(|ast| is_class(ast, i));
            let first = parts.next()?;
            Some(first && parts.next().is_none())
        }
        // Of characters too, whatever the flag.
        Ast::Alternation(all) => {
            Some((all.asts.iter()).all(|ast| is_class(ast, &mut true) == Some(true)))
        }
        _ => Some(false),
    }
}

const ALL: usize = 0x11_0000;
/// The ranges that classes with a name join to, however many: 36 of the largest join to 736.
const NAMED: usize = 1 << 10;
/// The cases Unicode's simple folding knows, at most three of one character: folding a class adds
/// a range for each.
const CASES: usize = 3034;

impl Classes<'_> {
    fn flags(&mut self) -> &mut (bool, bool) {
        self.flags.last_mut().expect("the outermost")
    }

    fn set(&mut self, written: &ast::Flags) {
        let (i, u) = *self.flags();
        *self.flags() = (
            written.flag_state(Flag::CaseInsensitive).unwrap_or(i),
            written.flag_state(Flag::Unicode).unwrap_or(u),
        );
    }

    /// The ranges and characters of a class with a name.
    fn named(&mut self, span: ast::Span, class: Ast) -> Result<(usize, usize), PatternError> {
        // Without `u` it is of ASCII.
        if !self.flags().1 {
            return Ok((4, 128));
        }
        let written = &self.text[span.start.offset..span.end.offset];
        match self.seen.get(written) {
            Some(&seen) => Ok(seen),
            None if (self.stopped)() => Err(PatternError::Stopped),
            None => {
                let builder = TranslatorBuilder::new();
                let class = builder.build().translate(self.text, &class);
                let taken = match class.as_ref().map(Hir::kind) {
                    Ok(HirKind::Class(hir::Class::Unicode(class))) => (
                        class.ranges().len(),
                        class.iter().map(hir::ClassUnicodeRange::len).sum(),
                    ),
                    _ => (1, 1),
                };
                self.seen.insert(written, taken);
                Ok(taken)
            }
        }
    }

    fn property(&mut self, class: &ast::ClassUnicode) -> Result<(), PatternError> {
        let (ranges, characters) = self.named(class.span, Ast::class_unicode(class.clone()))?;
        // The cases are looked up before a class is negated.
        let looked_up = characters.abs_diff(ALL * usize::from(class.is_negated()));
        self.fold(looked_up, 3 * looked_up)?;
        self.join(0)?;
        self.class(ranges, characters, 3 * characters)
    }

    /// `\d`, `\s`, `\w` or an opposite: its cases are not looked up, but those of a `[…]` it stands
    /// in are. A digit or a space has none.
    fn perl(&mut self, class: &ast::ClassPerl) -> Result<(), PatternError> {
        let (ranges, characters) = self.named(class.span, Ast::class_perl(class.clone()))?;
        let cased = class.negated || class.kind == ast::ClassPerlKind::Word;
        self.join(0)?;
        self.class(ranges, characters, 3 * characters * usize::from(cased))
    }

    /// A class or an item of one: its ranges, its characters and their cases.
    fn class(&mut self, ranges: usize, chars: usize, cases: usize) -> Result<(), PatternError> {
        let open = self.open.last_mut().expect("the outermost");
        open.characters += chars;
        open.cases += cases;
        open.listed += usize::from(ranges == 1);
        self.ranges += ranges;
        self.within()
    }

    fn open(&mut self) -> Result<(), PatternError> {
        self.open.push(Open::default());
        Ok(())
    }

    /// Another class joins the open one. The library then goes through all ranges of both, which takes
    /// as long for each as to look up two characters.
    fn join(&mut self, listed: usize) -> Result<(), PatternError> {
        if let [_, .., open] = &mut self.open[..] {
            open.listed += listed;
            self.folded += 2 * (open.listed + NAMED);
        }
        self.within()
    }

    fn fold(&mut self, characters: usize, cases: usize) -> Result<(), PatternError> {
        if self.flags().0 {
            self.folded += characters.min(ALL);
            self.ranges += cases.min(CASES);
        }
        self.within()
    }

    fn within(&self) -> Result<(), PatternError> {
        match self.ranges <= RANGES + SPARE * self.text.len() && self.folded <= FOLDED {
            true => Ok(()),
            false => Err(PatternError::Limit(PatternLimit::Classes)),
        }
    }

    fn close(&mut self, negated: bool) -> Result<(), PatternError> {
        let open = self.open.pop().expect("opened");
        let (characters, cases) = (open.characters, open.cases);
        self.fold(characters, cases)?;
        let folded = cases.min(CASES) * usize::from(self.flags().0);
        self.join(open.listed + folded)?;
        match negated {
            true => self.class(1, ALL, CASES),
            false => self.class(1, characters.min(ALL), cases.min(CASES)),
        }
    }
}

impl ast::Visitor for Classes<'_> {
    type Output = usize;
    type Err = PatternError;

    fn finish(self) -> Result<usize, PatternError> {
        Ok(self.ranges)
    }

    fn visit_pre(&mut self, ast: &Ast) -> Result<(), PatternError> {
        match ast {
            Ast::ClassUnicode(c) => self.property(c),
            Ast::ClassPerl(c) => self.perl(c),
            Ast::ClassBracketed(_) => self.open(),
            // The library joins them to one class, up to the first that is none. Each has hardly more
            // ranges than bytes, but for classes with a name.
            Ast::Alternation(all) => {
                let (mut i, mut listed) = (self.flags().0, 0);
                let class = |ast: &&Ast| is_class(ast, &mut i) == Some(true);
                for ast in all.asts.iter().take_while(class) {
                    listed += ast.span().end.offset - ast.span().start.offset;
                    self.folded += 2 * (listed + NAMED);
                }
                self.within()
            }
            Ast::Flags(set) => {
                self.set(&set.flags);
                Ok(())
            }
            Ast::Group(group) => {
                let outer = *self.flags();
                self.flags.push(outer);
                group.flags().into_iter().for_each(|flags| self.set(flags));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn visit_post(&mut self, ast: &Ast) -> Result<(), PatternError> {
        match ast {
            Ast::ClassBracketed(c) => self.close(c.negated),
            Ast::Group(_) => {
                self.flags.pop();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), PatternError> {
        match item {
            ClassSetItem::Unicode(c) => self.property(c),
            ClassSetItem::Perl(c) => self.perl(c),
            ClassSetItem::Range(r) => {
                let characters = (r.end.c as usize + 1).saturating_sub(r.start.c as usize);
                self.class(1, characters, 3 * characters)
            }
            ClassSetItem::Bracketed(_) => self.open(),
            ClassSetItem::Literal(_) => self.class(1, 1, 3),
            ClassSetItem::Ascii(c) => {
                self.join(0)?;
                match c.negated && self.flags().1 {
                    true => self.class(5, ALL, CASES),
                    false => self.class(4, 128, 3 * 128),
                }
            }
            ClassSetItem::Empty(_) | ClassSetItem::Union(_) => Ok(()),
        }
    }

    fn visit_class_set_item_post(&mut self, item: &ClassSetItem) -> Result<(), PatternError> {
        match item {
            ClassSetItem::Bracketed(c) => self.close(c.negated),
            _ => Ok(()),
        }
    }

    fn visit_class_set_binary_op_post(
        &mut self,
        _: &ast::ClassSetBinaryOp,
    ) -> Result<(), PatternError> {
        // Both sides are folded again, and dropped.
        let sides = self.open.last().expect("opened").characters.min(2 * ALL);
        self.folded += sides * usize::from(self.flags().0);
        self.within()
    }
}
