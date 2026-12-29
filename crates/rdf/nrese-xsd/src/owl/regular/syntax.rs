//! The regular expressions of XML Schema 1.1 Part 2 (Appendix G): what `xsd:pattern`
//! takes. A pattern matches a whole string (there are no anchors: `^` and `$` are
//! ordinary characters), classes subtract (`[a-z-[aeiou]]`), and `\i`, `\c`, `\p{…}` name
//! XML's and Unicode's classes.

use super::chars::CharSet;

/// A parsed expression.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ast {
    /// One character of a set.
    Class(CharSet),
    /// Each in turn (none: the empty string).
    Concat(Vec<Ast>),
    /// Any one of them.
    Alt(Vec<Ast>),
    /// Between `min` and `max` (`None`: unbounded) times.
    Repeat(Box<Ast>, u32, Option<u32>),
}

impl Ast {
    /// Moves its operands to `out`.
    fn take_operands(&mut self, out: &mut Vec<Ast>) {
        match self {
            Ast::Class(_) => {}
            Ast::Concat(parts) | Ast::Alt(parts) => out.append(parts),
            Ast::Repeat(inner, ..) => {
                out.push(std::mem::replace(&mut **inner, Ast::Concat(Vec::new())));
            }
        }
    }
}

/// Its parts are freed from a list.
impl Drop for Ast {
    fn drop(&mut self) {
        let mut parts = Vec::new();
        self.take_operands(&mut parts);
        while let Some(mut part) = parts.pop() {
            part.take_operands(&mut parts);
        }
    }
}

/// Why a pattern isn't a regular expression of XML Schema.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not an XML Schema regular expression at character {at}: {message}")]
pub struct PatternError {
    pub at: usize,
    pub message: String,
}

/// The most groups, or classes, open at once, the one being read included. The automaton's
/// states have the same bound (`dfa`).
const MAX_OPEN: usize = 1 << 16;

/// The ranges a class collects before it first joins them.
const RANGES: usize = 1 << 12;

pub(crate) fn parse(pattern: &str) -> Result<Ast, PatternError> {
    let mut p = Parser {
        chars: pattern.chars().collect(),
        at: 0,
    };
    let ast = p.expression()?;
    match p.peek() {
        None => Ok(ast),
        Some(c) => Err(p.error(format!("unexpected {c:?}"))),
    }
}

struct Parser {
    chars: Vec<char>,
    at: usize,
}

/// An open group: its branches so far, and the pieces of the one being read.
#[derive(Default)]
struct Group {
    branches: Vec<Ast>,
    pieces: Vec<Ast>,
}

impl Group {
    fn end_branch(&mut self) {
        let pieces = std::mem::take(&mut self.pieces);
        self.branches.push(joined(pieces, Ast::Concat));
    }

    fn end(mut self) -> Ast {
        self.end_branch();
        joined(self.branches, Ast::Alt)
    }
}

/// The only one of `parts`, or `many` of them.
fn joined(mut parts: Vec<Ast>, many: fn(Vec<Ast>) -> Ast) -> Ast {
    match parts.pop() {
        Some(only) if parts.is_empty() => only,
        last => {
            parts.extend(last);
            many(parts)
        }
    }
}

impl Parser {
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

    fn error(&self, message: String) -> PatternError {
        PatternError {
            at: self.at,
            message,
        }
    }

    /// `regExp ::= branch ( '|' branch )*`, `branch ::= piece*`, `piece ::= atom quantifier?`,
    /// and among the atoms `'(' regExp ')'`: the groups open here are in a list.
    fn expression(&mut self) -> Result<Ast, PatternError> {
        let mut outer: Vec<Group> = Vec::new();
        let mut group = Group::default();
        while let Some(c) = self.peek() {
            let atom = match c {
                '|' => {
                    self.at += 1;
                    group.end_branch();
                    continue;
                }
                '(' => {
                    self.room(outer.len())?;
                    self.at += 1;
                    outer.push(std::mem::take(&mut group));
                    continue;
                }
                ')' => {
                    let Some(around) = outer.pop() else {
                        break;
                    };
                    self.at += 1;
                    std::mem::replace(&mut group, around).end()
                }
                _ => self.atom()?,
            };
            let piece = self.quantified(atom)?;
            group.pieces.push(piece);
        }
        if !outer.is_empty() {
            return Err(self.error("unclosed '('".into()));
        }
        Ok(group.end())
    }

    /// Whether one more may be open beside `open`.
    fn room(&self, open: usize) -> Result<(), PatternError> {
        if open == MAX_OPEN {
            return Err(self.error(format!("more than {MAX_OPEN} are open")));
        }
        Ok(())
    }

    /// `quantifier ::= [?*+] | ( '{' quantity '}' )`.
    fn quantified(&mut self, atom: Ast) -> Result<Ast, PatternError> {
        let (min, max) = match self.peek() {
            Some('?') => (0, Some(1)),
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('{') => {
                self.at += 1;
                let min = self.number()?;
                let max = if self.eat(',') {
                    if self.peek() == Some('}') {
                        None
                    } else {
                        Some(self.number()?)
                    }
                } else {
                    Some(min)
                };
                if !self.eat('}') {
                    return Err(self.error("a quantity ends with '}'".into()));
                }
                if max.is_some_and(|m| m < min) {
                    return Err(self.error(format!("{{{min},{max:?}}} is empty")));
                }
                return Ok(Ast::Repeat(Box::new(atom), min, max));
            }
            _ => return Ok(atom),
        };
        self.at += 1;
        Ok(Ast::Repeat(Box::new(atom), min, max))
    }

