//! Guard of what an upload holds while it is applied: a document's statements go to their
//! consumer (a write's transaction, the speculative one of a validation) as they are read,
//! never all at once as owned copies. A Turtle document with one long namespace and many
//! short statements names the same few terms each time; held as owned copies it costs
//! about 3 KB per 11-byte statement (the upload sizing's witness, 64 MiB of it about
//! 17 GiB). Read as it goes, it costs its dictionary entries and one statement. Measured
//! (`nrese_exec::measure`, every thread counts), so this file is a test binary of its own.

use std::sync::Arc;

use nrese_exec::measure;
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_store::{
    BulkLoadRequest, DatasetRestoreRequest, GraphResultFormat, GraphTarget, GraphWriteRequest,
    MutationCommand, MutationPipeline, MutationTicket, RdfPayload, Requester,
    ShaclValidationRequest, ShapesSource, StatementOp, StatementsRequest, StoreConfig,
    StoreService,
};

#[global_allocator]
static ALLOCATOR: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);

/// Statements in the document: held as owned copies, about 150 MB.
const STATEMENTS: usize = 50_000;
/// What applying it may take at its peak: its dictionary entries, one statement, the
/// transaction's few distinct quads, and the store's fixed working sets. Measured
/// (upload-r1-probe-3a374ba1, three runs each, the same each time): 14,966 bytes for the
/// Graph Store PUT, 14,926 into three contexts, 14,341 as request shapes, 3,590 as a
/// restore; before UPLOAD 155 to 632 MiB. 1 MiB is 70 times the most measured and
/// 155 times below the least of before.
const PEAK: usize = 1 << 20;
/// The least bound a smaller document gets: twice the most it measured at 5,000 statements
/// (33,063 bytes into three contexts).
const PEAK_FLOOR: usize = 64 << 10;

/// [`PEAK`] in proportion to a document of `statements`, at least [`PEAK_FLOOR`]. A 32-byte
/// copy per statement crosses it at both sizes tested here, 5,000 and 50,000 statements (1.8
/// and 1.6 times the bound); what doesn't grow with the document stays far below it.
fn peak_for(statements: usize) -> usize {
    // In u64: `PEAK * statements` passes `usize::MAX` on a 32-bit target at either size.
    let peak = PEAK as u64 * statements as u64 / STATEMENTS as u64;
    usize::try_from(peak).expect("at most PEAK").max(PEAK_FLOOR)
}

#[path = "it/support/tier.rs"]
mod tier;

/// The same statement repeated, its terms in a 1,000-character namespace.
fn long_prefix_turtle(statements: usize) -> Vec<u8> {
    let namespace = format!("http://example.com/{}/", "x".repeat(1_000));
    let mut document = format!("@prefix : <{namespace}> .\n");
    for _ in 0..statements {
        document.push_str(":s :p :o .\n");
    }
    document.into_bytes()
}

/// The same statements as N-Quads, as a restore reads them.
fn long_iri_nquads(statements: usize) -> Vec<u8> {
    let iri = format!("<http://example.com/{}/s>", "x".repeat(1_000));
    let line = format!("{iri} {iri} {iri} .\n");
    line.repeat(statements).into_bytes()
}

fn pipeline() -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(StoreService::new(StoreConfig::in_memory()).expect("store")),
        Arc::new(ReasonerService::new(ReasonerConfig::default())),
    )
}

fn apply(pipeline: &MutationPipeline, command: MutationCommand) -> usize {
    let (outcome, peak) =
        measure::measure(|| pipeline.apply(command, &Requester::all(), &MutationTicket::new()));
    outcome.expect("applied");
    peak
}

/// `peak`, of a document of `statements`, is below its bound ([`peak_for`]).
fn below(what: &str, peak: usize, statements: usize) {
    let bound = peak_for(statements);
    // The measurement, for the limit's calibration (run with --nocapture).
    eprintln!("measured: {what}: peak {peak} bytes, bound {bound}");
    assert!(
        peak < bound,
        "{what}: {peak} bytes at its peak for {statements} statements, more than {bound}"
    );
}

#[test]
fn a_graph_store_write_holds_no_copy_of_its_document() {
    if !measure::alone() {
        return;
    }
    let pipeline = pipeline();
    let payload = long_prefix_turtle(STATEMENTS);
    let peak = apply(
        &pipeline,
        MutationCommand::GraphWrite(GraphWriteRequest {
            target: GraphTarget::NamedGraph("http://example.com/g".to_owned()),
            format: GraphResultFormat::Turtle,
            base_iri: None,
            payload: payload.into(),
            replace: true,
        }),
    );
    below("Graph Store PUT", peak, STATEMENTS);
}

