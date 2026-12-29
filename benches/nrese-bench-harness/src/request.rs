//! The requests `write-scaling` sends: a query, an update, and N-Triples added to the default
//! graph. Each gives the body of a successful answer; any other answer is an error.

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, RequestBuilder};

use crate::layout::ServiceTarget;

pub async fn query(client: &Client, target: &ServiceTarget, query: &str) -> Result<Vec<u8>> {
    let request = client
        .post(target.query_endpoint())
        .header("content-type", "application/sparql-query")
        .header("accept", "application/sparql-results+json")
        .body(query.to_owned());
    send(request, target, "query").await
}

pub async fn update(client: &Client, target: &ServiceTarget, update: &str) -> Result<()> {
    let request = client
        .post(target.update_endpoint())
        .header("content-type", "application/sparql-update")
        .body(update.to_owned());
    send(request, target, "update").await.map(drop)
}

pub async fn load(client: &Client, target: &ServiceTarget, payload: &[u8]) -> Result<()> {
    let request = client
        .post(target.data_endpoint_base())
        .query(&[("default", "")])
        .header("content-type", "application/n-triples")
        .body(payload.to_vec());
    send(request, target, "graph write").await.map(drop)
}

async fn send(request: RequestBuilder, target: &ServiceTarget, family: &str) -> Result<Vec<u8>> {
    let request = match &target.basic_auth {
        Some(auth) => request.basic_auth(&auth.username, Some(&auth.password)),
        None => request,
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => bail!("{} {family} timed out", target.label),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("{family} request failed against {}", target.label));
        }
    };
    let status = response.status();
    let body = response
        .bytes()
        .await
        .context("failed reading response body")?
        .to_vec();
    if status.is_success() {
        return Ok(body);
    }
    Err(anyhow!(
        "{} {family} failed with status {status} and body {}",
        target.label,
        String::from_utf8_lossy(&body)
    ))
}
