//! A line of the questions file. What it asks for and this program can't do is an error of that line, never left out.

use std::num::NonZeroU64;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub query: String,
    pub data: Option<String>,
    /// Updates after the data, each a commit of its own.
    #[serde(default)]
    pub then: Vec<String>,
    #[serde(default, rename = "level")]
    _level: Level,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub want: Vec<Want>,
    /// Of a count.
    pub rounds: Option<NonZeroU64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Level {
    #[default]
    Engine,
}

/// The rewriting's, over data that is closed as it is: `Lists`, under OWL 2 RL's list rules and equality too.
#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
pub enum Mode {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "owl2-ql")]
    Ql,
    #[serde(rename = "owl2-ql+lists")]
    QlLists,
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

/// The id of the line numbered `at`, and its question.
pub fn read(at: usize, line: &str) -> (String, Result<Question, String>) {
    let mut line: Value = serde_json::from_str(line).unwrap_or_default();
    match line.as_object_mut().and_then(|fields| fields.remove("id")) {
        Some(Value::String(id)) => (
            id,
            serde_json::from_value(line).map_err(|e| format!("question: {e}")),
        ),
        _ => (
            format!("line {at}"),
            Err("question: not an object with an id".into()),
        ),
    }
}
