use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::case::{Case, Evaluation};
use super::gaps::{Allowances, EntryPoint, Gap, Kind, Location};
use super::observe::{Deviation, clean_deviation, compare, difference};
use super::stops::Outcome;
use super::{draw, matrix, shrink, witnesses};

/// Draws per invocation; each seed draws different cases. Every second one has no equality
/// ([`draw::case`]).
const DRAWS: u64 = 128;

pub(super) enum Verdict {
    /// With the numbers of evaluations whose change introduces a result, introduces a focus-node
    /// failure, and starts from a state that conforms: draws that never do test little.
    Pass {
        introducing: usize,
        failing: usize,
        from_clean: usize,
    },
    /// The first deviation, stop or error: its step, entry point and delta.
    Fail(String),
}

/// Runs every step of `case` through both entry points and compares each exactly with full
/// validation, in a store that names the terms as they occur and in one given a second order
/// of the fresh names. Only a verified entry of `gaps` at `location`, the case's own selector,
/// accepts a deviation, and an entry there that accepts none is closed. Last, the two stores
/// must validate alike ([`by_order`]), except with equality: a stack then holds the closure over
/// each class's lowest id, which a drawn stack isn't in both (`nrese-store`'s
/// `order_of_names_tests` compares the orders over real closures).
pub(super) fn check(case: &Case, location: &str, gaps: &[Gap]) -> Verdict {
    let [evaluations, reversed] = match case.run_in_both_orders() {
        Ok(evaluations) => evaluations,
        Err(error) => return Verdict::Fail(format!("error: {error}")),
    };
    for (order, evaluations) in [("", &evaluations), ("in the second order, ", &reversed)] {
        if let Err(deviation) = against_full(evaluations, location, gaps) {
            return Verdict::Fail(format!("{order}{deviation}"));
        }
    }
    if !case.equality
        && let Some(difference) = by_order(&evaluations, &reversed)
    {
        return Verdict::Fail(difference);
    }
    let introduces = |evaluation: &&Evaluation| {
        let new = |key| !evaluation.before.results.contains_key(key);
        evaluation.after.results.keys().any(new)
    };
    let fails = |evaluation: &&Evaluation| {
        let before = &evaluation.before.failures;
        let more = |(failure, count): (&String, &usize)| {
            *count > before.get(failure).copied().unwrap_or_default()
        };
        evaluation.after.failures.iter().any(more)
    };
    Verdict::Pass {
        introducing: evaluations.iter().filter(introduces).count(),
        failing: evaluations.iter().filter(fails).count(),
        from_clean: (evaluations.iter().filter(|e| e.before.conforms())).count(),
    }
}

/// Each change report of one store against full validation of the same store: the first deviation
/// no entry of `gaps` accepts, or the entry that accepted none.
fn against_full(evaluations: &[Evaluation], location: &str, gaps: &[Gap]) -> Result<(), String> {
    let mut allowance = Allowances::default();
    for evaluation in evaluations {
        let at = format!("step {}, {:?}", evaluation.step, evaluation.entry);
        let Outcome::Report(actual) = &evaluation.actual else {
            return Err(format!("{at}: unexpected stop {:?}", evaluation.actual));
        };
        let whole = evaluation.entry == EntryPoint::Shapes;
        let said = clean_deviation(&evaluation.before, &evaluation.after, actual, whole);
        if let Some(wrong) = said {
            return Err(format!("{at}: {wrong}"));
        }
        let deviation = compare(&evaluation.before, &evaluation.after, actual);
        let here = Location {
            case: location,
            step: evaluation.step,
            entry: evaluation.entry,
        };
        for kind in [Kind::Result, Kind::Failure] {
            if !kind.select(&deviation).is_empty()
                && allowance.forgive(gaps, &here, kind, &deviation).is_none()
            {
                return Err(format!("{at}: {deviation:?}"));
            }
        }
    }
    let ran = BTreeSet::from([location.to_owned()]);
    match allowance.unused(gaps, &ran).first() {
        Some(closed) => Err(format!("{closed} shows nothing: fixed, delete the entry")),
        None => Ok(()),
    }
}

