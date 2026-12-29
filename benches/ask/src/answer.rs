//! A question's line, whatever level it is asked at.

use std::sync::OnceLock;

use nrese_rdf::{Term, Variable};
use nrese_sparql::Completeness;
use nrese_sparql::completeness::Regime;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::callgrind::Counter;
use crate::question::{Question, Want};
use crate::service;

/// Data held at one level, under the mode of its questions.
pub trait Level: Send + Sync {
    /// Each row of the answer to `row`; its variables, and `status`'s fields.
    fn ask(
        &self,
        question: &Question,
        row: &mut dyn FnMut(&[Option<Term>]),
    ) -> Result<(Vec<Variable>, Value), String>;

    /// The work of one round of a count.
    fn round(&self, question: &Question) -> Result<(), String>;
}

/// The variables of an answer that has none.
pub fn named(names: &[&str]) -> Vec<Variable> {
    names
        .iter()
        .map(|name| Variable::new_unchecked(*name))
        .collect()
}

/// A row of a graph, whose variables are `named(&TRIPLE)`.
pub fn triple(
    subject: impl Into<Term>,
    predicate: impl Into<Term>,
    object: Term,
) -> [Option<Term>; 3] {
    [Some(subject.into()), Some(predicate.into()), Some(object)]
}
pub const TRIPLE: [&str; 3] = ["subject", "predicate", "object"];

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
    let asked = level.ask(question, &mut |row| {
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
    });
    service::mistake()?;
    let (variables, mut line) = asked?;
    let variables: Vec<&str> = variables.iter().map(Variable::as_str).collect();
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
    if !question.endpoints.is_empty() {
        line["requests"] = service::requests();
    }
    if question.want.contains(&Want::Count) {
        let counter = counter.ok_or("count: only through benches/ask/count.sh")?;
        level.round(question)?;
        let failed = OnceLock::new();
        let count = counter.count(question.rounds.map_or(5, u64::from), &|| {
            if let Err(e) = level.round(question) {
                let _ = failed.set(e);
            }
        })?;
        failed
            .into_inner()
            .map_or(Ok(()), |e| Err(format!("count: {e}")))?;
        line["count"] = count.into();
    }
    Ok(line)
}
