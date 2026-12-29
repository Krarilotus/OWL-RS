//! `rdf:JSON`'s lexical space (RDF 1.2 Concepts: RFC 8259's JSON grammar and I-JSON): whether a
//! form is in it, read once, for the store's ill-typed check and the datatype theory alike.

use std::hash::{BuildHasher, Hasher, RandomState};

use hashbrown::HashTable;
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
        at: Cursor {
            lexical,
            i: 0,
            escaped: false,
        },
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

/// A member's name: a piece of the form, its escapes unread.
#[derive(Clone, Copy)]
struct Name<'a> {
    text: &'a str,
    /// Its hash ([`Names::hash`]) once it is in the table: kept here, so that neither a table
    /// that grows nor an object that closes hashes a name again.
    hash: u32,
    /// Whether it holds an escape: two names without one are equal where their texts are.
    escaped: bool,
}

/// The member names of the open objects: an inner object's stand after those of the objects
/// around it and go when it closes, so the names of the innermost object are always the last ones.
#[derive(Default)]
struct Names<'a> {
    all: Vec<Name<'a>>,
    /// Where each open object's names begin in `all`.
    begins: Vec<usize>,
    /// The places in `all` of the names of every open object with more than [`FEW`].
    table: HashTable<usize>,
    /// The table's key, random for each read: the names are whoever wrote the form's, who could
    /// choose them to meet in one place of a table with a key that is known.
    key: RandomState,
    /// The bytes of names compared since they were last asked for.
    compared: usize,
}

impl<'a> Names<'a> {
    /// The hash of `name` in the object that begins at `begin`: equal names of two objects don't
    /// meet. Its text is hashed under the secret key, escapes read, in blocks that it asks
    /// after; then the object's place goes in and the whole is mixed once more, so that how one
    /// name's entries for several objects lie to each other stays as secret as the key.
    fn hash(&self, begin: usize, name: Name<'_>, ask: &mut Ask<'_>) -> Result<u32, Stop> {
        #[cfg(test)]
        tests::HASHED.set(tests::HASHED.get() + 1);
        let mut own = self.key.build_hasher();
        if name.escaped {
            let (mut block, mut filled) = ([0; POLL_UNITS as usize], 0);
            for c in characters(name.text) {
                for &byte in c.encode_utf8(&mut [0; 4]).as_bytes() {
                    block[filled] = byte;
                    filled += 1;
                    if filled == block.len() {
                        own.write(&block);
                        ask(filled, 0)?;
                        filled = 0;
                    }
                }
            }
            if filled > 0 {
                own.write(&block[..filled]);
            }
        } else {
            for block in name.text.as_bytes().chunks(POLL_UNITS as usize) {
                own.write(block);
                if block.len() == POLL_UNITS as usize {
                    ask(block.len(), 0)?;
                }
            }
        }
        let mixed = u128::from(own.finish() ^ begin as u64) * 0x9E37_79B9_7F4A_7C15;
        Ok(((mixed >> 64) as u64 ^ mixed as u64) as u32)
    }

    /// Puts `name` among the innermost object's: false where it has it already.
    fn put(&mut self, mut name: Name<'a>, ask: &mut Ask<'_>) -> Result<bool, Stop> {
        let begin = *self.begins.last().expect("a member's object is open");
        let held = self.all.len() - begin;
        if held < FEW {
            for &old in &self.all[begin..] {
                if same(old, name, &mut self.compared, ask)? {
                    return Ok(false);
                }
            }
        } else {
            if held == FEW {
                // The first that is looked up in the table takes the few before it along.
                for at in begin..self.all.len() {
                    self.all[at].hash = self.hash(begin, self.all[at], ask)?;
                    self.enter(at, ask)?;
                }
            }
            name.hash = self.hash(begin, name, ask)?;
            for &at in self.table.iter_hash(spread(name.hash)) {
                let old = self.all[at];
                let candidate = old.hash == name.hash && at >= begin;
                if candidate && same(old, name, &mut self.compared, ask)? {
                    return Ok(false);
                }
            }
        }
        room(&mut self.all, ask)?;
        self.all.push(name);
        if held >= FEW {
            self.enter(self.all.len() - 1, ask)?;
        }
        Ok(true)
    }

