"""Add a timer at the store's SHACL call in a disposable benchmark checkout."""

import argparse
from pathlib import Path


TIMER = """
thread_local! {
    static BENCH_GATE: std::cell::Cell<Option<(u128, String)>> = const {
        std::cell::Cell::new(None)
    };
}

#[doc(hidden)]
pub fn bench_gate_sample() -> Option<(u128, String)> {
    BENCH_GATE.take()
}
"""

CALL = "        let report = match crate::shacl::introduced(tx, shapes_graph, resources, ticket) {"
TIMED_CALL = """        let started = std::time::Instant::now();
        let report = crate::shacl::introduced(tx, shapes_graph, resources, ticket);
        let elapsed = started.elapsed().as_nanos();
        let findings = match &report {
            Ok(Some((report, _))) if report.conforms() => String::new(),
            Ok(Some((report, _))) => format!("{report:?}"),
            Ok(None) => "no SHACL report".to_owned(),
            Err(error) => format!("{error:?}"),
        };
        crate::BENCH_GATE.set(Some((elapsed, findings)));
        let report = match report {"""


def instrument(root):
    lib = root / "crates/nrese-store/src/lib.rs"
    pipeline = root / "crates/nrese-store/src/mutation/pipeline.rs"
    source = pipeline.read_text(encoding="utf-8")
    if source.count(CALL) != 1 or "fn bench_gate_sample" in lib.read_text(encoding="utf-8"):
        raise SystemExit("expected one uninstrumented SHACL call")
    pipeline.write_text(source.replace(CALL, TIMED_CALL), encoding="utf-8")
    with lib.open("a", encoding="utf-8") as file:
        file.write(TIMER)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    instrument(parser.parse_args().checkout)
