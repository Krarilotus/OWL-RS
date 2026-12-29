//! Searches inside a client transaction (`--transaction FILE`, after the published queries): FILE's
//! updates, one a line, go into a transaction that is never committed, and each query is asked in it,
//! `--runs` times in a transaction of its own: the first time, then [`AGAIN`] times more. The first is
//! what a user waits for: a transaction only keeps its updates, and the first read after them parses and
//! applies them, and indexes their texts for its search. `first_p50_ms` and `again_p50_ms` are the
//! queries' medians summed; each query's own stand under its name.
//!
//! `proof` is `held` where every answer in the transaction was the documents that `DATA.hits.json`
//! names for it, the published answer after the rollbacks those published, and nobody committed beside a
//! transaction: its next searches would be first ones. `lists_first` and `lists_again` count the lists of
//! the transaction's documents that the engine built, walked or derived: the fewest at a first search,
//! the most at the next ones of a transaction.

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

/// The lists of documents a store's searches built so far. The engine counts them once a search of a
/// reader's scope has run: this one's scope is no graph, so it keeps nothing another could start from.
fn lists(store: &StoreService) -> Outcome<u64> {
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
    let stats = snapshot.text_corpus_stats();
    Ok(stats.walked + stats.derived)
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
    let (mut lists_first, mut lists_again) = (u64::MAX, 0);
    for (name, text) in queries {
        let expected = |state: &str| -> Outcome<Vec<String>> {
            let mut rows: Vec<String> = serde_json::from_value(hits[name][state].clone())?;
            rows.sort_unstable();
            Ok(rows)
        };
        let (published, pending) = (expected("published")?, expected("pending")?);
        let prepared = PreparedQuery::parse(&crate::tsv_request(text))?;
        let (mut first, mut again) = (Vec::new(), Vec::new());
        let (mut wrong, mut beside) = (0, false);
        for _ in 0..runs {
            let id = sessions.begin(None)?;
            let updates = updates.lines().map(SparqlUpdateRequest::new);
            let added = sessions.add(&id, None, updates.map(StatementOp::Update).collect());
            if !added.map_err(|refused| format!("{refused:?}"))? {
                return Err("the transaction is gone".into());
            }
            let (before, revision) = (lists(store)?, store.current_revision());
            let mut built = 0;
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
                wrong += usize::from(rows(&out) != pending);
                if read == 0 {
                    built = lists(store)? - before;
                    between()?;
                }
            }
            lists_first = lists_first.min(built);
            lists_again = lists_again.max(lists(store)? - before - built);
            beside |= store.current_revision() != revision;
            sessions.rollback(&id, None);
        }
        if wrong > 0 {
            failed.push(format!("{name}: {wrong} searches in the transaction"));
        }
        if beside {
            failed.push(format!("{name}: a commit beside the transaction"));
        }
        let mut out = Vec::new();
        store.run_query(&prepared, &token, &mut out)?;
        if rows(&out) != published {
            failed.push(format!("{name}: published, after the rollbacks"));
        }
        let [first, again] = [first, again].map(|mut t| percentiles(&mut t).0);
        sums = [sums[0] + first, sums[1] + again];
        sections.push(format!(
            "{name:?}: {{\"first_p50_ms\": {first:.4}, \"again_p50_ms\": {again:.4}}}"
        ));
    }
    let proof = verdict(&failed, true);
    let [first, again] = sums;
    eprintln!("in a transaction: first {first:.3} ms, again {again:.3} ms; {proof}");
    Ok(format!(
        "{{\"first_p50_ms\": {first:.4}, \"again_p50_ms\": {again:.4}, \"lists_first\": {lists_first}, \
         \"lists_again\": {lists_again}, \"proof\": {proof:?}, {}}}",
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

    /// Spec: in its transaction a search finds the documents as changed, the first one makes a list of them
    /// and the next ones use it.
    #[test]
    fn a_transaction_s_search_finds_what_it_changed() {
        let section = measured(true, false);
        assert_eq!(section["proof"], "held");
        assert!(section["lists_first"].as_u64() > Some(0));
        assert_eq!(section["lists_again"], 0);
    }

    /// Spec: a search that ignores its transaction isn't proven, nor one after someone else's commit: it is
    /// no repeated search and makes its list anew. Two transactions of six searches each.
    #[test]
    fn an_ignored_transaction_and_a_commit_between_two_searches_show() {
        let ignored =
            "failed: word: 12 searches in the transaction; phrase: 12 searches in the transaction";
        assert_eq!(measured(false, false)["proof"], ignored);
        let section = measured(true, true);
        let beside = "failed: word: a commit beside the transaction; phrase: a commit beside the transaction";
        assert_eq!(section["proof"], beside);
        assert!(section["lists_again"].as_u64() > Some(0));
    }
}
