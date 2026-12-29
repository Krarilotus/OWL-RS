use anyhow::{Context, Result, anyhow};
use serde_json::Value;

pub fn parse_json(payload: &[u8]) -> Result<Value> {
    serde_json::from_slice(payload).context("failed to parse JSON payload")
}

/// A COUNT scalar is one typed integer binding, not the number of result rows.
pub fn extract_unsigned_count(value: &Value, variable: &str) -> Result<u64> {
    let rows = value
        .pointer("/results/bindings")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing SPARQL bindings array"))?;
    let [row] = rows.as_slice() else {
        return Err(anyhow!("COUNT requires exactly one binding row"));
    };
    if row.as_object().is_none_or(|bindings| bindings.len() != 1) {
        return Err(anyhow!("COUNT requires exactly one scalar binding"));
    }
    let term = &row[variable];
    if term["type"] != "literal" || term["datatype"] != "http://www.w3.org/2001/XMLSchema#integer" {
        return Err(anyhow!("COUNT requires an xsd:integer literal"));
    }
    term["value"]
        .as_str()
        .ok_or_else(|| anyhow!("missing COUNT lexical value"))?
        .parse()
        .context("COUNT is not a nonnegative u64 integer")
}

pub fn percentile(sorted_latencies: &[u128], p: usize) -> u128 {
    if sorted_latencies.is_empty() {
        return 0;
    }

    let index = ((sorted_latencies.len() - 1) * p) / 100;
    sorted_latencies[index]
}

#[cfg(test)]
mod tests {
    use super::percentile;

    #[test]
    fn count_scalar_is_a_typed_integer_not_a_result_row_count() {
        use serde_json::json;
        let result = |term| json!({"results":{"bindings":[{"c":term}]}});
        let integer = |value: String| json!({"type":"literal", "datatype":"http://www.w3.org/2001/XMLSchema#integer", "value":value});
        for value in [0, 5, u64::MAX] {
            assert_eq!(
                super::extract_unsigned_count(&result(integer(value.to_string())), "c").unwrap(),
                value
            );
        }
        for value in ["-1", "1.5", "18446744073709551616", "", "NaN"] {
            assert!(
                super::extract_unsigned_count(&result(integer(value.to_owned())), "c").is_err()
            );
        }
        for malformed in [
            json!({}),
            json!({"results":{"bindings":[]}}),
            json!({"results":{"bindings":[{"c":integer("1".into())},{"c":integer("1".into())}]}}),
            result(json!({"type":"uri","value":"1"})),
            result(json!({"type":"literal","value":"1"})),
            json!({"results":{"bindings":[{"wrong":integer("1".into())}]}}),
        ] {
            assert!(super::extract_unsigned_count(&malformed, "c").is_err());
        }
    }

    #[test]
    fn percentile_uses_sorted_index() {
        assert_eq!(percentile(&[10, 20, 30, 40, 50], 95), 40);
    }
}
