//! The regular expressions of XML Schema 1.1 Part 2 (Appendix G), and XPath's, which add to them.
//!
//! What `xsd:pattern` takes matches a whole string (there are no anchors: `^` and `$` are
//! ordinary characters), classes subtract (`[a-z-[aeiou]]`), and `\i`, `\c`, `\p{…}` name
//! XML's and Unicode's classes. XPath's functions (F&O §7.6.1, and with them SPARQL's `REGEX`
//! and `REPLACE` and `sh:pattern`) add anchors, groups that are numbered or not, reluctant
//! quantifiers and flags.

mod classes;

use std::collections::{HashMap, HashSet};

use super::chars::CharSet;
use super::tree::{Ast, Tree};

/// Why a pattern isn't a regular expression.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not an XML Schema regular expression at character {at}: {message}")]
pub struct PatternError {
    pub at: usize,
    pub message: String,
}

/// What an expression has that isn't read, though it is no mistake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// More groups or classes open at once than the reading allows.
    Open(usize),
    /// By its name: no search here can do it, or others read it in more than one way.
    Construct(&'static str),
}

/// A place in a text that takes no character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Start,
    End,
    LineStart,
    LineEnd,
    Word,
    NotWord,
}

/// What is made of an expression while it is read, part by part.
pub trait Build {
    type Node;
    type Error: From<PatternError>;

    /// What stands at character `at` isn't read.
    fn refused(&mut self, refused: Refused, at: usize) -> Self::Error;
    /// Before `ranges` ranges of characters are put in order or gone through.
    fn work(&mut self, ranges: usize) -> Result<(), Self::Error>;
    /// One character of `set`.
    fn class(&mut self, set: CharSet) -> Result<Self::Node, Self::Error>;
    /// Each in turn: none, or two and more.
    fn concat(&mut self, parts: Vec<Self::Node>) -> Result<Self::Node, Self::Error>;
    /// Any one of two and more, the first before the others.
    fn alternation(&mut self, branches: Vec<Self::Node>) -> Result<Self::Node, Self::Error>;
    /// Between `min` and `max` (`None`: unbounded) times.
    fn repeat(
        &mut self,
        node: Self::Node,
        min: u32,
        max: Option<u32>,
        greedy: bool,
    ) -> Result<Self::Node, Self::Error>;
    /// The group of that number, from 1.
    fn group(
        &mut self,
        node: Self::Node,
        number: u32,
        name: Option<String>,
    ) -> Result<Self::Node, Self::Error>;
    fn look(&mut self, look: Look) -> Result<Self::Node, Self::Error>;
}

/// The flags of XPath's functions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    /// `i`: a character or a range stands for its other cases too.
    pub cases: bool,
    /// `m`: `^` and `$` match at each line.
    pub lines: bool,
    /// `s`: `.` is every character.
    pub all: bool,
    /// `x`: blanks outside of classes don't count.
    pub spaced: bool,
    /// `q`: the expression is a text.
    pub literal: bool,
}

/// The most groups, or classes, open at once, the one being read included. The automaton's
/// states have the same bound (`dfa`).
const MAX_OPEN: usize = 1 << 16;

/// Reads an expression of XML Schema.
pub(crate) fn parse(pattern: &str) -> Result<Ast, PatternError> {
    Parser::new(pattern.chars().collect(), &mut Tree, None, MAX_OPEN).whole()
}

/// Reads an expression of XPath's functions, with at most `open` groups open at once. Beyond the
/// standard it reads what others read alike: `\b`, `\B`, `\A`, `\z`, `\a`, `\f`, `\xHH`, `\uHHHH`,
/// an escaped sign of ASCII, `}` and `]` by themselves, a property that only Unicode names, named
/// groups, and the flags `i`, `m` and `s` within the expression.
pub fn read<B: Build>(
    pattern: &str,
    flags: Flags,
    open: usize,
    build: &mut B,
) -> Result<B::Node, B::Error> {
    let chars = match flags.spaced && !flags.literal {
        true => without_blanks(pattern),
        false => pattern.chars().collect(),
    };
    Parser::new(chars, build, Some(flags), open).whole()
}

