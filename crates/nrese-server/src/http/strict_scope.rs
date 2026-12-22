//! The strict read of a check request's `scope`, which the request itself keeps raw to
//! echo it as written.

use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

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

/// Reads a JSON value through and keeps none of it.
struct Walk;

impl<'de> DeserializeSeed<'de> for Walk {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a JSON value")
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

    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        while items.next_element_seed(Walk)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        while entries.next_key_seed(Walk)?.is_some() {
            entries.next_value_seed(Walk)?;
        }
        Ok(())
    }
}
