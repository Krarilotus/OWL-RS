//! `rdf:JSON`'s lexical space (RDF 1.2 Concepts: RFC 8259's JSON grammar and I-JSON): whether a
//! form is in it, read once, for the store's ill-typed check and the datatype theory alike.

use std::cell::Cell;
use std::hash::{BuildHasher, RandomState};

use hashbrown::hash_table::{Entry, HashTable};
use nrese_exec::{POLL_UNITS, Stop};

/// What a read asks before it goes on: the units of work done since it last asked (a byte read
/// or compared, a name moved), and the bytes it is about to allocate. An answer that stops it
/// ends it there.
pub type Ask<'a> = dyn FnMut(usize, usize) -> Result<(), Stop> + 'a;

/// Whether `lexical` is in `rdf:JSON`'s lexical space: a JSON text (RFC 8259) where no object
/// repeats a member name once escapes are read (RFC 7493 §2.3), no escape is a lone surrogate,
/// and no name or string inside an array or member holds a noncharacter (§2.1; a root string
/// may, §4.1). Decided in one pass without recursion: numbers stay text (`1e400` is in, §2.2),
/// open arrays and objects are a stack, and only the open objects' member names are kept
/// (`Names`). It asks `ask` about every [`POLL_UNITS`] bytes and before each list grows; the
/// stop it is told is no verdict on the form.
pub fn json_lexical_space(lexical: &str, ask: &mut Ask<'_>) -> Result<bool, Stop> {
    let mut read = Read {
        at: Cursor { lexical, i: 0 },
        counted: 0,
        ask,
    };
    let found = read.text()?;
    read.count()?;
    Ok(found)
}

/// Room for one more in `list`, asked for before it is made.
fn room<T>(list: &mut Vec<T>, ask: &mut Ask<'_>) -> Result<(), Stop> {
    if list.len() == list.capacity() {
        let to = (2 * list.capacity()).max(4);
        ask(list.len(), to * size_of::<T>())?;
        list.reserve_exact(to - list.len());
    }
    Ok(())
}

/// The names an object holds before its next ones are looked up in the table.
const FEW: usize = 16;

/// The member names of the open objects, each a piece of the form, its escapes unread: an inner
/// object's stand after those of the objects around it and go when it closes, so the names of
/// the innermost object are always the last ones.
#[derive(Default)]
struct Names<'a> {
    all: Vec<&'a str>,
    /// Where each open object's names begin in `all`.
    begins: Vec<usize>,
    /// The places in `all` of the names of every open object with more than [`FEW`], by the
    /// object's beginning and the name: equal names of two objects don't meet.
    table: HashTable<usize>,
    /// The table's key, random for each read: the names are whoever wrote the form's, who could
    /// choose them to meet in one place of a table with a key that is known.
    key: RandomState,
    /// The bytes of names compared since they were last asked for.
    compared: Cell<usize>,
    /// Whether a name with an escape was met: until then, equal names are equal texts.
    escaped: bool,
}

