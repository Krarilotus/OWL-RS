//! `rdf:JSON`'s lexical space (RDF 1.2 Concepts: RFC 8259's JSON grammar and I-JSON): whether a
//! form is in it, read once, for the store's ill-typed check and the datatype theory alike.

use std::collections::HashSet;

/// Whether `lexical` is in `rdf:JSON`'s lexical space: a JSON text (RFC 8259) where no object
/// repeats a member name once escapes are read (RFC 7493 §2.3), no escape is a lone surrogate,
/// and no name or string inside an array or member holds a noncharacter (§2.1; a root string
/// may, §4.1). Decided in one pass without recursion: numbers stay text (`1e400` is in, §2.2),
/// open arrays and objects are a stack, and only the open objects' member names are kept.
pub fn json_lexical_space(lexical: &str) -> bool {
    let mut at = Reader { lexical, i: 0 };
    let mut open = Vec::new(); // What closes each open array or object: `]` or `}`.
    let mut names: Vec<HashSet<String>> = Vec::new(); // Each open object's member names.
    let mut member = false; // Whether a member's name comes before the value.
    'value: loop {
        at.space();
        if member && !names.last_mut().is_some_and(|n| at.member(n)) {
            return false;
        }
        at.space();
        let read = match at.peek() {
            Some(b @ (b'[' | b'{')) => {
                at.i += 1;
                at.space();
                let close = if b == b'[' { b']' } else { b'}' };
                if !at.eat(close) {
                    open.push(close);
                    member = close == b'}';
                    if member {
                        names.push(HashSet::new());
                    }
                    continue 'value;
                }
                true
            }
            Some(b'"') => at.string(!open.is_empty(), None),
            Some(b't') => at.word("true"),
            Some(b'f') => at.word("false"),
            Some(b'n') => at.word("null"),
            _ => at.number(),
        };
        if !read {
            return false;
        }
        // A value ended: close what ends here; a comma brings the next value.
        loop {
            at.space();
            let Some(&close) = open.last() else {
                return at.i == lexical.len();
            };
            if at.eat(b',') {
                member = close == b'}';
                continue 'value;
            }
            if !at.eat(close) {
                return false;
            }
            open.pop();
            if close == b'}' {
                names.pop();
            }
        }
    }
}

/// A Unicode noncharacter: U+FDD0–U+FDEF, and the last two code points of each plane.
fn noncharacter(c: char) -> bool {
    let c = u32::from(c);
    (0xFDD0..=0xFDEF).contains(&c) || c & 0xFFFE == 0xFFFE
}

/// A JSON text read from byte `i` on.
struct Reader<'a> {
    lexical: &'a str,
    i: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.lexical.as_bytes().get(self.i).copied()
    }

    fn eat(&mut self, b: u8) -> bool {
        let found = self.peek() == Some(b);
        self.i += usize::from(found);
        found
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn word(&mut self, word: &str) -> bool {
        let found = self.lexical[self.i..].starts_with(word);
        self.i += if found { word.len() } else { 0 };
        found
    }

    fn digits(&mut self) -> usize {
        let from = self.i;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - from
    }

    /// `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`, as text (RFC 8259 §6).
    fn number(&mut self) -> bool {
        self.eat(b'-');
        if !self.eat(b'0') && self.digits() == 0 || self.eat(b'.') && self.digits() == 0 {
            return false;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            return self.digits() > 0;
        }
        true
    }

    /// Four hexadecimal digits, as a code unit.
    fn hex(&mut self) -> Option<u32> {
        let digits = self.lexical.get(self.i..self.i + 4)?;
        self.i += 4;
        let hex = digits.bytes().all(|b| b.is_ascii_hexdigit());
        hex.then(|| u32::from_str_radix(digits, 16).ok()).flatten()
    }

    /// A string from its opening quote (RFC 8259 §7), each character decoded, into `name`
    /// where one is asked; `nested`, inside an array or object, it holds no noncharacter.
    fn string(&mut self, nested: bool, mut name: Option<&mut String>) -> bool {
        self.i += 1;
        while let Some(c) = self.lexical[self.i..].chars().next() {
            self.i += c.len_utf8();
            let c = match c {
                '"' => return true,
                '\\' if self.eat(b'u') => {
                    let mut unit = self.hex();
                    if let Some(high @ 0xD800..=0xDBFF) = unit {
                        let low = self.word("\\u").then(|| self.hex()).flatten();
                        unit = (low.filter(|l| (0xDC00..=0xDFFF).contains(l)))
                            .map(|low| 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00));
                    }
                    let Some(c) = unit.and_then(char::from_u32) else {
                        return false;
                    };
                    c
                }
                '\\' => match b"\"\\/bfnrt".iter().position(|&e| self.eat(e)) {
                    Some(k) => ['"', '\\', '/', '\u{8}', '\u{c}', '\n', '\r', '\t'][k],
                    None => return false,
                },
                c if c < ' ' => return false,
                c => c,
            };
            if nested && noncharacter(c) {
                return false;
            }
            if let Some(name) = name.as_deref_mut() {
                name.push(c);
            }
        }
        false
    }

    /// A member's name and its colon, the name new to its object's `names`.
    fn member(&mut self, names: &mut HashSet<String>) -> bool {
        let mut name = String::new();
        if self.peek() != Some(b'"') || !self.string(true, Some(&mut name)) {
            return false;
        }
        self.space();
        names.insert(name) && self.eat(b':')
    }
}

#[cfg(test)]
mod tests {
    use super::json_lexical_space;

    /// RFC 8259's grammar with I-JSON's rules, every form decided: whitespace around any token,
    /// every literal name, number form and escape, and nesting 5000 deep are in; a form that
    /// breaks the grammar or I-JSON anywhere, at its start, its end or deep inside, is out.
    #[test]
    fn the_json_grammar_decides_every_form() {
        let deep = |end: &str| format!("{}1{}", r#"[{"a":"#.repeat(5000), end.repeat(5000));
        let (deep_in, deep_out) = (deep("}]"), deep("]}"));
        let tab = "\"a\tb\"";
        let in_space = [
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
        let wrong: Vec<_> = (in_space.iter().map(|f| (f, true)))
            .chain(out.iter().map(|f| (f, false)))
            .filter(|(form, want)| json_lexical_space(form) != *want)
            .map(|(form, want)| format!("{want}: {}", form.chars().take(60).collect::<String>()))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
