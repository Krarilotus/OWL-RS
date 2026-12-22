//! A repository patch's shape, read before the patch is read into a tree of values.
//!
//! The patch is read through once, keeping nothing, so that serde_json checks every
//! occurrence of every value as reading it into a tree did. Along the way the first fault
//! of shape is noted, in any occurrence, and the patch is refused for it after the read, so
//! that a fault of syntax anywhere still comes first:
//! - a key that is no setting, whatever its value;
//! - an array or object where a setting holds text or a number;
//! - the same inside `rules`, and `rules` given as an array longer than its fields.
//!
//! A patch that passes is read as before. Its tree then holds only settings of the right
//! kind, so it is about the size of the body. The refusals' texts are those the typed read
//! of the settings gives.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

use crate::repository_config::RepositorySettings;

/// What a setting holds besides `null`, which removes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Holds {
    Text,
    Number,
    /// `RepositoryRules`: an object, or an array of its fields in order.
    Rules,
}

/// `RepositorySettings`' fields as a patch names them.
const SETTINGS: [(&str, Holds); 8] = [
    ("title", Holds::Text),
    ("reasoning", Holds::Text),
    ("rules", Holds::Rules),
    ("query_timeout_ms", Holds::Number),
    ("ql_rewriting", Holds::Text),
    ("search_scope", Holds::Text),
    ("reader_corpus_bytes", Holds::Number),
    ("outside_profile", Holds::Text),
];

/// `RepositoryRules`' fields, in order; each holds text.
const RULES: [&str; 3] = ["name", "format", "text"];

/// Reads `body` through and refuses it for its first fault of shape, if it is an object;
/// anything else is left to the typed read. A fault of syntax is refused as such.
pub(crate) fn check(body: &[u8]) -> Result<(), serde_json::Error> {
    let first = body.iter().find(|byte| !b" \t\n\r".contains(byte));
    if first != Some(&b'{') {
        return Ok(());
    }
    let mut reader = serde_json::Deserializer::from_slice(body);
    let fault = reader.deserialize_any(Patch)?;
    reader.end()?;
    fault.map_or(Ok(()), |fault| Err(fault.refusal()))
}

/// A fault of shape.
enum Fault {
    /// A key that is no setting.
    Unknown(String),
    /// A tree where the setting holds text or a number.
    Tree(&'static str, Kind),
    /// A key inside `rules` that is none of its fields.
    RulesUnknown(String),
    /// A tree where a field of `rules` holds text, named or at its place.
    RulesTree(&'static str, Kind),
    RulesTreeAt(usize, Kind),
    /// `rules` as an array of this many elements, more than its fields.
    RulesLength(usize),
}

impl Fault {
    /// The typed read's refusal: of a small stand-in with the fault, or the length's own.
    fn refusal(self) -> serde_json::Error {
        let settings = match self {
            Fault::Unknown(name) => one(&name, Value::Null),
            Fault::Tree(name, kind) => one(name, kind.empty()),
            Fault::RulesUnknown(name) => one("rules", one(&name, Value::Null)),
            Fault::RulesTree(name, kind) => one("rules", one(name, kind.empty())),
            Fault::RulesTreeAt(at, kind) => {
                let mut fields = vec![Value::String(String::new()); at];
                fields.push(kind.empty());
                one("rules", Value::Array(fields))
            }
            Fault::RulesLength(count) => {
                return serde_json::Error::invalid_length(count, &"fewer elements in array");
            }
        };
        match serde_json::from_value::<RepositorySettings>(settings) {
            Err(error) => error,
            Ok(_) => serde_json::Error::custom("not repository settings"),
        }
    }
}

/// `{key: value}`.
fn one(key: &str, value: Value) -> Value {
    Value::Object(Map::from_iter([(key.to_owned(), value)]))
}

/// The patch's first fault.
struct Patch;

impl<'de> Visitor<'de> for Patch {
    type Value = Option<Fault>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("repository settings")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
        let names = SETTINGS.map(|(name, _)| name);
        let mut fault = None;
        while let Some(key) = entries.next_key_seed(Field(&names, fault.is_none()))? {
            let found = match key {
                Ok(at) => match SETTINGS[at] {
                    (_, Holds::Rules) => entries.next_value_seed(Rules(fault.is_none()))?,
                    (name, _) => entries
                        .next_value_seed(Walk)?
                        .tree()
                        .map(|kind| Fault::Tree(name, kind)),
                },
                Err(name) => {
                    entries.next_value_seed(Walk)?;
                    name.map(Fault::Unknown)
                }
            };
            fault = fault.or(found);
        }
        Ok(fault)
    }
}

/// A key: its field's place among `.0`, or, when `.1` asks for it, the key that is none.
struct Field<'a, const N: usize>(&'a [&'static str; N], bool);

impl<'de, const N: usize> DeserializeSeed<'de> for Field<'_, N> {
    type Value = Result<usize, Option<String>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de, const N: usize> Visitor<'de> for Field<'_, N> {
    type Value = Result<usize, Option<String>>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a key")
    }

    fn visit_str<E>(self, key: &str) -> Result<Self::Value, E> {
        let at = self.0.iter().position(|name| *name == key);
        Ok(at.ok_or_else(|| self.1.then(|| key.to_owned())))
    }
}

/// `rules`' value: its first fault; a key that is none of its fields is kept only when
/// `.0` asks for it.
struct Rules(bool);

impl<'de> DeserializeSeed<'de> for Rules {
    type Value = Option<Fault>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Rules {
    type Value = Option<Fault>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("rules")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut fields: A) -> Result<Self::Value, A::Error> {
        let (mut count, mut fault) = (0, None);
        while let Some(kind) = fields.next_element_seed(Walk)? {
            if count < RULES.len() {
                fault = fault.or(kind.tree().map(|kind| Fault::RulesTreeAt(count, kind)));
            }
            count += 1;
        }
        if count > RULES.len() {
            fault = fault.or(Some(Fault::RulesLength(count)));
        }
        Ok(fault)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
        let mut fault = None;
        while let Some(key) = entries.next_key_seed(Field(&RULES, self.0 && fault.is_none()))? {
            let kind = entries.next_value_seed(Walk)?;
            let found = match key {
                Ok(at) => kind.tree().map(|kind| Fault::RulesTree(RULES[at], kind)),
                Err(name) => name.map(Fault::RulesUnknown),
            };
            fault = fault.or(found);
        }
        Ok(fault)
    }
}

/// What a value read through was.
#[derive(Clone, Copy)]
enum Kind {
    Scalar,
    Array,
    Object,
}

impl Kind {
    /// The kind, if it holds a tree.
    fn tree(self) -> Option<Kind> {
        (!matches!(self, Kind::Scalar)).then_some(self)
    }

