//! Whether a bulk load spilled (`load_spilled`), in the engine's own words as it publishes the load. No
//! report says it, and the peak doesn't tell: a load that spills nothing peaks lower on a slower host,
//! down into the range of one that does.

use std::sync::{Arc, LazyLock, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Dispatch, Event, Level, Metadata, span};

const SPILLED: &str = "bulk load published from spilled chunks";
const WHOLE: &str = "bulk load published";

/// A second listener, as long as the process lives: with one alone, a message keeps for every thread
/// the answer of the first that reached it.
static SECOND: LazyLock<Dispatch> =
    LazyLock::new(|| Dispatch::new(tracing::subscriber::NoSubscriber::default()));

/// What `load` returns, and whether the bulk load it published on this thread had spilled: `None` where
/// the engine said neither, so that other words of its own are noticed.
pub fn spilled<R>(load: impl FnOnce() -> R) -> (R, Option<bool>) {
    LazyLock::force(&SECOND);
    let said = Arc::new(Mutex::new(None));
    let result = tracing::subscriber::with_default(Listener(Arc::clone(&said)), load);
    let said = *said.lock().expect("the listener's word");
    (result, said)
}

struct Listener(Arc<Mutex<Option<bool>>>);

impl tracing::Subscriber for Listener {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == Level::INFO && metadata.target().starts_with("nrese_engine")
    }

    fn event(&self, event: &Event<'_>) {
        struct Message(String);
        impl Visit for Message {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        if let SPILLED | WHOLE = message.0.as_str() {
            *self.0.lock().expect("the listener's word") = Some(message.0 == SPILLED);
        }
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[cfg(test)]
mod tests {
    use nrese_store::{BulkLoadRequest, GraphTarget, StoreConfig, StoreMode, StoreService};

    /// Spec (`budgets.bulk_load_memory`): past it a load's statements are sorted in chunks on disk; `0` is
    /// no limit, and a store in memory has no disk. Four statements, so that the spill is as short as one is.
    #[test]
    fn a_load_past_its_budget_is_told_from_one_without() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = dir.path().join("four.nt");
        let line = |i: i32| format!("<http://example.org/s{i}> <http://example.org/p> \"{i}\" .\n");
        std::fs::write(&data, (0..4).map(line).collect::<String>()).expect("written");
        let on_disk = StoreMode::OnDisk;
        for (name, mode, budget, spilled) in [
            ("spills", on_disk, 1, true),
            ("whole", on_disk, 0, false),
            ("memory", StoreMode::InMemory, 1, false),
        ] {
            let config = StoreConfig {
                mode,
                data_dir: dir.path().join(name),
                bulk_load_memory_bytes: budget,
                ..StoreConfig::in_memory()
            };
            let store = StoreService::new(config).expect("a new store");
            let request = BulkLoadRequest {
                files: vec![data.clone()],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: None,
            };
            let (report, said) = super::spilled(|| store.bulk_load(&request));
            assert_eq!(report.expect("loaded").inserted, 4, "{name}");
            assert_eq!(said, Some(spilled), "{name}");
        }
        assert_eq!(super::spilled(|| ()).1, None, "no load, no word");
    }
}
