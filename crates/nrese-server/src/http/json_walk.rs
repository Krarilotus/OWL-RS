//! Reading JSON through while keeping none of it, so that serde_json checks every value as
//! reading it into a tree does: a draft-check request's `scope`, which the request itself
//! keeps raw to echo it as written, and the values of a settings patch.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Reads a request's `scope` where it stands in the request, keeping nothing, so that
/// serde_json's own checks refuse what they refused when the scope was read into a
/// `serde_json::Value`: a lone surrogate escape, a number beyond a double's range, and
/// nesting past its limit, counted from the request. The scope itself is kept raw, read
/// without these checks. A request given as an array has its scope fourth.
pub(super) struct ScopeIn;

impl<'de> Visitor<'de> for ScopeIn {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a draft-check request")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        while let Some(field) = fields.next_key::<String>()? {
            if field == "scope" {
                fields.next_value_seed(Walk)?;
            } else {
                fields.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut fields: A) -> Result<(), A::Error> {
        for _ in 0..3 {
            fields.next_element::<IgnoredAny>()?;
        }
        fields.next_element_seed(Walk)?;
        while fields.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

/// What a value read through was.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Scalar,
    Array,
    Object,
}

impl Kind {
    /// The kind, if it holds a tree.
    pub(super) fn tree(self) -> Option<Kind> {
        (!matches!(self, Kind::Scalar)).then_some(self)
    }

    /// An empty value of this kind.
    pub(super) fn empty(self) -> Value {
        match self {
            Kind::Array => Value::Array(Vec::new()),
            _ => Value::Object(Map::new()),
        }
    }
}

/// Reads a value through and keeps none of it.
pub(super) struct Walk;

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