    /// An empty value of this kind.
    fn empty(self) -> Value {
        match self {
            Kind::Array => Value::Array(Vec::new()),
            _ => Value::Object(Map::new()),
        }
    }
}

/// Reads a value through and keeps none of it.
struct Walk;

impl<'de> DeserializeSeed<'de> for Walk {
    type Value = Kind;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Kind, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk {
    type Value = Kind;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_i64<E>(self, _: i64) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_u64<E>(self, _: u64) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_f64<E>(self, _: f64) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_str<E>(self, _: &str) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_unit<E>(self) -> Result<Kind, E> {
        Ok(Kind::Scalar)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Kind, A::Error> {
        while items.next_element_seed(Walk)?.is_some() {}
        Ok(Kind::Array)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Kind, A::Error> {
        while entries.next_key_seed(Walk)?.is_some() {
            entries.next_value_seed(Walk)?;
        }
        Ok(Kind::Object)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository_config::RepositoryRules;

    /// The tables name every field of the settings and of their rules, in the rules' order,
    /// with what each holds: a field added to either struct without its row fails here, or
    /// doesn't compile.
    #[test]
    fn the_tables_name_every_setting_and_what_it_holds() {
        let rules = RepositoryRules {
            name: String::new(),
            format: String::new(),
            text: String::new(),
        };
        let fields: Vec<String> = RULES
            .iter()
            .map(|name| format!("\"{name}\":\"\""))
            .collect();
        let written = serde_json::to_string(&rules).unwrap();
        assert_eq!(written, format!("{{{}}}", fields.join(",")));
        let settings = RepositorySettings {
            title: Some(String::new()),
            reasoning: Some(String::new()),
            rules: Some(rules),
            query_timeout_ms: Some(0),
            ql_rewriting: Some(String::new()),
            search_scope: Some(String::new()),
            reader_corpus_bytes: Some(0),
            outside_profile: Some(String::new()),
        };
        let Value::Object(mut fields) = serde_json::to_value(&settings).unwrap() else {
            panic!("settings are written as an object");
        };
        // Each row takes its own field: a row named twice finds its field gone.
        for (name, holds) in SETTINGS {
            let held = match fields.remove(name) {
                Some(Value::String(_)) => Holds::Text,
                Some(Value::Number(_)) => Holds::Number,
                Some(Value::Object(_)) => Holds::Rules,
                other => panic!("{name}: {other:?}"),
            };
            assert_eq!(held, holds, "{name}");
        }
        assert!(fields.is_empty(), "fields without a row: {fields:?}");
    }
}
