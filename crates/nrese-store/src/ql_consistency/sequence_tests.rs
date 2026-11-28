//! Replay the original QL differential seeds against a fresh publication.
//! Generate the input with sequence_export.rs before running this ignored test.
use super::*;
use nrese_rdf::NamedNodeRef;
use nrese_rdf_io::{RdfFormat, RdfParser};

#[test]
#[ignore = "the prototype supplies the 102,000 batches"]
fn product_matches_fresh_over_prototype_sequences() {
    use std::io::BufRead as _;
    let input = std::fs::File::open(
        std::env::var_os("QL_SEQUENCE_INPUT")
            .expect("QL_SEQUENCE_INPUT names the prototype's sequence export"),
    )
    .unwrap();
    let mut lines = std::io::BufReader::new(input)
        .lines()
        .map(Result::unwrap)
        .peekable();
    let (mut sequences, mut batches, mut local_writes, mut shortcut_writes) = (0, 0, 0, 0);
    let mut failures = Vec::new();
    let budget = Budget::unlimited();
    while let Some(line) = lines.next() {
        let Some(("sequence", id)) = line.split_once('\t') else {
            panic!("{line}")
        };
        sequences += 1;
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut previous: Option<QlAssessment> = None;
        let mut batch = 0;
        while lines.peek().is_some_and(|line| line.starts_with("batch\t")) {
            let import = lines.next().unwrap();
            let mut tx = engine.transaction();
            let unresolved = import
                .split('\t')
                .skip(1)
                .filter(|iri| !iri.is_empty())
                .map(|iri| tx.intern(NamedNodeRef::new_unchecked(iri).into()))
                .collect::<BTreeSet<_>>();
            while lines
                .peek()
                .is_some_and(|line| line.starts_with("+\t") || line.starts_with("-\t"))
            {
                let op = lines.next().unwrap();
                let quad = RdfParser::from_format(RdfFormat::NQuads)
                    .for_reader(&op.as_bytes()[2..])
                    .next()
                    .unwrap()
                    .unwrap();
                if op.starts_with('+') {
                    tx.insert(quad.as_ref());
                } else {
                    tx.remove(quad.as_ref());
                }
            }
            let binding = || Binding {
                budget: &budget,
                unresolved: &unresolved,
                custom_rules: false,
            };
            let pending = tx.pending_snapshot();
            let fresh = decide(&pending, binding(), &|| false).unwrap();
            let maintained = previous
                .as_ref()
                .map_or_else(
                    || Ok(None),
                    |base| {
                        if unresolved == base.unresolved {
                            base.maintain(&tx, &|| false)
                        } else {
                            Ok(None)
                        }
                    },
                )
                .unwrap();
            let next = if let Some(maintained) = maintained {
                let base = previous.as_ref().unwrap();
                let changed = tx.inserted().next().is_some() || tx.deleted().next().is_some();
                local_writes += usize::from(changed);
                shortcut_writes += usize::from(
                    changed
                        && base.verdict == Verdict::Consistent
                        && tx.inserted().next().is_none(),
                );
                Some(maintained)
            } else if let Some(base) = previous.as_ref()
                && let Some(invalid) = base.invalid_after(&tx, &|| false).unwrap()
            {
                Some(decide_from_witness(&pending, binding(), &|| false, invalid).unwrap())
            } else {
                None
            };
            let matches = next.as_ref().is_none_or(|candidate| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    candidate.assert_fresh(&fresh);
                }))
                .is_ok()
            });
            if !matches {
                if failures.len() < 50
                    && let Some(folder) = std::env::var_os("QL_SEQUENCE_FAILURES")
                {
                    eprintln!("FAIL sequence {id}, batch {batch}");
                    let seed = id.split_whitespace().next().unwrap();
                    let folder = std::path::PathBuf::from(folder);
                    let before = tx
                        .base()
                        .quads_for_pattern_in(
                            nrese_engine::ReadModel::Asserted,
                            &nrese_engine::QuadPattern::all(),
                        )
                        .map(|quad| format!("{} .\n", tx.base().decode_quad(quad).unwrap()))
                        .collect::<String>();
                    let change = tx
                        .deleted()
                        .map(|quad| (false, quad))
                        .chain(tx.inserted().map(|quad| (true, quad)))
                        .map(|(add, quad)| {
                            format!(
                                "{}\t{} .\n",
                                if add { "+" } else { "-" },
                                tx.decode_quad(quad).unwrap()
                            )
                        })
                        .collect::<String>();
                    std::fs::write(
                        folder.join(format!("case-{seed}-{batch}-before.nq")),
                        before,
                    )
                    .unwrap();
                    std::fs::write(
                        folder.join(format!("case-{seed}-{batch}-changes.tsv")),
                        change,
                    )
                    .unwrap();
                }
                failures.push((id.to_owned(), batch));
                previous = Some(fresh);
            } else {
                previous = Some(next.unwrap_or(fresh));
            }
            tx.commit().unwrap();
            batches += usize::from(batch > 0);
            batch += 1;
        }
    }
    println!(
        "sequences={sequences} batches={batches} fact_local={local_writes} shortcuts={shortcut_writes} failures={}",
        failures.len()
    );
    assert_eq!(sequences, 5100);
    assert_eq!(batches, 102000);
    assert!(
        shortcut_writes >= 1000,
        "the qualification must exercise the deletion shortcut"
    );
    assert!(
        failures.is_empty(),
        "first failures: {:?}",
        failures.iter().take(10).collect::<Vec<_>>()
    );
}
