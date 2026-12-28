//! Whether a lexical form is in a datatype's lexical space (`sh:datatype` rejects
//! ill-typed literals of the datatypes the engine's datatype map knows).

use std::str::FromStr;

use nrese_xsd::owl::{Datatype as OwlDatatype, Value};
use nrese_xsd::{
    Date, DateTime, DayTimeDuration, Duration, GDay, GMonth, GMonthDay, GYear, GYearMonth, Time,
    YearMonthDuration,
};

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// Whether the literal with `lexical` (and `language`, a language-tagged one's tag) is a
/// literal of `datatype`, `of_the_map` where that has it, not ill-typed. Every datatype of the
/// engine's datatype map (nrese-xsd's, which OWL reads too) is checked by that map's lexical facts: what it calls
/// ill-typed is ill-typed here; `xsd:dateTime` and the XSD types outside the map that SPARQL
/// compares (dates, times, durations) by their own parsers. A form the map can't represent but
/// doesn't reject (a number past 128 bits, more digits of a second than it keeps) is
/// well-typed. Datatypes outside the map accept everything.
///
/// `rdf:langString` is matched by its datatype IRI alone, as before the map was read: the
/// map's text model holds XML's Char only, while RDF 1.1 Concepts §3.3 gives language strings
/// all of Unicode, so the map would call some valid ones ill-typed.
pub(crate) fn well_formed(
    datatype: &str,
    of_the_map: Option<OwlDatatype>,
    lexical: &str,
    language: Option<&str>,
) -> bool {
    match of_the_map {
        Some(OwlDatatype::LangString) => true,
        Some(datatype) if datatype != OwlDatatype::DateTime || language.is_some() => {
            Value::is_form(lexical, datatype, language)
        }
        _ => {
            language.is_some()
                || datatype
                    .strip_prefix(XSD)
                    .and_then(|local| xsd_lexical(local, lexical))
                    .unwrap_or(true)
        }
    }
}

/// Whether `lexical` is a lexical form of the XSD type `local`, for the types checked by their
/// own parsers; `None` for the others. `dateTime`'s takes no year past 64 bits, where the map
/// calls such a form unrepresented.
fn xsd_lexical(local: &str, lexical: &str) -> Option<bool> {
    Some(match local {
        "date" => Date::from_str(lexical).is_ok(),
        "dateTime" => DateTime::from_str(lexical).is_ok(),
        "time" => Time::from_str(lexical).is_ok(),
        "gYear" => GYear::from_str(lexical).is_ok(),
        "gYearMonth" => GYearMonth::from_str(lexical).is_ok(),
        "gMonth" => GMonth::from_str(lexical).is_ok(),
        "gMonthDay" => GMonthDay::from_str(lexical).is_ok(),
        "gDay" => GDay::from_str(lexical).is_ok(),
        "duration" => Duration::from_str(lexical).is_ok(),
        "dayTimeDuration" => DayTimeDuration::from_str(lexical).is_ok(),
        "yearMonthDuration" => YearMonthDuration::from_str(lexical).is_ok(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::OwlDatatype;

    fn well_formed(datatype: &str, lexical: &str, language: Option<&str>) -> bool {
        let of_the_map = OwlDatatype::from_iri(datatype);
        super::well_formed(datatype, of_the_map, lexical, language)
    }

    #[test]
    fn lexical_spaces() {
        let xsd = |local: &str| format!("http://www.w3.org/2001/XMLSchema#{local}");
        for (datatype, lexical, expected) in [
            ("integer", "42", true),
            ("integer", "+0042", true),
            (
                "integer",
                "123456789012345678901234567890123456789012",
                true,
            ),
            ("integer", "4.2", false),
            ("integer", "aldi", false),
            ("integer", "", false),
            ("decimal", "4.", true),
            ("decimal", ".5", true),
            ("decimal", ".", false),
            ("decimal", "1e3", false),
            ("double", "1e3", true),
            ("double", "INF", true),
            ("boolean", "1", true),
            ("boolean", "yes", false),
            ("byte", "127", true),
            ("byte", "128", false),
            ("unsignedByte", "-1", false),
            (
                "nonNegativeInteger",
                "99999999999999999999999999999999999999999999",
                true,
            ),
            ("negativeInteger", "0", false),
            (
                "negativeInteger",
                "-99999999999999999999999999999999999999999999",
                true,
            ),
            ("date", "2026-09-30", true),
            ("date", "2026-13-01", false),
            ("dateTime", "2026-09-30T10:00:00Z", true),
            ("dateTime", "2026-09-30", false),
            ("integer", "-", false),
            ("decimal", "-0", true),
            ("float", "NaN", true),
            ("float", "1e", false),
            (
                "long",
                "99999999999999999999999999999999999999999999",
                false,
            ),
            ("unsignedLong", "18446744073709551615", true),
            ("unsignedLong", "18446744073709551616", false),
            ("string", "anything", true),
        ] {
            assert_eq!(
                well_formed(&xsd(datatype), lexical, None),
                expected,
                "{datatype} {lexical:?}"
            );
        }
        assert!(well_formed("http://example.com/custom", "whatever", None));
    }
}