/// The characters of `pattern` but the blanks outside of classes. They go before anything is read:
/// `\ s` is `\s`.
fn without_blanks(pattern: &str) -> Vec<char> {
    let (mut open, mut escaped) = (0_usize, false);
    let kept = |c: &char| {
        if open == 0 && matches!(c, '\t' | '\n' | '\r' | ' ') {
            return false;
        }
        match c {
            _ if escaped => {}
            '[' => open += 1,
            ']' => open = open.saturating_sub(1),
            _ => {}
        }
        escaped = !escaped && *c == '\\';
        true
    };
    pattern.chars().filter(kept).collect()
}

struct Parser<'b, B> {
    chars: Vec<char>,
    at: usize,
    build: &'b mut B,
    /// Whether it reads XPath's expressions, and the flags where it stands.
    xpath: bool,
    flags: Flags,
    /// The most groups, or classes, open at once.
    open: usize,
    /// The groups numbered so far, and the names given.
    groups: u32,
    names: HashSet<String>,
    /// Every character there is.
    all: CharSet,
    /// The classes named so far, as they were written after `\`.
    named: HashMap<String, CharSet>,
}

/// An open group: its branches so far, and the pieces of the one being read.
struct Group<N> {
    branches: Vec<N>,
    pieces: Vec<N>,
    number: Number,
    /// The flags where it began, which hold again behind it.
    outside: Flags,
}

impl<N> Group<N> {
    fn new(number: Number, outside: Flags) -> Self {
        Self {
            branches: Vec::new(),
            pieces: Vec::new(),
            number,
            outside,
        }
    }
}

impl<'b, B: Build> Parser<'b, B> {
    fn new(chars: Vec<char>, build: &'b mut B, flags: Option<Flags>, open: usize) -> Self {
        Self {
            chars,
            at: 0,
            build,
            xpath: flags.is_some(),
            flags: flags.unwrap_or_default(),
            open,
            groups: 0,
            names: HashSet::new(),
            all: match flags {
                Some(_) => CharSet::unicode(),
                None => CharSet::all(),
            },
            named: HashMap::new(),
        }
    }

