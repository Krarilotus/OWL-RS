//! Searches inside a client transaction (`--transaction FILE`, after the published queries): FILE's
//! updates, one a line, go into a transaction that is never committed, and each query is asked in it,
//! `--runs` times in a transaction of its own: the first time, then [`AGAIN`] times more.
//!
//! `proof` is `held` where every answer in the transaction was the documents that `DATA.hits.json`
//! names for it, the published answer after the rollbacks those published, and nobody committed beside a
//! transaction: its next searches would be first ones. `walks_first` and `walks_again` are the engine's
//! own count of walks over all documents, the most of one transaction.

use std::error::Error;
use std::path::Path;
use std::time::Instant;

use nrese_engine::{ReadModel, TextQuery, TextScope};
use nrese_store::{
    CancellationToken, PreparedQuery, SparqlUpdateRequest, StatementOp, StatementsRequest,
    StoreService,
};
use serde_json::Value;

use crate::modes::{percentiles, verdict};
use crate::views::rows;

const AGAIN: usize = 5;
type Outcome<T> = Result<T, Box<dyn Error>>;

/// Walks over a store's documents so far. The engine counts them once a search of a reader's scope has
/// run: this one's scope is no graph, so it keeps nothing another search could start from.
fn walks(store: &StoreService) -> Outcome<u64> {
    let snapshot = store.read_snapshot(None)?;
    if !snapshot.text_corpus_stats().started {
        let (text, none) = ("w".to_owned(), TextScope::Merge(Vec::new()));
        let query = TextQuery {
            text,
            all_words: false,
            prefix: false,
            stem: None,
        };
        snapshot.text_search_in(ReadModel::Materialised, &none, &query, None)?;
    }
    Ok(snapshot.text_corpus_stats().walked)
}