    fn number(&mut self) -> Result<u32, PatternError> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        let digits: String = self.chars[start..self.at].iter().collect();
        digits
            .parse()
            .map_err(|_| self.error("a quantity is a number".into()))
    }

    /// `atom ::= NormalChar | charClass`, and a group, which [`Self::expression`] reads.
    fn atom(&mut self) -> Result<Ast, PatternError> {
        let Some(c) = self.next() else {
            return Err(self.error("an atom expected".into()));
        };
        Ok(match c {
            '[' => Ast::Class(self.class_expression()?),
            '.' => Ast::Class(CharSet::dot()),
            '\\' => Ast::Class(self.escape()?.into_set()),
            '?' | '*' | '+' | '{' | '}' | ']' => {
                self.at -= 1;
                return Err(self.error(format!("{c:?} must be escaped")));
            }
            c => Ast::Class(CharSet::single(c)),
        })
    }

    /// After `\`: a single character, or a class.
    fn escape(&mut self) -> Result<Escape, PatternError> {
        let Some(c) = self.next() else {
            return Err(self.error("a '\\' ends the pattern".into()));
        };
        Ok(match c {
            'n' => Escape::Char('\n'),
            'r' => Escape::Char('\r'),
            't' => Escape::Char('\t'),
            '\\' | '|' | '.' | '?' | '*' | '+' | '(' | ')' | '{' | '}' | '-' | '[' | ']' | '^'
            | '$' => Escape::Char(c),
            's' => Escape::Set(CharSet::space()),
            'S' => Escape::Set(CharSet::space().complement()),
            'i' => Escape::Set(CharSet::name_start()),
            'I' => Escape::Set(CharSet::name_start().complement()),
            'c' => Escape::Set(CharSet::name_char()),
            'C' => Escape::Set(CharSet::name_char().complement()),
            'd' => Escape::Set(CharSet::digit()),
            'D' => Escape::Set(CharSet::digit().complement()),
            'w' => Escape::Set(CharSet::word()),
            'W' => Escape::Set(CharSet::word().complement()),
            'p' | 'P' => {
                if !self.eat('{') {
                    return Err(self.error("\\p takes {name}".into()));
                }
                let start = self.at;
                while self.peek().is_some_and(|c| c != '}') {
                    self.at += 1;
                }
                let name: String = self.chars[start..self.at].iter().collect();
                if !self.eat('}') {
                    return Err(self.error("unclosed \\p{".into()));
                }
                let set = CharSet::property(&name)
                    .ok_or_else(|| self.error(format!("unknown property {name:?}")))?;
                Escape::Set(if c == 'p' { set } else { set.complement() })
            }
            c => {
                self.at -= 1;
                return Err(self.error(format!("unknown escape \\{c}")));
            }
        })
    }

    /// After `[`: `charGroup ']'`, where `charGroup ::= ( posCharGroup | negCharGroup )
    /// ( '-' charClassExpr )?`. The classes that wait for what they subtract are in a list.
    fn class_expression(&mut self) -> Result<CharSet, PatternError> {
        let mut outer: Vec<CharSet> = Vec::new();
        let mut set = loop {
            let (set, subtracts) = self.group()?;
            if !subtracts {
                break set;
            }
            outer.push(set);
            self.room(outer.len())?;
        };
        while let Some(around) = outer.pop() {
            if !self.eat(']') {
                return Err(self.error("a subtraction ends the class".into()));
            }
            set = around.minus(&set);
        }
        Ok(set)
    }

    /// `posCharGroup | negCharGroup`, up to the `]` that ends the class or, where one is
    /// subtracted from it (`true`), past the `-[` that starts it.
    fn group(&mut self) -> Result<(CharSet, bool), PatternError> {
        let negated = self.eat('^');
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        let mut most = RANGES;
        let mut first = true;
        let subtracts = loop {
            match self.peek() {
                None => return Err(self.error("unclosed '['".into())),
                Some(']') if !first => {
                    self.at += 1;
                    break false;
                }
                Some('-') if self.peek_at(1) == Some('[') && !first => {
                    self.at += 2;
                    break true;
                }
                _ => {}
            }
            first = false;
            let from = match self.next() {
                Some('\\') => match self.escape()? {
                    Escape::Char(c) => c,
                    Escape::Set(s) => {
                        ranges.extend(s.ranges());
                        // Many may name the same characters.
                        if ranges.len() > most {
                            ranges = CharSet::from_ranges(ranges).into_ranges();
                            most = RANGES + 2 * ranges.len();
                        }
                        continue;
                    }
                },
                Some('[') => return Err(self.error("'[' in a class must be escaped".into())),
                Some(c) => c,
                None => return Err(self.error("unclosed '['".into())),
            };
            // A range, unless the '-' ends the group or starts a subtraction.
            let range = self.peek() == Some('-') && !matches!(self.peek_at(1), Some(']' | '['));
            if !range {
                ranges.push((u32::from(from), u32::from(from)));
                continue;
            }
            self.at += 1;
            let to = match self.next() {
                Some('\\') => match self.escape()? {
                    Escape::Char(c) => c,
                    Escape::Set(_) => {
                        return Err(self.error("a range ends with a character".into()));
                    }
                },
                Some(c) => c,
                None => return Err(self.error("unclosed '['".into())),
            };
            if to < from {
                return Err(self.error(format!("the range {from:?}-{to:?} is reversed")));
            }
            ranges.push((u32::from(from), u32::from(to)));
        };
        let set = CharSet::from_ranges(ranges);
        let set = if negated { set.complement() } else { set };
        Ok((set, subtracts))
    }
}

enum Escape {
    Char(char),
    Set(CharSet),
}

impl Escape {
    fn into_set(self) -> CharSet {
        match self {
            Escape::Char(c) => CharSet::single(c),
            Escape::Set(s) => s,
        }
    }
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