    fn whole(mut self) -> Result<B::Node, B::Error> {
        let node = self.expression()?;
        match self.peek() {
            None => Ok(node),
            Some(c) => Err(self.error(format!("unexpected {c:?}"))),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(c)
    }

    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn error(&self, message: impl Into<String>) -> B::Error {
        B::Error::from(PatternError {
            at: self.at,
            message: message.into(),
        })
    }

    fn construct(&mut self, name: &'static str) -> B::Error {
        self.build.refused(Refused::Construct(name), self.at)
    }

    /// `regExp ::= branch ( '|' branch )*`, `branch ::= piece*`, `piece ::= atom quantifier?`,
    /// and among the atoms `'(' regExp ')'`: the groups open here are in a list.
    fn expression(&mut self) -> Result<B::Node, B::Error> {
        let mut outer: Vec<Group<B::Node>> = Vec::new();
        let mut group = Group::new(None, self.flags);
        while let Some(c) = self.peek() {
            if self.flags.literal {
                let atom = self.character(c)?;
                self.at += 1;
                group.pieces.push(atom);
                continue;
            }
            let atom = match c {
                '|' => {
                    self.at += 1;
                    self.end_branch(&mut group)?;
                    continue;
                }
                '(' => {
                    self.room(outer.len())?;
                    self.at += 1;
                    let outside = self.flags;
                    if let Opened::Group(number) = self.opened()? {
                        outer.push(std::mem::replace(&mut group, Group::new(number, outside)));
                    }
                    continue;
                }
                ')' => {
                    let Some(around) = outer.pop() else {
                        break;
                    };
                    self.at += 1;
                    self.end(std::mem::replace(&mut group, around))?
                }
                _ => self.atom()?,
            };
            let piece = self.quantified(atom)?;
            group.pieces.push(piece);
        }
        if !outer.is_empty() {
            return Err(self.error("unclosed '('"));
        }
        self.end(group)
    }

    fn end_branch(&mut self, group: &mut Group<B::Node>) -> Result<(), B::Error> {
        let mut pieces = std::mem::take(&mut group.pieces);
        let branch = match pieces.pop() {
            Some(only) if pieces.is_empty() => only,
            last => {
                pieces.extend(last);
                self.build.concat(pieces)?
            }
        };
        group.branches.push(branch);
        Ok(())
    }

    fn end(&mut self, mut group: Group<B::Node>) -> Result<B::Node, B::Error> {
        self.end_branch(&mut group)?;
        self.flags = group.outside;
        let node = match group.branches.pop() {
            Some(only) if group.branches.is_empty() => only,
            last => {
                group.branches.extend(last);
                self.build.alternation(group.branches)?
            }
        };
        match group.number {
            Some((number, name)) => self.build.group(node, number, name),
            None => Ok(node),
        }
    }

    /// Whether one more may be open beside `open`.
    fn room(&mut self, open: usize) -> Result<(), B::Error> {
        if open == self.open {
            return Err(self.build.refused(Refused::Open(self.open), self.at));
        }
        Ok(())
    }

    /// After `(`: what begins there.
    fn opened(&mut self) -> Result<Opened, B::Error> {
        if !self.xpath {
            return Ok(Opened::Group(None));
        }
        let mut name = None;
        if self.eat('?') {
            match (self.peek(), self.peek_at(1)) {
                (Some(':'), _) => {
                    self.at += 1;
                    return Ok(Opened::Group(None));
                }
                (Some('=' | '!'), _) | (Some('<'), Some('=' | '!')) => {
                    return Err(self.construct("a look-around (such as '(?=')"));
                }
                (Some('<'), _) => self.at += 1,
                (Some('P'), Some('<')) => self.at += 2,
                _ => return self.set_flags(),
            }
            name = Some(self.name()?);
        }
        self.groups += 1;
        Ok(Opened::Group(Some((self.groups, name))))
    }

    /// `name>` of a group.
    fn name(&mut self) -> Result<String, B::Error> {
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_') {
            self.at += 1;
        }
        let name: String = self.chars[from..self.at].iter().collect();
        if name.is_empty() || !self.eat('>') {
            return Err(self.error("a group's name is of letters, digits and '_', before a '>'"));
        }
        if !self.names.insert(name.clone()) {
            return Err(self.error(format!("two groups are named {name:?}")));
        }
        Ok(name)
    }

    /// `flags)` or `flags:` after `(?`, those behind a `-` switched off.
    fn set_flags(&mut self) -> Result<Opened, B::Error> {
        let (mut on, mut any) = (true, false);
        loop {
            match self.next() {
                Some('i') => self.flags.cases = on,
                Some('m') => self.flags.lines = on,
                Some('s') => self.flags.all = on,
                Some('-') if on => {
                    (on, any) = (false, false);
                    continue;
                }
                Some(')') if any => return Ok(Opened::Flags),
                Some(':') if any => return Ok(Opened::Group(None)),
                Some('x' | 'u' | 'U' | 'R' | 'd') => {
                    return Err(self.construct("a flag other than 'i', 'm' and 's' in '(?…)'"));
                }
                _ => return Err(self.error("no group begins with '(?' and this")),
            }
            any = true;
        }
    }

    /// `quantifier ::= [?*+] | ( '{' quantity '}' )`, and in XPath a `?` behind it.
    fn quantified(&mut self, atom: B::Node) -> Result<B::Node, B::Error> {
        let (min, max) = match self.peek() {
            Some('?') => (0, Some(1)),
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('{') => self.quantity()?,
            _ => return Ok(atom),
        };
        // Its last character.
        self.at += 1;
        let greedy = !(self.xpath && self.eat('?'));
        if self.xpath && self.peek() == Some('+') {
            return Err(self.construct("a possessive quantifier (such as '*+')"));
        }
        self.build.repeat(atom, min, max, greedy)
    }