impl<'a> Names<'a> {
    /// The hash of `name` in the object that begins at `begin`. The place is mixed in after the
    /// name was hashed under the secret key, which is as good and shorter.
    fn hash(&self, begin: usize, name: &str) -> u64 {
        let place = (begin as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if self.escaped && name.contains('\\') {
            let mut read = String::with_capacity(name.len());
            read.extend(characters(name));
            return self.key.hash_one(read.as_str()) ^ place;
        }
        self.key.hash_one(name) ^ place
    }

    /// The hash of the name at place `i`.
    fn hash_at(&self, i: usize) -> u64 {
        let object = self.begins.partition_point(|&begin| begin <= i) - 1;
        self.hash(self.begins[object], self.all[i])
    }

    fn same(&self, a: &str, b: &str) -> bool {
        let count = |bytes| self.compared.set(self.compared.get() + bytes);
        // Most names of one length end otherwise: told apart without a comparison.
        if a.len() == b.len() && a.as_bytes().last() == b.as_bytes().last() {
            count(a.len());
            if a == b {
                return true;
            }
        }
        if !self.escaped || !(a.contains('\\') || b.contains('\\')) {
            return false;
        }
        count(a.len() + b.len());
        characters(a).eq(characters(b))
    }

    /// Puts `name` among the innermost object's: false where it has it already.
    fn put(&mut self, name: &'a str, ask: &mut Ask<'_>) -> Result<bool, Stop> {
        if name.contains('\\') {
            self.escaped = true;
            ask(0, name.len())?; // What reading it for its hash takes, for that moment.
        }
        let begin = *self.begins.last().expect("a member's object is open");
        let held = self.all.len() - begin;
        let new = if held < FEW {
            !self.all[begin..].iter().any(|old| self.same(old, name))
        } else {
            if held == FEW {
                // The first that goes into the table takes the few before it along.
                for i in begin..self.all.len() {
                    self.enter(begin, i, self.all[i], ask)?;
                }
            }
            self.enter(begin, self.all.len(), name, ask)?
        };
        if self.compared.get() >= POLL_UNITS as usize {
            ask(self.compared.take(), 0)?;
        }
        if new {
            room(&mut self.all, ask)?;
            self.all.push(name);
        }
        Ok(new)
    }

    /// Puts `name`, for place `i` in `all`, in the table: false where the object that begins at
    /// `begin` has it there already. One hash for both.
    fn enter(
        &mut self,
        begin: usize,
        i: usize,
        name: &str,
        ask: &mut Ask<'_>,
    ) -> Result<bool, Stop> {
        let mut table = std::mem::take(&mut self.table);
        if table.len() == table.capacity() {
            // At most twice the table: hashbrown doubles it, or clears what was removed. The
            // first has room for a usual object's names, so that they are hashed once.
            ask(table.len(), (2 * table.allocation_size()).max(1024))?;
            let more = if table.capacity() == 0 { 2 * FEW } else { 1 };
            table.reserve(more, |&at| self.hash_at(at));
        }
        let same = |&at: &usize| at >= begin && self.same(self.all[at], name);
        let hash = self.hash(begin, name);
        let new = match table.entry(hash, same, |&at| self.hash_at(at)) {
            Entry::Occupied(_) => false,
            Entry::Vacant(free) => {
                free.insert(i);
                true
            }
        };
        self.table = table;
        Ok(new)
    }

    /// The innermost object closes: its names go, out of the table too, where a later object's
    /// name at the same place would else meet them.
    fn close(&mut self, ask: &mut Ask<'_>) -> Result<(), Stop> {
        let begin = *self.begins.last().expect("an object is open");
        let held = self.all.len() - begin;
        if held > FEW {
            ask(held, 0)?;
            // Emptied at once where it holds these names alone and isn't much larger than they
            // need; else each is taken out, so that a small object never pays for a large table.
            if self.table.len() == held && self.table.capacity() <= 4 * held {
                self.table.clear();
            } else {
                for i in begin..self.all.len() {
                    let hash = self.hash(begin, self.all[i]);
                    let entry = self.table.find_entry(hash, |&at| at == i);
                    entry.expect("a name of the table").remove();
                }
            }
        }
        self.all.truncate(begin);
        self.begins.pop();
        Ok(())
    }
}

/// A Unicode noncharacter: U+FDD0–U+FDEF, and the last two code points of each plane.
fn noncharacter(c: char) -> bool {
    let c = u32::from(c);
    (0xFDD0..=0xFDEF).contains(&c) || c & 0xFFFE == 0xFFFE
}

/// The characters of a string's inside, read already, its escapes decoded.
fn characters(inside: &str) -> impl Iterator<Item = char> + '_ {
    let mut at = Cursor {
        lexical: inside,
        i: 0,
    };
    std::iter::from_fn(move || at.character())
}

