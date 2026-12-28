//! A question's line, whatever level it is asked at.

use nrese_rdf::Term;
use nrese_sparql::Completeness;
use nrese_sparql::completeness::Regime;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::callgrind::Counter;
use crate::question::{Question, Want};

/// Data held at one level, under the mode of its questions.
pub trait Level: Send + Sync {
    /// Each row of the answer to `row`; its variables, and `status`'s fields.
    fn ask(
        &self,
        question: &Question,
        row: &mut dyn FnMut(&[Option<Term>]),
    ) -> Result<(Vec<String>, Value), String>;

    /// The work of one round of a count.
    fn round(&self, question: &Question) -> Result<(), String>;
}

pub fn status(said: Option<&Completeness>) -> Value {
    said.map_or(json!({ "status": null }), |said| {
        let reasons: Vec<String> = said.reasons.iter().map(ToString::to_string).collect();
        json!({"status": said.as_str(), "regime": said.regime.map(Regime::as_str), "reasons": reasons})
    })
}

pub fn answer(
    level: &dyn Level,
    question: &Question,
    counter: Option<&Counter>,
) -> Result<Value, String> {
    let wanted = question.want.contains(&Want::Rows);
    let (mut rows, mut hashed) = (Vec::new(), Vec::new());
    let (variables, mut line) = level.ask(question, &mut |row| {
        let written = row
            .iter()
            .map(|term| term.as_ref().map(ToString::to_string));
        // A blank node has another label in each version.
        let alike = written.clone().map(|term| match term {
            Some(term) if term.starts_with("_:") => "_:".to_owned(),
            term => term.unwrap_or_default(),
        });
        hashed.push(alike.collect::<Vec<_>>().join("\u{1f}"));
        if wanted {
            rows.push(written.collect::<Vec<_>>());
        }
    })?;
    line["rows"] = hashed.len().into();
    hashed.sort_unstable();
    hashed.push(variables.join("\u{1f}"));
    let hash = Sha256::digest(hashed.join("\n"));
    line["hash"] = hash
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .into();
    if wanted {
        line["variables"] = json!(variables);
        line["answer"] = json!(rows);
    }
    if question.want.contains(&Want::Count) {
        let counter = counter.ok_or("count: only through benches/ask/count.sh")?;
        level.round(question)?;
        line["count"] = json!(counter.count(question.rounds.map_or(5, u64::from), &|| {
            let _ = std::hint::black_box(level.round(question));
        })?);
    }
    Ok(line)
}
