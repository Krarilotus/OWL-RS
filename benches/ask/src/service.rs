//! Endpoints in the same process, each answering from a file of its own as SPARQL has it: a query's join sends its bound values
//! along, in parts, which fixed rows would answer too often.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use nrese_sparql::{QueryEvaluationError, ServiceCall, ServiceClient, ServiceResults};
use serde_json::{Value, json};

use crate::engine::Data;
use crate::question::Endpoints;

thread_local! {
    /// Of the question this thread asks: its files' folder, its endpoints, the requests made, and the asker's own mistake.
    static ASKED: RefCell<(PathBuf, Endpoints, Vec<Value>, Option<String>)> = RefCell::default();
}

pub fn expect(beside: &Path, endpoints: &Endpoints) {
    ASKED.set((beside.to_owned(), endpoints.clone(), Vec::new(), None));
}

pub fn requests() -> Value {
    ASKED.with_borrow(|(_, _, requests, _)| requests.clone().into())
}

/// Fails where an endpoint wasn't named or its file doesn't answer: `SERVICE SILENT` would take it for one that is down.
pub fn mistake() -> Result<(), String> {
    ASKED
        .with_borrow_mut(|asked| asked.3.take())
        .map_or(Ok(()), Err)
}

pub struct StandIn;

impl ServiceClient for StandIn {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let file = ASKED.with_borrow_mut(|(beside, endpoints, requests, _)| {
            requests.push(json!([endpoint, query]));
            endpoints.get(endpoint).map(|file| beside.join(file))
        });
        let failed = |why: String| QueryEvaluationError::Service(why.into());
        let answered = match file {
            None => Err("not an endpoint of the question".into()),
            Some(file) if file.ends_with("down") => {
                return Err(failed(format!("<{endpoint}>: down")));
            }
            Some(file) => Data::load(Some(&file), &[]).and_then(|data| data.table(query)),
        };
        answered.map_err(|e| {
            let why = format!("endpoint: <{endpoint}>: {e}");
            ASKED.with_borrow_mut(|asked| asked.3 = Some(why.clone()));
            failed(why)
        })
    }
}