/// By default 5,000 statements; with `NRESE_CHECK_TIER=nightly`, 50,000. The bound is in
/// proportion.
#[test]
fn statements_added_into_contexts_hold_no_copy_of_their_document() {
    if !measure::alone() {
        return;
    }
    let pipeline = pipeline();
    let contexts = (0..3)
        .map(|i| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/c{i}")).into())
        .collect();
    let statements = if tier::nightly() { STATEMENTS } else { 5_000 };
    let peak = apply(
        &pipeline,
        MutationCommand::Statements(StatementsRequest::new(vec![StatementOp::Add {
            data: RdfPayload {
                payload: long_prefix_turtle(statements).into(),
                format: GraphResultFormat::Turtle,
                base_iri: None,
            },
            contexts,
        }])),
    );
    below("statements into three contexts", peak, statements);
}

/// By default 5,000 statements; with `NRESE_CHECK_TIER=nightly`, 50,000. The bound is in
/// proportion.
#[test]
fn a_restore_holds_no_copy_of_its_dataset() {
    if !measure::alone() {
        return;
    }
    let pipeline = pipeline();
    let statements = if tier::nightly() { STATEMENTS } else { 5_000 };
    let peak = apply(
        &pipeline,
        MutationCommand::Restore(DatasetRestoreRequest {
            format: nrese_store::DatasetBackupFormat::NQuads,
            payload: long_iri_nquads(statements),
        }),
    );
    below("restore", peak, statements);
}

#[test]
fn shapes_sent_with_a_validation_hold_no_copy_of_their_document() {
    if !measure::alone() {
        return;
    }
    let store = StoreService::new(StoreConfig::in_memory()).expect("store");
    let request = ShaclValidationRequest {
        shapes: ShapesSource::Payload {
            format: GraphResultFormat::Turtle,
            base_iri: None,
            payload: long_prefix_turtle(STATEMENTS),
        },
        ..ShaclValidationRequest::default()
    };
    let (outcome, peak) = measure::measure(|| {
        store.validate_shacl(
            &nrese_store::ReadScope::All,
            &request,
            &nrese_store::CancellationToken::new(),
        )
    });
    outcome.expect("validated");
    below("request shapes", peak, STATEMENTS);
}

fn varint(mut value: u32, out: &mut Vec<u8>) {
    while value > 0x7f {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A Binary RDF document declaring one plain literal of `literal` bytes, then `statements`
/// statements `:s<i> :p` whose object refers to it.
fn one_value_many_statements(literal: usize, statements: u32) -> Vec<u8> {
    let mut bytes = b"BRDF".to_vec();
    bytes.extend_from_slice(&2i32.to_be_bytes());
    bytes.push(5);
    bytes.extend_from_slice(b"UTF-8");
    bytes.extend_from_slice(&[3, 0, 3]);
    varint(literal as u32, &mut bytes);
    bytes.extend(std::iter::repeat_n(b'x', literal));
    for i in 0..statements {
        bytes.push(1);
        for iri in [
            format!("http://example.com/s{i}"),
            "http://example.com/p".to_owned(),
        ] {
            bytes.push(1);
            varint(iri.len() as u32, &mut bytes);
            bytes.extend_from_slice(iri.as_bytes());
        }
        bytes.extend_from_slice(&[6, 0, 0]);
    }
    bytes.push(127);
    bytes
}

/// Statements of a Binary RDF document that refer to one declared value hold it a few times
/// at once on an upload, never once per statement: the upload takes them as they are read.
/// Measured against the same statements referring to a short value.
#[test]
fn an_upload_of_statements_referring_to_one_declared_value_holds_it_a_few_times() {
    if !measure::alone() {
        return;
    }
    const LONG: usize = 1 << 20;
    let upload = |literal: usize| {
        apply(
            &pipeline(),
            MutationCommand::GraphWrite(GraphWriteRequest {
                target: GraphTarget::DefaultGraph,
                format: GraphResultFormat::BinaryRdf,
                base_iri: None,
                payload: one_value_many_statements(literal, 512).into(),
                replace: true,
            }),
        )
    };
    let (short, long) = (upload(16), upload(LONG));
    eprintln!("measured: {short} bytes with a short value, {long} with a long one");
    assert!(
        long < short + 8 * LONG,
        "{long} bytes held with a long value, {short} with a short one"
    );
}

/// A bulk load of statements referring to one declared value holds a bounded number of the
/// copies they make of it, however many statements: in the batch it is reading and in the
/// batches waiting to be interned, on one thread (where every batch waits) and on several.
/// A long value and many references to a shorter one, each measured against the same
/// statements referring to a short value.
#[test]
fn a_bulk_load_of_statements_referring_to_one_declared_value_holds_few_copies() {
    if !measure::alone() {
        return;
    }
    let dir = tempfile::tempdir().expect("dir");
    // One worker and several, whatever the process's own pool has.
    let pool = |threads| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("a pool")
    };
    let (one_thread, several) = (pool(1), pool(4));
    let bulk = |literal: usize, statements: u32, alone: bool| {
        let path = dir.path().join(format!("{literal}-{statements}.brf"));
        std::fs::write(&path, one_value_many_statements(literal, statements)).expect("file");
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        let load = || {
            store.bulk_load(&BulkLoadRequest {
                files: vec![path.clone()],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: None,
            })
        };
        let (outcome, peak) = measure::measure(|| match alone {
            true => one_thread.install(load),
            false => several.install(load),
        });
        assert_eq!(outcome.expect("loaded").inserted, u64::from(statements));
        peak
    };
    for (long, statements) in [(1 << 20, 512), (1 << 10, 256 << 10)] {
        for alone in [true, false] {
            let what = format!("{statements} statements, one thread {alone}");
            let short = bulk(16, statements, alone);
            let held = bulk(long, statements, alone);
            eprintln!("measured: {what}: {short} bytes with a short value, {held} with a long one");
            assert!(
                held < short + (128 << 20),
                "{what}: {held} bytes held with a long value, {short} with a short one"
            );
        }
    }
    // Short values in many statements: on one thread the batches waiting hold their
    // statements' slots as well as their terms, and the bound counts both, so one thread
    // holds about what several do.
    let statements = 2 << 20;
    let (alone, several) = (bulk(16, statements, true), bulk(16, statements, false));
    eprintln!("measured: {statements} short statements: {alone} bytes alone, {several} on several");
    assert!(
        alone < several + (32 << 20),
        "{statements} short statements: {alone} bytes held on one thread, {several} on several"
    );
}