    /// `'{' quantity`, up to the `}`.
    fn quantity(&mut self) -> Result<(u32, Option<u32>), B::Error> {
        self.at += 1;
        let min = self.number()?;
        let max = match self.eat(',') {
            true if self.peek() == Some('}') => None,
            true => Some(self.number()?),
            false => Some(min),
        };
        if self.peek() != Some('}') {
            return Err(self.error("a quantity ends with '}'"));
        }
        if max.is_some_and(|m| m < min) {
            self.at += 1;
            return Err(self.error(format!("{{{min},{max:?}}} is empty")));
        }
        Ok((min, max))
    }

    fn number(&mut self) -> Result<u32, B::Error> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        let digits: String = self.chars[start..self.at].iter().collect();
        digits
            .parse()
            .map_err(|_| self.error("a quantity is a number"))
    }

    /// `atom ::= NormalChar | charClass`, and a group, which [`Self::expression`] reads.
    fn atom(&mut self) -> Result<B::Node, B::Error> {
        let Some(c) = self.next() else {
            return Err(self.error("an atom expected"));
        };
        match c {
            '[' => {
                let set = self.class_expression()?;
                self.build.class(set)
            }
            '.' if !self.xpath => self.build.class(CharSet::dot()),
            // F&O of 2007, which SPARQL 1.1 names: every character but a newline.
            '.' if self.flags.all => self.build.class(self.all.clone()),
            '.' => {
                let newline = CharSet::single('\n');
                self.build.class(self.all.minus(&newline))
            }
            '^' if self.xpath => self.build.look(match self.flags.lines {
                true => Look::LineStart,
                false => Look::Start,
            }),
            '$' if self.xpath => self.build.look(match self.flags.lines {
                true => Look::LineEnd,
                false => Look::End,
            }),
            '\\' => match self.escape()? {
                Escape::Char(c) => self.character(c),
                Escape::Set(set) => self.build.class(set),
                Escape::Look(look) => self.build.look(look),
            },
            '}' | ']' if self.xpath => self.character(c),
            '?' | '*' | '+' | '{' | '}' | ']' => {
                self.at -= 1;
                Err(self.error(format!("{c:?} must be escaped")))
            }
            c => self.character(c),
        }
    }

    /// The character `c`, or one of its cases.
    fn character(&mut self, c: char) -> Result<B::Node, B::Error> {
        let set = CharSet::of([(u32::from(c), u32::from(c))]).intersection(&self.all);
        self.build.class(match self.flags.cases {
            true => set.with_cases(),
            false => set,
        })
    }
}

/// The number of a group and its name, if it has them.
type Number = Option<(u32, Option<String>)>;

enum Opened {
    /// Flags for the rest of the group around.
    Flags,
    Group(Number),
}

