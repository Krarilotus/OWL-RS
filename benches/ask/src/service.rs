//! Endpoints in the same process, each answering from a file of its own as SPARQL has it: a query's join sends its bound values
//! along, in parts, which fixed rows would answer too often.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use nrese_sparql::{QueryEvaluationError, ServiceCall, ServiceClient, ServiceResults};
use serde_json::{Value, json};

use crate::engine::Data;
use crate::question::Endpoints;

thread_local! {
    /// Of the question this thread asks: its files' folder, its endpoints and the requests made.
    static ASKED: RefCell<(PathBuf, Endpoints, Vec<Value>)> = RefCell::default();
}

pub fn expect(beside: &Path, endpoints: &Endpoints) {
    ASKED.set((beside.to_owned(), endpoints.clone(), Vec::new()));
}

pub fn requests() -> Value {
    ASKED.with_borrow(|(_, _, requests)| requests.clone().into())
}

pub struct StandIn;

impl ServiceClient for StandIn {
    fn select(
        &self,
        endpoint: &str,
        query: &str,
        _: ServiceCall<'_>,
    ) -> Result<ServiceResults, QueryEvaluationError> {
        let file = ASKED.with_borrow_mut(|(beside, endpoints, requests)| {
            requests.push(json!([endpoint, query]));
            endpoints.get(endpoint).map(|file| beside.join(file))
        });
        let answered = match file {
            None => Err("not an endpoint of the question".into()),
            Some(file) if file.ends_with("down") => Err("down".into()),
            Some(file) => Data::load(Some(&file), &[]).and_then(|data| data.table(query)),
        };
        answered.map_err(|e| QueryEvaluationError::Service(format!("<{endpoint}>: {e}").into()))
    }
}