/// The `transaction` section. `between` runs after each transaction's first search.
pub fn measure(
    store: &StoreService,
    file: &Path,
    queries: &[(String, String)],
    runs: usize,
    mut between: impl FnMut() -> Outcome<()>,
) -> Outcome<String> {
    let hits = file.with_extension("").with_extension("hits.json");
    let hits: Value = serde_json::from_str(&std::fs::read_to_string(hits)?)?;
    let updates = std::fs::read_to_string(file)?;
    let (sessions, token) = (store.sessions(), CancellationToken::new());
    let (mut sections, mut failed, mut sums) = (Vec::new(), Vec::new(), [0.0; 2]);
    let (mut walks_first, mut walks_again) = (0, 0);
    for (name, text) in queries {
        let expected = |state: &str| -> Outcome<Vec<String>> {
            let mut rows: Vec<String> = serde_json::from_value(hits[name][state].clone())?;
            rows.sort_unstable();
            Ok(rows)
        };
        let (published, pending) = (expected("published")?, expected("pending")?);
        let prepared = PreparedQuery::parse(&crate::tsv_request(text))?;
        let (mut first, mut again, mut last) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..runs {
            let id = sessions.begin(None)?;
            let updates = updates.lines().map(SparqlUpdateRequest::new);
            let added = sessions.add(&id, None, updates.map(StatementOp::Update).collect());
            if !added.map_err(|refused| format!("{refused:?}"))? {
                return Err("the transaction is gone".into());
            }
            let (before, revision) = (walks(store)?, store.current_revision());
            let mut walked = 0;
            for read in 0..=AGAIN {
                let mut out = Vec::new();
                let at = Instant::now();
                let ops = sessions.pending(&id, None).ok_or("no transaction")?;
                let request = StatementsRequest {
                    session: Some(id.clone()),
                    ..StatementsRequest::new(ops)
                };
                store.run_query_pending(&request, &prepared, &token, &mut out)?;
                match read {
                    0 => first.push(at.elapsed()),
                    _ => again.push(at.elapsed()),
                }
                last = rows(&out);
                if last != pending {
                    failed.push(format!("{name}: search {read} in the transaction"));
                }
                if read == 0 {
                    walked = walks(store)? - before;
                    between()?;
                }
            }
            walks_first = walks_first.max(walked);
            walks_again = walks_again.max(walks(store)? - before - walked);
            if store.current_revision() != revision {
                failed.push(format!("{name}: a commit beside the transaction"));
            }
            sessions.rollback(&id, None);
        }
        let mut out = Vec::new();
        store.run_query(&prepared, &token, &mut out)?;
        if rows(&out) != published {
            failed.push(format!("{name}: published, after the rollbacks"));
        }
        let of = |some: &[String], others: &[String]| {
            let changed = some.iter().filter(|row| !others.contains(row));
            changed.filter(|row| last.contains(row)).count()
        };
        let (added, removed) = (of(&pending, &published), of(&published, &pending));
        let [first, again] = [first, again].map(|mut t| percentiles(&mut t).0);
        sums = [sums[0] + first, sums[1] + again];
        sections.push(format!(
            "{name:?}: {{\"first_p50_ms\": {first:.4}, \"again_p50_ms\": {again:.4}, \"rows\": {}, \
             \"added_found\": {added}, \"removed_found\": {removed}}}",
            last.len()
        ));
    }
    failed.dedup();
    let proof = verdict(&failed, true);
    let [first, again] = sums;
    eprintln!("in a transaction: first {first:.3} ms, again {again:.3} ms; {proof}");
    Ok(format!(
        "{{\"first_p50_ms\": {first:.4}, \"again_p50_ms\": {again:.4}, \"walks_first\": {walks_first}, \
         \"walks_again\": {walks_again}, \"proof\": {proof:?}, {}}}",
        sections.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use nrese_store::{BulkLoadRequest, GraphTarget, StoreConfig, StoreService};
    use serde_json::Value;

    /// The section over 3,000 generated documents: with their updates or without, and with a commit
    /// beside each transaction after its first search or without.
    fn measured(updates: bool, commit: bool) -> Value {
        let dir = tempfile::tempdir().expect("a directory");
        let data = dir.path().join("data.nt");
        let path = data.display().to_string();
        let args = ["text", &path, "docs=3000", "transaction=1"].map(str::to_owned);
        crate::generate::main(&args).expect("generated");
        let store = StoreService::new(StoreConfig::in_memory()).expect("a store");
        let load = |file, graph| BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph,
            invalid: None,
        };
        let request = load(data.clone(), GraphTarget::DefaultGraph);
        store.bulk_load(&request).expect("loaded");
        let file = dir.path().join("data.nt.small.ru");
        if !updates {
            std::fs::write(&file, "").expect("emptied");
        }
        let queries = ["word", "phrase"].map(|name| {
            let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../benches/fast/queries");
            let query = format!("{root}/search-in-transaction/{name}.rq");
            (
                name.to_owned(),
                std::fs::read_to_string(query).expect("a query"),
            )
        });
        let (other, mut n) = (dir.path().join("other.nt"), 0);
        let section = super::measure(&store, &file, &queries, 2, || {
            n += 1;
            if commit {
                std::fs::write(&other, format!("<e:s{n}> <e:p> <e:o> .\n"))?;
                store.bulk_load(&load(other.clone(), GraphTarget::DefaultGraph))?;
            }
            Ok(())
        });
        serde_json::from_str(&section.expect("measured")).expect("JSON")
    }

    /// Spec: in its transaction a search finds the seven documents added and none of the three removed,
    /// and the next ones walk no documents again.
    #[test]
    fn a_transaction_s_search_finds_what_it_changed() {
        let section = measured(true, false);
        assert_eq!(section["proof"], "held");
        for query in ["word", "phrase"] {
            let found = (
                &section[query]["added_found"],
                &section[query]["removed_found"],
            );
            assert_eq!(found, (&7.into(), &0.into()), "{query}");
        }
        assert_eq!(section["walks_again"], 0);
    }

    /// Spec: a search that ignores its transaction isn't proven, nor one after someone else's commit: it is
    /// no repeated search.
    #[test]
    fn an_ignored_transaction_and_a_commit_between_two_searches_show() {
        let ignored = measured(false, false);
        assert!(
            ignored["proof"]
                .as_str()
                .is_some_and(|p| p.starts_with("failed: word: search 0"))
        );
        assert_eq!(ignored["phrase"]["removed_found"], 3);
        let beside = "failed: word: a commit beside the transaction; phrase: a commit beside the transaction";
        assert_eq!(measured(true, true)["proof"], beside);
    }
}