/// A text read from byte `i` on.
struct Cursor<'a> {
    lexical: &'a str,
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.lexical.as_bytes().get(self.i).copied()
    }

    fn eat(&mut self, b: u8) -> bool {
        let found = self.peek() == Some(b);
        self.i += usize::from(found);
        found
    }

    fn word(&mut self, word: &str) -> bool {
        let found = self.lexical[self.i..].starts_with(word);
        self.i += if found { word.len() } else { 0 };
        found
    }

    /// Four hexadecimal digits, as a code unit.
    fn hex(&mut self) -> Option<u32> {
        let digits = self.lexical.get(self.i..self.i + 4)?;
        self.i += 4;
        let hex = digits.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then(|| u32::from_str_radix(digits, 16).ok()).flatten()
    }

    /// The next character of a string, an escape decoded; `None` where the text ends or no
    /// string goes on so (RFC 8259 §7).
    fn character(&mut self) -> Option<char> {
        let c = self.lexical[self.i..].chars().next()?;
        self.i += c.len_utf8();
        match c {
            '\\' if self.eat(b'u') => {
                let mut unit = self.hex();
                if let Some(high @ 0xD800..=0xDBFF) = unit {
                    let low = self.word("\\u").then(|| self.hex()).flatten();
                    unit = (low.filter(|l| (0xDC00..=0xDFFF).contains(l)))
                        .map(|low| 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00));
                }
                unit.and_then(char::from_u32)
            }
            '\\' => (b"\"\\/bfnrt".iter().position(|&e| self.eat(e)))
                .map(|k| ['"', '\\', '/', '\u{8}', '\u{c}', '\n', '\r', '\t'][k]),
            c => (c >= ' ').then_some(c),
        }
    }
}

/// A JSON text's read, its work asked for up to byte `counted`.
struct Read<'a, 'r> {
    at: Cursor<'a>,
    counted: usize,
    ask: &'r mut Ask<'r>,
}