    /// Puts the name at place `at`, its hash known, in the table, which doesn't have it.
    fn enter(&mut self, at: usize, ask: &mut Ask<'_>) -> Result<(), Stop> {
        let hash = |&at: &usize| spread(self.all[at].hash);
        if self.table.len() == self.table.capacity() {
            // At most twice the table: hashbrown doubles it, or clears what was removed. The
            // first has room for a usual object's names.
            let size = self.table.allocation_size();
            ask(self.table.len(), (2 * size).max(1024))?;
            let more = if self.table.capacity() == 0 {
                2 * FEW
            } else {
                1
            };
            self.table.reserve(more, hash);
        }
        self.table.insert_unique(hash(&at), at, hash);
        Ok(())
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
                for at in begin..self.all.len() {
                    let hash = spread(self.all[at].hash);
                    let entry = self.table.find_entry(hash, |&other| other == at);
                    entry.expect("a name of the table").remove();
                }
            }
        }
        self.all.truncate(begin);
        self.begins.pop();
        Ok(())
    }
}

/// A kept hash as the table wants it, which takes a place from its low bits and a mark from its
/// high ones.
fn spread(hash: u32) -> u64 {
    u64::from(hash).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Whether two names are equal once their escapes are read. What it compares is added to
/// `compared`, which it asks for once a poll's units are there.
fn same(a: Name<'_>, b: Name<'_>, compared: &mut usize, ask: &mut Ask<'_>) -> Result<bool, Stop> {
    let mut count = |bytes: usize| {
        *compared += bytes;
        match *compared >= POLL_UNITS as usize {
            true => ask(std::mem::take(compared), 0),
            false => Ok(()),
        }
    };
    if !a.escaped && !b.escaped {
        let (a, b) = (a.text.as_bytes(), b.text.as_bytes());
        // Most names of one length end otherwise: told apart without a comparison.
        if a.len() != b.len() || a.last() != b.last() {
            return Ok(false);
        }
        for (a, b) in (a.chunks(POLL_UNITS as usize)).zip(b.chunks(POLL_UNITS as usize)) {
            count(a.len())?;
            if a != b {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let (mut a, mut b) = (characters(a.text), characters(b.text));
    loop {
        let (x, y) = (a.next(), b.next());
        if x != y || x.is_none() {
            return Ok(x == y);
        }
        count(1)?;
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
        escaped: false,
    };
    std::iter::from_fn(move || at.character())
}

/// A text read from byte `i` on.
struct Cursor<'a> {
    lexical: &'a str,
    i: usize,
    /// Whether an escape was read since this was last cleared.
    escaped: bool,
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
        if c != '\\' {
            return (c >= ' ').then_some(c);
        }
        self.escaped = true;
        if !self.eat(b'u') {
            return (b"\"\\/bfnrt".iter().position(|&e| self.eat(e)))
                .map(|k| ['"', '\\', '/', '\u{8}', '\u{c}', '\n', '\r', '\t'][k]);
        }
        let mut unit = self.hex();
        if let Some(high @ 0xD800..=0xDBFF) = unit {
            let low = self.word("\\u").then(|| self.hex()).flatten();
            unit = (low.filter(|l| (0xDC00..=0xDFFF).contains(l)))
                .map(|low| 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00));
        }
        unit.and_then(char::from_u32)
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
    fn name(&mut self) -> Result<Option<Name<'a>>, Stop> {
        let from = self.at.i + 1;
        self.at.escaped = false;
        if self.at.peek() != Some(b'"') || !self.string(true)? {
            return Ok(None);
        }
        Ok(Some(Name {
            text: &self.at.lexical[from..self.at.i - 1],
            hash: 0,
            escaped: self.at.escaped,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{FEW, Name, Names, POLL_UNITS, Stop, json_lexical_space};
    use std::cell::Cell;

    thread_local! {
        /// The names hashed on this thread.
        pub(super) static HASHED: Cell<usize> = const { Cell::new(0) };
    }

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
        let texts: Vec<String> = (0..1_000).map(|n| format!("n{n}")).collect();
        let name = |text| Name {
            text,
            hash: 0,
            escaped: false,
        };
        let large: Vec<Name<'_>> = texts.iter().map(|text| name(text)).collect();
        let usual = &large[..FEW + 4];
        for after_large in [false, true] {
            let ask = &mut |_: usize, _: usize| Ok::<(), Stop>(());
            let mut names = Names::default();
            if after_large {
                names.begins.push(0);
                assert!(large.iter().all(|&name| names.put(name, ask) == Ok(true)));
                names.close(ask).unwrap();
            }
            for _ in 0..2 {
                names.begins.push(0);
                assert!(usual.iter().all(|&name| names.put(name, ask) == Ok(true)));
                let small = names.table.capacity() <= 4 * usual.len();
                assert_eq!(small, !after_large, "premise: the way they leave");
                names.close(ask).unwrap();
                assert!(names.table.is_empty() && names.all.is_empty());
            }
            names.begins.push(0);
            assert!(usual.iter().all(|&name| names.put(name, ask) == Ok(true)));
            assert!(usual.iter().all(|&name| names.put(name, ask) == Ok(false)));
        }
    }

    /// Spec: the work goes with the form's length however objects nest and tables grow: each name
    /// is hashed once, none in an object of few. Objects within each other, each the value of the
    /// last name of the one around it, few and many of them.
    #[test]
    fn a_name_is_hashed_once_however_objects_nest() {
        for (names, hashed) in [(FEW, 0), (FEW + 1, FEW + 1)] {
            let before: String = (1..names).map(|n| format!(r#""n{n}":0,"#)).collect();
            for depth in [40, 400] {
                let form = [
                    format!(r#"{{{before}"n0":"#).repeat(depth),
                    "0".to_owned(),
                    "}".repeat(depth),
                ]
                .concat();
                HASHED.set(0);
                let mut units = 0;
                let read = json_lexical_space(&form, &mut |work, _| {
                    units += work;
                    Ok(())
                });
                assert_eq!(read, Ok(true));
                assert_eq!(HASHED.get(), hashed * depth, "{names} names, {depth} deep");
                assert!(units <= 2 * form.len(), "{units} for {} bytes", form.len());
            }
        }
    }

    /// Spec: a name's escapes are read without room of their own, however long it is, so a read
    /// with none left ends as it would with room; and equal names meet whichever way they are
    /// written, over several blocks and where a block ends within a character. An object of one
    /// name, and of so many that the table holds them.
    #[test]
    fn a_long_name_with_an_escape_wants_no_room_and_meets_its_like() {
        let block = POLL_UNITS as usize;
        let read = |form: &str| {
            json_lexical_space(form, &mut |_, bytes| match bytes >= block {
                true => Err(Stop::Cancelled),
                false => Ok(()),
            })
        };
        for (at, unit) in [(0, "x"), (block - 1, "x"), (block, "x"), (0, "\u{e9}")] {
            let rest = unit.repeat(3 * block);
            let (plain, escaped) = (
                format!("{}a{rest}", "x".repeat(at)),
                format!(r"{}\u0061{rest}", "x".repeat(at)),
            );
            for few in [0, FEW] {
                let others: String = (0..few).map(|n| format!(r#","n{n}":0"#)).collect();
                for (first, last) in [(&plain, &escaped), (&escaped, &plain)] {
                    let alone = read(&format!(r#"{{"{first}":0{others}}}"#));
                    assert_eq!(alone, Ok(true), "escape at {at}, {few} others");
                    let twice = read(&format!(r#"{{"{first}":0{others},"{last}":0}}"#));
                    assert_eq!(twice, Ok(false), "escape at {at}, {few} others");
                }
            }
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
        // So many that the table takes them, of one length, and other only near their end.
        let long_names = |start: &str| {
            let rest = "x".repeat(bytes / (FEW + 1));
            let names = (0..=FEW).map(|n| format!(r#""{start}{rest}{n:02}x":0"#));
            format!("{{{}}}", names.collect::<Vec<_>>().join(","))
        };
        // The longest step of a read: a character written as two escapes, with what follows it.
        let most = super::POLL_UNITS as usize + 16;
        for (what, form) in [
            ("a string", format!("\"{}\"", "x".repeat(bytes))),
            ("a number", "1".repeat(bytes)),
            ("blanks", format!("{}1", " ".repeat(bytes))),
            ("values", format!("[1{}]", ",1".repeat(bytes / 2))),
            ("names", members),
            ("long names", long_names("")),
            ("long names with escapes", long_names(r"\u0061")),
        ] {
            let mut units = 0;
            // A list that grows moves its names in one step; else a block is compared after what
            // was left of a poll's units.
            let longest = if what == "names" { count } else { 2 * most };
            let read = json_lexical_space(&form, &mut |work, _| {
                assert!(work <= longest, "{what}: {work} units unasked");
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
        let told = |names: Vec<String>| {
            let mut units = 0;
            let read = json_lexical_space(&format!("{{{}}}", names.join(",")), &mut |work, _| {
                assert!(work < 2 * POLL_UNITS as usize, "{work} units unasked");
                units += work;
                Ok(())
            });
            assert_eq!(read, Ok(true));
            units
        };
        let long = "x".repeat(bytes);
        // Names of one length, other only near their end: each is compared with all before it.
        let units = told((0..FEW).map(|n| format!(r#""{long}{n:02}x":0"#)).collect());
        let pairs = FEW * (FEW - 1) / 2;
        assert!(units >= (FEW + pairs) * bytes, "{units} units, compared");
        // So many that the table takes them, told apart at once: each is read and hashed.
        for escape in ["", r"\u0061"] {
            let name = |c: char| format!(r#""{c}{escape}{long}{c}":0"#);
            let units = told(('a'..).take(FEW + 1).map(name).collect());
            assert!(units >= 2 * (FEW + 1) * bytes, "{units} units, hashed");
        }
    }
}
