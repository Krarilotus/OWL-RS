//! `rdf:JSON`'s lexical space (RDF 1.2 Concepts: RFC 8259's JSON grammar and I-JSON): whether a
//! form is in it, read once, for the store's ill-typed check and the datatype theory alike.

/// Whether `lexical` is in `rdf:JSON`'s lexical space: it parses, no object repeats a member
/// name once escapes are read (RFC 7493 §2.3), and no name or string holds a noncharacter
/// (§2.1), at any depth. Only the names of the objects open at once are kept. `None` where the
/// parser's limits (nesting, a number past a double) leave it unread: such a form is neither in
/// the lexical space nor ill-typed. One linear pass over the form.
pub fn json_lexical_space(lexical: &str) -> Option<bool> {
    let mut parser = serde_json::Deserializer::from_str(lexical);
    match serde::de::DeserializeSeed::deserialize(IJson, &mut parser).and_then(|()| parser.end()) {
        Ok(()) => Some(true),
        Err(e) => {
            let why = e.to_string();
            let limit = ["recursion limit exceeded", "number out of range"];
            (!limit.iter().any(|l| why.starts_with(l))).then_some(false)
        }
    }
}

/// One JSON value, checked against I-JSON as it is read ([`json_lexical_space`]).
struct IJson;

/// A Unicode noncharacter: U+FDD0–U+FDEF, and the last two code points of each plane.
fn noncharacter(c: char) -> bool {
    let c = u32::from(c);
    (0xFDD0..=0xFDEF).contains(&c) || c & 0xFFFE == 0xFFFE
}

impl<'de> serde::de::DeserializeSeed<'de> for IJson {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, from: D) -> Result<(), D::Error> {
        from.deserialize_any(IJson)
    }
}

impl<'de> serde::de::Visitor<'de> for IJson {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an I-JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<(), E> {
        match text.chars().any(noncharacter) {
            true => Err(E::custom("a noncharacter")),
            false => Ok(()),
        }
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        while items.next_element_seed(IJson)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut members: A) -> Result<(), A::Error> {
        use serde::de::Error;
        let mut names = std::collections::HashSet::new();
        while let Some(name) = members.next_key::<String>()? {
            if name.chars().any(noncharacter) {
                return Err(A::Error::custom("a noncharacter in a member name"));
            }
            if !names.insert(name) {
                return Err(A::Error::custom("a member name twice"));
            }
            members.next_value_seed(IJson)?;
        }
        Ok(())
    }
}
