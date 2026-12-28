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
    #[serde(default)]
    pub level: Level,
    #[serde(default)]
    pub mode: Mode,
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

fn at_its_level(question: Question) -> Result<Question, String> {
    match (question.level, question.mode) {
        (Level::Engine, Mode::Rl | Mode::Dl) => {
            Err("question: this mode needs the level `store`".to_owned())
        }
        _ => Ok(question),
    }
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