enum Escape {
    Char(char),
    Set(CharSet),
    Look(Look),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grammar_reads_and_refuses() {
        for ok in [
            "",
            "a(b|c)",
            "[0-9]{3}-[0-9]{4}",
            "[a-z-[aeiou]]+",
            r"\p{Lu}\P{IsBasicLatin}*",
            r"[\i-[:]][\c-[:]]*",
            "x{2,}y{0,3}",
            "^$",
            "[-a]",
            "[a-]",
            r"\.\?\*\+\(\)\{\}\[\]\-\^\\\|",
            "a|",
            "()",
        ] {
            assert!(parse(ok).is_ok(), "{ok:?}: {:?}", parse(ok));
        }
        for bad in [
            "(",
            ")",
            "[",
            "[]",
            "a{2,1}",
            "*a",
            "a{x}",
            r"\q",
            r"\p{Nope}",
            "[z-a]",
            "]",
            "a{",
            "[a-[b]c]",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn classes_subtract_and_negate() {
        let repeated = parse("[a-z-[aeiou]]+").unwrap();
        let Ast::Repeat(inner, 1, None) = &repeated else {
            panic!()
        };
        let Ast::Class(set) = &**inner else { panic!() };
        assert_eq!(set.len(), 21);
        assert!(!set.contains('e') && set.contains('b'));
        let negated = parse("[^a-z]").unwrap();
        let Ast::Class(set) = &negated else { panic!() };
        assert!(!set.contains('q') && set.contains('Q'));
    }

    /// Spec ([`PatternError`]): a mistake is told with the number of characters read before it.
    #[test]
    fn a_mistake_is_told_with_its_place() {
        let open = "(".repeat(MAX_OPEN + 1);
        let classes = "[a-".repeat(MAX_OPEN + 1);
        for (text, at) in [
            ("a{2,1}", 6),
            ("a{x}", 2),
            ("ab)", 2),
            (r"ab\q", 3),
            ("[z-a]", 4),
            (open.as_str(), MAX_OPEN),
            (classes.as_str(), 3 * MAX_OPEN + 1),
        ] {
            let error = parse(text).unwrap_err();
            assert_eq!(error.at, at, "{error}");
        }
    }

    /// Spec (XML 1.0, `Char`): no string has a control character but tab and the line ends, so no class of an
    /// `xsd:pattern` holds one, however it is written.
    #[test]
    fn a_class_is_within_the_characters_of_xml() {
        for text in [
            r"\p{C}",
            r"\P{L}",
            "[^a]",
            r"[\p{Cc}]",
            r"\p{IsBasicLatin}",
            r"\D",
            ".",
        ] {
            let Ast::Class(set) = &parse(text).unwrap() else {
                panic!("{text}");
            };
            assert!(
                !set.contains('\u{1}') && !set.contains('\u{FFFE}'),
                "{text}"
            );
            assert_eq!(*set, set.intersection(&CharSet::all()), "{text}");
        }
    }

    /// Spec (F&O 3.1, 5.6.2, the flag `x`): blanks go before the expression is read, but not those within a
    /// class: "hello\ sworld" is "hello\sworld".
    #[test]
    fn blanks_go_but_in_a_class() {
        for (written, read) in [
            ("hello world", "helloworld"),
            ("hello[ ]world", "hello[ ]world"),
            ("hello\\ sworld", "hello\\sworld"),
            ("a [b [ ] ] c", "a[b [ ] ]c"),
            ("\\[ a ] # b", "\\[a]#b"),
            ("[ \\] ] a\t\n\r", "[ \\] ]a"),
        ] {
            assert_eq!(without_blanks(written).iter().collect::<String>(), read);
        }
    }

    /// Spec: a class holds what its parts hold, however many there are and however often one is named.
    #[test]
    fn a_class_of_many_parts_holds_what_they_hold() {
        let class = |text: &str| match &parse(text) {
            Ok(Ast::Class(set)) => set.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(class(&format!("[{}]", r"\w".repeat(1 << 10))), class(r"\w"));
        assert_eq!(
            class(&format!("[-{}]", r"\w\W".repeat(1 << 6))),
            CharSet::all()
        );
        // Every other letter from U+4E00 on, the last first, and then the ones between.
        let letters = |first: u32| {
            let all = (first..first + (1 << 13)).step_by(2);
            all.rev().filter_map(char::from_u32).collect::<String>()
        };
        let half = class(&format!("[{}]", letters(0x4E00)));
        assert_eq!(half.ranges().len(), 1 << 12);
        let whole = class(&format!("[{}{}]", letters(0x4E00), letters(0x4E01)));
        assert_eq!(whole.ranges(), [(0x4E00, 0x4E00 + (1 << 13) - 1)]);
    }

    /// Spec ([`MAX_OPEN`]): that many groups, or classes, are read, and one more is refused.
    #[test]
    fn groups_and_classes_are_read_up_to_the_bound() {
        let groups = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        let classes = |n: usize| format!("{}[a]{}", "[a-".repeat(n - 1), "]".repeat(n - 1));
        assert!(parse(&groups(MAX_OPEN)).is_ok());
        assert!(parse(&groups(MAX_OPEN + 1)).is_err());
        assert!(parse(&classes(MAX_OPEN)).is_ok());
        assert!(parse(&classes(MAX_OPEN + 1)).is_err());
    }
}