/// Spec (SHACL section 3.4: a report is a function of the data graph and the shapes graph):
/// full validation and the change report say the same of `evaluations`' store and of the one
/// given a second order of its fresh names. Every copy of a result counts. The first difference,
/// the terms as they occur expected against the second order.
fn by_order(evaluations: &[Evaluation], reversed: &[Evaluation]) -> Option<String> {
    evaluations.iter().zip(reversed).find_map(|(one, other)| {
        let at = format!("step {}, {:?}, across the orders", one.step, one.entry);
        let (Outcome::Report(actual), Outcome::Report(actual_reversed)) =
            (&one.actual, &other.actual)
        else {
            return Some(format!("{at}: unexpected stop {:?}", other.actual));
        };
        [
            ("full before", &one.before, &other.before),
            ("full after", &one.after, &other.after),
            ("change report", actual, actual_reversed),
        ]
        .into_iter()
        .find_map(|(what, one, other)| {
            let deviation = difference(one, other);
            (deviation != Deviation::default()).then(|| format!("{at}, {what}: {deviation:?}"))
        })
    })
}

/// Where a failing case's fixtures go: a path its replay line determines, made safe for
/// every file system (a selector holds `:`).
fn fixture_dir(outer: &str, selector: &str) -> PathBuf {
    let name = Path::new(selector.strip_prefix("saved:").unwrap_or(selector))
        .file_name()
        .map_or_else(|| selector.into(), |name| name.to_string_lossy());
    let safe: String = format!("{outer}-{name}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    std::env::var_os("FLEET_OUT")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
        .join("shacl-change-differential/seeded_random_changes")
        .join(safe)
}

/// Writes `case` as fixture `file` in `dir`, with its replay command beside it.
fn save(dir: &Path, file: &str, id: &str, case: &Case, signature: &str, replay: &str) {
    fs::create_dir_all(dir).expect("fixture directory");
    let text = witnesses::fixture(id, case, signature, replay);
    fs::write(dir.join(file), text).expect("write fixture");
    let command = file.replace(".toml", ".replay.txt");
    fs::write(dir.join(command), format!("{replay}\n")).expect("write replay command");
}

/// The command that replays `case` of `test`: the first line of its panic.
pub(super) fn replay(test: &str, outer: &str, case: &str) -> String {
    format!(
        "NRESE_FUZZ_SEED={outer} NRESE_SHACL_CASE={case} cargo test --locked -p nrese-shacl \
         --test it change_differential::{test} -- --exact"
    )
}

/// Runs the draws, or the draw or saved case `NRESE_SHACL_CASE` names. A matrix row's
/// selector runs that row, so every selector runs a case or fails.
pub(super) fn run() {
    let outer = nrese_seed::seed().unwrap_or(0).to_string();
    let selector = std::env::var("NRESE_SHACL_CASE").ok();
    let replaying = selector.is_some();
    type Draw = (String, Case, Option<String>);
    let draws: Box<dyn Iterator<Item = Draw>> = match selector.as_deref() {
        // Drawn on (up to ten times as many) until a draw introduces a result, so that the
        // batch never compares nothing new whatever the seed (as `incremental_tests` do).
        None => Box::new((0..DRAWS * 10).map(|index| (index.to_string(), draw::case(index), None))),
        Some(row) if row.starts_with("row:") => return matrix::run(),
        Some(saved) if saved.starts_with("saved:") => {
            let (case, recorded) = witnesses::load(&saved["saved:".len()..]);
            Box::new(std::iter::once((saved.into(), case, recorded)))
        }
        Some(index) => {
            let index = (index.parse::<u64>().ok())
                .filter(|index| *index < DRAWS * 10)
                .unwrap_or_else(|| panic!("no case matches NRESE_SHACL_CASE={index}"));
            Box::new(std::iter::once((
                index.to_string(),
                draw::case(index),
                None,
            )))
        }
    };
    // Only a verified entry at its own selector accepts a deviation in a saved case.
    // No entry names a draw.
    let saved = selector
        .as_deref()
        .is_some_and(|case| case.starts_with("saved:"));
    let gaps = if saved {
        witnesses::verified_gaps()
    } else {
        Vec::new()
    };
    let (mut equality, mut shapes_edits, mut inferred_edits, mut introducing) = (0, 0, 0, 0);
    let (mut count, mut controls, mut failing, mut from_clean) = (0, 0, 0, 0);
    let mut failures = Vec::new();
    for draw in draws {
        if !replaying && count >= DRAWS && introducing > 0 && failing > 0 && from_clean > 0 {
            break;
        }
        count += 1;
        let (selector, case, recorded) = (&draw.0, &draw.1, &draw.2);
        equality += usize::from(case.equality);
        for step in &case.steps {
            shapes_edits += usize::from(step.shapes.is_some());
            controls += usize::from(step.shapes.is_none() && step.edits_the_shapes_graph());
            inferred_edits += usize::from(!step.infer.is_empty() || !step.retract.is_empty());
        }
        let verdict = check(case, selector, &gaps);
        // A saved fixture must still show what it recorded.
        if let (Some(recorded), Verdict::Pass { .. }) = (recorded, &verdict) {
            let replay = replay("seeded_random_changes", &outer, selector);
            failures.push(format!(
                "{replay}\nchanged: the saved case recorded {recorded}, now it shows none"
            ));
            continue;
        }
        match verdict {
            Verdict::Pass {
                introducing: results,
                failing: brought,
                from_clean: conforming,
            } => {
                introducing += results;
                failing += brought;
                from_clean += conforming;
            }
            Verdict::Fail(signature) => {
                let replay = replay("seeded_random_changes", &outer, selector);
                let changed = (recorded.as_ref())
                    .filter(|recorded| **recorded != signature)
                    .map(|recorded| format!("\nchanged: the saved case recorded {recorded}"))
                    .unwrap_or_default();
                let dir = fixture_dir(&outer, selector);
                save(&dir, "original.toml", selector, case, &signature, &replay);
                // Only the first failing draw is shrunk; later ones and saved cases are kept.
                let draw = !selector.starts_with("saved:");
                let shrunk = (draw && failures.is_empty()).then(|| {
                    let shrunk = shrink::shrink(case, &signature);
                    let minimal = dir.join("minimal.toml");
                    let saved = format!("saved:{}", minimal.display());
                    let command = self::replay("seeded_random_changes", &outer, &saved);
                    save(
                        &dir,
                        "minimal.toml",
                        selector,
                        &shrunk.case,
                        &signature,
                        &command,
                    );
                    format!(
                        "\nshrunk in {} attempts{}",
                        shrunk.attempts,
                        if shrunk.ran_out {
                            ", budget ran out"
                        } else {
                            ""
                        }
                    )
                });
                failures.push(format!(
                    "{replay}\n{signature}{changed}\nfixtures: {}{}",
                    dir.display(),
                    shrunk.unwrap_or_default()
                ));
            }
        }
    }
    println!(
        "{count} draws: {equality} with equality, {shapes_edits} shapes edits, {controls} \
         ordinary edits of the shapes graph, {inferred_edits} inferred edits, {introducing} \
         evaluations introducing results, {failing} introducing focus-node failures, \
         {from_clean} from a state that conforms"
    );
    if let Some(first) = failures.first() {
        panic!("{first}\n{} of {count} draws deviate", failures.len());
    }
    assert!(
        replaying || introducing > 0,
        "no draw of {count} introduced a result: the batch compared nothing new"
    );
    assert!(
        replaying || failing > 0,
        "no draw of {count} introduced a focus-node failure: the batch compared none"
    );
    assert!(
        replaying || from_clean > 0,
        "no draw of {count} started from a state that conforms: the batch compared none"
    );
}
