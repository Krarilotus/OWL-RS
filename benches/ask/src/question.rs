//! A line of the questions file. What it asks for and this program can't do is an error of that line, never left out.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use nrese_store::ReadScope;
use nrese_store::access::{AccessPolicy, AccessState, Change, Principal};
use serde::{Deserialize, Deserializer, de::Error};
use serde_json::{Map, Value, json};

/// The data file each IRI answers from, or `down`.
pub type Endpoints = BTreeMap<String, String>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub query: String,
    pub data: Option<String>,
    /// Updates after the data, each a commit of its own.
    #[serde(default)]
    pub then: Vec<String>,
    #[serde(default)]
    pub level: Level,
    #[serde(default)]
    pub mode: Mode,
    /// Who asks: a role of an access policy, in the policy's words, with the policy's `inferred`. Without one, everything is read.
    #[serde(default, deserialize_with = "reader")]
    pub reader: Option<ReadScope>,
    #[serde(default)]
    pub endpoints: Endpoints,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub want: Vec<Want>,
    /// Of a count.
    pub rounds: Option<NonZeroU64>,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Engine,
    Store,
}

/// The store closes its data under the mode; at the engine's level the rewriting runs over data that is closed as it is.
#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "owl2-ql")]
    Ql,
    /// The rewriting over a closure under OWL 2 RL, with its list rules and equality.
    #[serde(rename = "owl2-ql+lists")]
    QlLists,
    #[serde(rename = "owl2-rl")]
    Rl,
    #[serde(rename = "owl2-dl")]
    Dl,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// In bytes.
    pub memory: Option<usize>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Want {
    Rows,
    Count,
}

fn reader<'de, D: Deserializer<'de>>(given: D) -> Result<Option<ReadScope>, D::Error> {
    let mut role = Map::deserialize(given)?;
    role.insert("name".to_owned(), "reader".into());
    let inferred = role.remove("inferred").unwrap_or("hidden".into());
    let policy = json!({"inferred": inferred, "role": [role]});
    let policy: AccessPolicy = serde_json::from_value(policy).map_err(Error::custom)?;
    let who = |admin| Principal {
        roles: ["reader".to_owned()].into(),
        admin,
        ..Principal::default()
    };
    let mut state = AccessState::new("urn:nrese:");
    state
        .apply(&who(true), Change::Import(policy))
        .map_err(Error::custom)?;
    Ok(Some(state.view(&who(false), "ask").read_scope()))
}

fn at_its_level(question: Question) -> Result<Question, String> {
    let stores = matches!(question.mode, Mode::Rl | Mode::Dl)
        || question.reader.is_some()
        || !question.endpoints.is_empty();
    if question.level == Level::Engine && stores {
        return Err(
            "question: this mode, a reader and endpoints need the level `store`".to_owned(),
        );
    }
    Ok(question)
}

/// The id of the line numbered `at`, and its question.
pub fn read(at: usize, line: &str) -> (String, Result<Question, String>) {
    let mut line: Value = serde_json::from_str(line).unwrap_or_default();
    match line.as_object_mut().and_then(|fields| fields.remove("id")) {
        Some(Value::String(id)) => (
            id,
            serde_json::from_value(line)
                .map_err(|e| format!("question: {e}"))
                .and_then(at_its_level),
        ),
        _ => (
            format!("line {at}"),
            Err("question: not an object with an id".into()),
        ),
    }
}