impl<'a> Read<'a, '_> {
    /// Asks for the bytes read since it last did.
    fn count(&mut self) -> Result<(), Stop> {
        let units = self.at.i - self.counted;
        self.counted = self.at.i;
        (self.ask)(units, 0)
    }

    /// [`Self::count`], where a poll's units were read since: once a step of each loop.
    fn step(&mut self) -> Result<(), Stop> {
        match self.at.i - self.counted >= POLL_UNITS as usize {
            true => self.count(),
            false => Ok(()),
        }
    }

    fn text(&mut self) -> Result<bool, Stop> {
        let mut open = Vec::new(); // What closes each open array or object: `]` or `}`.
        let mut names = Names::default();
        let mut member = false; // Whether a member's name comes before the value.
        'value: loop {
            self.space()?;
            if member {
                let Some(name) = self.name()? else {
                    return Ok(false);
                };
                self.space()?;
                if !names.put(name, self.ask)? || !self.at.eat(b':') {
                    return Ok(false);
                }
            }
            self.space()?;
            let read = match self.at.peek() {
                Some(b @ (b'[' | b'{')) => {
                    self.at.i += 1;
                    self.space()?;
                    let close = if b == b'[' { b']' } else { b'}' };
                    if !self.at.eat(close) {
                        room(&mut open, self.ask)?;
                        open.push(close);
                        member = close == b'}';
                        if member {
                            room(&mut names.begins, self.ask)?;
                            names.begins.push(names.all.len());
                        }
                        continue 'value;
                    }
                    true
                }
                Some(b'"') => self.string(!open.is_empty())?,
                Some(b't') => self.at.word("true"),
                Some(b'f') => self.at.word("false"),
                Some(b'n') => self.at.word("null"),
                _ => self.number()?,
            };
            if !read {
                return Ok(false);
            }
            // A value ended: close what ends here; a comma brings the next value.
            loop {
                self.space()?;
                let Some(&close) = open.last() else {
                    return Ok(self.at.i == self.at.lexical.len());
                };
                if self.at.eat(b',') {
                    member = close == b'}';
                    continue 'value;
                }
                if !self.at.eat(close) {
                    return Ok(false);
                }
                open.pop();
                // After the outermost no name comes any more.
                if close == b'}' && !open.is_empty() {
                    names.close(self.ask)?;
                }
            }
        }
    }

    fn space(&mut self) -> Result<(), Stop> {
        while matches!(self.at.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at.i += 1;
            self.step()?;
        }
        self.step()
    }

    fn digits(&mut self) -> Result<bool, Stop> {
        let from = self.at.i;
        while matches!(self.at.peek(), Some(b'0'..=b'9')) {
            self.at.i += 1;
            self.step()?;
        }
        Ok(self.at.i > from)
    }

    /// `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`, as text (RFC 8259 §6).
    fn number(&mut self) -> Result<bool, Stop> {
        self.at.eat(b'-');
        if !self.at.eat(b'0') && !self.digits()? || self.at.eat(b'.') && !self.digits()? {
            return Ok(false);
        }
        if self.at.eat(b'e') || self.at.eat(b'E') {
            let _ = self.at.eat(b'+') || self.at.eat(b'-');
            return self.digits();
        }
        Ok(true)
    }

    /// A string from its opening quote (RFC 8259 §7); `nested`, inside an array or object, it
    /// holds no noncharacter.
    fn string(&mut self, nested: bool) -> Result<bool, Stop> {
        self.at.i += 1;
        while !self.at.eat(b'"') {
            match self.at.character() {
                Some(c) if !(nested && noncharacter(c)) => self.step()?,
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// A member's name, as written between its quotes; `None` where none is there.
    fn name(&mut self) -> Result<Option<&'a str>, Stop> {
        let from = self.at.i + 1;
        if self.at.peek() != Some(b'"') || !self.string(true)? {
            return Ok(None);
        }
        Ok(Some(&self.at.lexical[from..self.at.i - 1]))
    }
}

#[cfg(test)]
mod tests {
    use super::{FEW, Names, Stop, json_lexical_space};

    fn in_space(form: &str) -> bool {
        json_lexical_space(form, &mut |_, _| Ok(())).expect("nothing stops it")
    }

    /// RFC 8259's grammar with I-JSON's rules, every form decided: whitespace around any token,
    /// every literal name, number form and escape, and nesting 5000 deep are in; a form that
    /// breaks the grammar or I-JSON anywhere, at its start, its end or deep inside, is out.
    #[test]
    fn the_json_grammar_decides_every_form() {
        let deep = |end: &str| format!("{}1{}", r#"[{"a":"#.repeat(5000), end.repeat(5000));
        let (deep_in, deep_out) = (deep("}]"), deep("]}"));
        let tab = "\"a\tb\"";
        let forms_in = [
            r#" { "a" : [ 1 , -0.5e+3 , 0 , 2E-7 , true , false , null ] , "b" : { } , "c" : [ ] } "#,
            r#""x\"\\\/\b\f\n\r\t\u00e9""#,
            r#"["é", {"é": "\uD83D\uDE00"}]"#,
            "-0",
            "123456789012345678901234567890",
            "1e400",
            r#""\uFDD0""#,
            deep_in.as_str(),
        ];
        let out = [
            "",
            " ",
            "[1,]",
            r#"{"a":1,}"#,
            r#"{"a"}"#,
            r#"{"a" 1}"#,
            "{1:2}",
            "01",
            "1.",
            ".5",
            "+1",
            "1e",
            "-",
            "tru",
            "[1 2]",
            "[1]]",
            "[1] x",
            r#"{"a":1}{}"#,
            r#""a"#,
            r#""\x""#,
            r#""\u12""#,
            tab,
            r#"{"a":1,"a":2}"#,
            r#"{"b":"\uFFFE"}"#,
            r#"{"\uDBFF\uDFFF":1}"#,
            r#""\uD800\u0041""#,
            r#""\uDC00""#,
            deep_out.as_str(),
        ];
        let wrong: Vec<_> = (forms_in.iter().map(|f| (f, true)))
            .chain(out.iter().map(|f| (f, false)))
            .filter(|(form, want)| in_space(form) != *want)
            .map(|(form, want)| format!("{want}: {}", form.chars().take(60).collect::<String>()))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An object of `count` members of names of their own, the last named as the member `like`
    /// where one is given, written with an escape; and `inside` as every member's value.
    fn object(count: usize, like: Option<usize>, inside: &str) -> String {
        let last = count - 1;
        let members: Vec<String> = (0..count)
            .map(|n| match like.filter(|_| n == last) {
                Some(like) => format!(r#""\u006E{like}":{inside}"#),
                None => format!(r#""n{n}":{inside}"#),
            })
            .collect();
        format!("{{{}}}", members.join(","))
    }

    /// Spec (RFC 7493 §2.3): no object repeats a member name, once escapes are read; another
    /// object may hold the same names. For objects of few names and of many, a repetition of the
    /// first name and of the one before; objects one after the other and one within the other;
    /// and a name repeated in an outer object once an inner one has closed.
    #[test]
    fn an_object_repeats_no_name_and_two_objects_may() {
        for count in [2, FEW, FEW + 1, FEW + 2, 100] {
            let plain = object(count, None, "0");
            for form in [
                plain.clone(),
                format!("[{plain},{plain},{plain}]"),
                object(count, None, &plain),
                object(3, None, &object(count, None, &plain)),
            ] {
                assert!(in_space(&form), "{count} names: {form}");
            }
            for like in [0, count - 2] {
                let repeats = object(count, Some(like), "0");
                for form in [
                    repeats.clone(),
                    format!("[{plain},{repeats}]"),
                    object(2, None, &repeats),
                    object(count, Some(like), &plain),
                ] {
                    assert!(!in_space(&form), "{count} names: {form}");
                }
            }
        }
    }

    /// Spec: a closed object's names are gone, whichever way they leave the table: at once where
    /// it is theirs alone and small, one by one where an object before them left it large. The
    /// next object may have them again, each once.
    #[test]
    fn a_closed_objects_names_leave_the_table() {
        let names_of = |count: usize| (0..count).map(|n| format!("n{n}")).collect::<Vec<_>>();
        let (large, usual) = (names_of(1_000), names_of(FEW + 4));
        for after_large in [false, true] {
            let ask = &mut |_: usize, _: usize| Ok::<(), Stop>(());
            let mut names = Names::default();
            if after_large {
                names.begins.push(0);
                assert!(large.iter().all(|name| names.put(name, ask) == Ok(true)));
                names.close(ask).unwrap();
            }
            for _ in 0..2 {
                names.begins.push(0);
                assert!(usual.iter().all(|name| names.put(name, ask) == Ok(true)));
                let small = names.table.capacity() <= 4 * usual.len();
                assert_eq!(small, !after_large, "premise: the way they leave");
                names.close(ask).unwrap();
                assert!(names.table.is_empty() && names.all.is_empty());
            }
            names.begins.push(0);
            assert!(usual.iter().all(|name| names.put(name, ask) == Ok(true)));
            assert!(usual.iter().all(|name| names.put(name, ask) == Ok(false)));
        }
    }

    /// Spec: a read asks at least once for every [`super::POLL_UNITS`] units of its work, up to
    /// one step past them, whatever it reads; the answer that stops it ends it there, and is told
    /// as the stop it is, never as a verdict.
    #[test]
    fn a_read_asks_as_it_goes_and_ends_where_it_is_stopped() {
        let bytes = 1 << 18;
        let count = bytes / 16;
        let members = object(count, None, "0");
        // The longest step of a read: a character written as two escapes, with what follows it.
        let most = super::POLL_UNITS as usize + 16;
        for (what, form) in [
            ("a string", format!("\"{}\"", "x".repeat(bytes))),
            ("a number", "1".repeat(bytes)),
            ("blanks", format!("{}1", " ".repeat(bytes))),
            ("values", format!("[1{}]", ",1".repeat(bytes / 2))),
            ("names", members),
        ] {
            let mut units = 0;
            let read = json_lexical_space(&form, &mut |work, _| {
                // A list that grows moves its names in one step.
                assert!(work <= most.max(count), "{what}: {work} units unasked");
                units += work;
                Ok(())
            });
            assert_eq!(read, Ok(true), "{what}");
            assert!(units >= form.len(), "{what}: {units} units");
            let least = form.len() / most;
            for stop_at in [1, least / 2, least] {
                let mut left = stop_at;
                let read = json_lexical_space(&form, &mut |work, _| {
                    left -= usize::from(work > 0);
                    match left {
                        0 => Err(Stop::Cancelled),
                        _ => Ok(()),
                    }
                });
                assert_eq!(read, Err(Stop::Cancelled), "{what}, stopped at {stop_at}");
            }
        }
        // Names of one length that end alike: each is compared with all before it.
        let long = "x".repeat(bytes);
        let names: Vec<String> = (0..FEW).map(|n| format!(r#""{n:02}{long}":0"#)).collect();
        let mut units = 0;
        let read = json_lexical_space(&format!("{{{}}}", names.join(",")), &mut |work, _| {
            units += work;
            Ok(())
        });
        assert_eq!(read, Ok(true));
        let pairs = FEW * (FEW - 1) / 2;
        assert!(
            units >= (FEW + pairs) * bytes,
            "{units} for names of {bytes}"
        );
    }
}
