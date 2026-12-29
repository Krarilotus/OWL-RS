//! What stands after a `\` and between `[` and `]`.

use super::{Build, CharSet, Escape, Look, Parser};

/// The ranges a class collects before it first joins them.
const RANGES: usize = 1 << 12;

/// Whether `name` asks for the characters of a version of Unicode, however it is spelled:
/// the library makes such a class of those of every version before, each time.
fn by_age(name: &str) -> bool {
    let key = name
        .split(['=', ':'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let key = key.replace(|c: char| !c.is_ascii_alphanumeric(), "");
    key.strip_prefix("is").unwrap_or(&key) == "age"
}

impl<B: Build> Parser<'_, B> {
    /// After `\`: a single character, a class or an anchor.
    pub(super) fn escape(&mut self) -> Result<Escape, B::Error> {
        let Some(c) = self.next() else {
            return Err(self.error("a '\\' ends the pattern"));
        };
        Ok(match c {
            'n' => Escape::Char('\n'),
            'r' => Escape::Char('\r'),
            't' => Escape::Char('\t'),
            '\\' | '|' | '.' | '?' | '*' | '+' | '(' | ')' | '{' | '}' | '-' | '[' | ']' | '^'
            | '$' => Escape::Char(c),
            's' | 'S' | 'i' | 'I' | 'c' | 'C' | 'd' | 'D' | 'w' | 'W' => {
                Escape::Set(self.named(c, String::new())?)
            }
            'p' | 'P' => {
                let name = self.property()?;
                Escape::Set(self.named(c, name)?)
            }
            c if self.xpath => return self.further_escape(c),
            c => {
                self.at -= 1;
                return Err(self.error(format!("unknown escape \\{c}")));
            }
        })
    }

    /// What XPath reads after `\` beside XML Schema, and what others read alike ([`read`]).
    fn further_escape(&mut self, c: char) -> Result<Escape, B::Error> {
        Ok(match c {
            '1'..='9' => return Err(self.construct("a back-reference (such as '\\1')")),
            'v' => return Err(self.construct("'\\v'")),
            'b' => Escape::Look(Look::Word),
            'B' => Escape::Look(Look::NotWord),
            'A' => Escape::Look(Look::Start),
            'z' => Escape::Look(Look::End),
            'a' => Escape::Char('\u{7}'),
            'f' => Escape::Char('\u{C}'),
            'x' => Escape::Char(self.code(2)?),
            'u' => Escape::Char(self.code(4)?),
            c if c.is_ascii() && !c.is_ascii_alphanumeric() && !matches!(c, '<' | '>') => {
                Escape::Char(c)
            }
            c => {
                self.at -= 1;
                return Err(self.error(format!("unknown escape \\{c}")));
            }
        })
    }

    /// A character by its number in Unicode: so many digits, or any number of them in braces.
    fn code(&mut self, digits: usize) -> Result<char, B::Error> {
        let braces = self.eat('{');
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_hexdigit())
            && (braces || self.at < from + digits)
        {
            self.at += 1;
        }
        let read = self.at - from;
        let number: String = self.chars[from..self.at].iter().collect();
        let c = u32::from_str_radix(&number, 16)
            .ok()
            .and_then(char::from_u32);
        match c {
            Some(c) if braces && self.eat('}') || !braces && read == digits => Ok(c),
            _ => Err(self.error("no character has this number")),
        }
    }

    /// The name after `\p`: in braces, or in XPath one letter.
    fn property(&mut self) -> Result<String, B::Error> {
        if self.xpath
            && let Some(c) = self.peek().filter(char::is_ascii_alphabetic)
        {
            self.at += 1;
            return Ok(c.into());
        }
        if !self.eat('{') {
            return Err(self.error("\\p takes {name}"));
        }
        let start = self.at;
        while self.peek().is_some_and(|c| c != '}') {
            self.at += 1;
        }
        let name = self.chars[start..self.at].iter().collect();
        if !self.eat('}') {
            return Err(self.error("unclosed \\p{"));
        }
        Ok(name)
    }

    /// The class of `\letter`, or of `\p{name}` and its opposite.
    fn named(&mut self, letter: char, name: String) -> Result<CharSet, B::Error> {
        let key = format!("{letter}{name}");
        if let Some(set) = self.named.get(&key) {
            self.build.work(set.ranges().len())?;
            return Ok(set.clone());
        }
        let set = match letter.to_ascii_lowercase() {
            // Not XPath's, which leaves out '_' and takes signs: what everybody else reads.
            'w' if self.xpath => CharSet::unicode_perl("w"),
            's' if self.xpath => CharSet::unicode_perl("s"),
            's' => CharSet::space(),
            'i' => CharSet::name_start(),
            'c' => CharSet::name_char(),
            'd' => CharSet::digit(),
            'w' => CharSet::word(),
            _ => {
                if self.xpath && by_age(&name) {
                    return Err(self.construct("the property 'age'"));
                }
                let known = CharSet::property(&name);
                let known =
                    known.or_else(|| self.xpath.then(|| CharSet::unicode_property(&name))?);
                known.ok_or_else(|| self.error(format!("unknown property {name:?}")))?
            }
        };
        self.build.work(set.ranges().len())?;
        // Within the characters there are.
        let set = match letter.is_ascii_uppercase() {
            true => self.all.minus(&set),
            false => self.all.intersection(&set),
        };
        self.named.insert(key, set.clone());
        Ok(set)
    }

    /// After `[`: `charGroup ']'`, where `charGroup ::= ( posCharGroup | negCharGroup )
    /// ( '-' charClassExpr )?`. The classes that wait for what they subtract are in a list.
    pub(super) fn class_expression(&mut self) -> Result<CharSet, B::Error> {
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
                return Err(self.error("a subtraction ends the class"));
            }
            self.build
                .work(around.ranges().len() + set.ranges().len())?;
            set = around.minus(&set);
        }
        Ok(set)
    }

    /// `posCharGroup | negCharGroup`, up to the `]` that ends the class or, where one is
    /// subtracted from it (`true`), past the `-[` that starts it.
    fn group(&mut self) -> Result<(CharSet, bool), B::Error> {
        let negated = self.eat('^');
        // Its characters and ranges, and the classes it names.
        let mut written: Vec<(u32, u32)> = Vec::new();
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        let mut most = RANGES;
        let mut first = true;
        let subtracts = loop {
            match self.peek() {
                None => return Err(self.error("unclosed '['")),
                Some(']') if !first => {
                    self.at += 1;
                    break false;
                }
                Some('-') if self.peek_at(1) == Some('[') && !first => {
                    self.at += 2;
                    break true;
                }
                Some(']') if self.xpath => {
                    return Err(self.construct("a ']' that begins a class and isn't escaped"));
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
                            self.build.work(ranges.len())?;
                            ranges = CharSet::of(ranges).into_ranges();
                            most = RANGES + 2 * ranges.len();
                        }
                        continue;
                    }
                    Escape::Look(_) => return Err(self.error("no anchor stands in a class")),
                },
                Some('[') if self.xpath => {
                    return Err(self.construct("a '[' in a class that isn't escaped"));
                }
                Some('[') => return Err(self.error("'[' in a class must be escaped")),
                Some(c) => c,
                None => return Err(self.error("unclosed '['")),
            };
            // A range, unless the '-' ends the group or starts a subtraction.
            let range = self.peek() == Some('-') && !matches!(self.peek_at(1), Some(']' | '['));
            if !range {
                written.push((u32::from(from), u32::from(from)));
                continue;
            }
            self.at += 1;
            let to = match self.next() {
                Some('\\') => match self.escape()? {
                    Escape::Char(c) => c,
                    _ => return Err(self.error("a range ends with a character")),
                },
                Some(c) => c,
                None => return Err(self.error("unclosed '['")),
            };
            if to < from {
                return Err(self.error(format!("the range {from:?}-{to:?} is reversed")));
            }
            written.push((u32::from(from), u32::from(to)));
        };
        self.build.work(written.len() + ranges.len())?;
        if self.flags.cases {
            let set = CharSet::of(written);
            self.build.work(set.cases())?;
            written = set.with_cases().into_ranges();
        }
        written.append(&mut ranges);
        let set = CharSet::of(written);
        let set = match negated {
            true => self.all.minus(&set),
            false => self.all.intersection(&set),
        };
        Ok((set, subtracts))
    }
}
