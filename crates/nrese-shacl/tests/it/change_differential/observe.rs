use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use nrese_engine::Snapshot;
use nrese_rdf::{Literal, NamedNode, Term};
use nrese_shacl::{PropertyPath, ValidationReport, ValidationResult};
use serde::Deserialize;

use super::gaps::EntryPoint;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ResultTerm {
    Rdf(Term),
    FreshBlank,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ResultKey {
    pub focus: ResultTerm,
    pub path: Option<PropertyPath>,
    pub value: Option<ResultTerm>,
    pub shape: ResultTerm,
    pub constraint: Option<ResultTerm>,
    pub component: NamedNode,
    pub severity: NamedNode,
    pub messages: Vec<Literal>,
}

pub(crate) struct Observer<'a> {
    before: &'a Snapshot,
    after: &'a Snapshot,
    fresh_value: bool,
}

impl<'a> Observer<'a> {
    pub(crate) fn new(before: &'a Snapshot, after: &'a Snapshot, fresh_value: bool) -> Self {
        Self {
            before,
            after,
            fresh_value,
        }
    }

    fn term(&self, term: &Term, fresh_allowed: bool) -> Result<ResultTerm, String> {
        if matches!(term, Term::BlankNode(_))
            && self.before.lookup(term.as_ref()).is_none()
            && self.after.lookup(term.as_ref()).is_none()
        {
            return if fresh_allowed {
                Ok(ResultTerm::FreshBlank)
            } else {
                Err(format!("unexpected fresh blank node {term}"))
            };
        }
        Ok(ResultTerm::Rdf(term.clone()))
    }

    fn key(&self, result: &ValidationResult) -> Result<ResultKey, String> {
        let mut messages = result.messages.clone();
        messages.sort();
        Ok(ResultKey {
            focus: self.term(&result.focus_node, false)?,
            path: result.path.clone(),
            value: result
                .value
                .as_ref()
                .map(|term| self.term(term, self.fresh_value))
                .transpose()?,
            shape: self.term(&result.source_shape, false)?,
            constraint: result
                .source_constraint
                .as_ref()
                .map(|term| self.term(term, false))
                .transpose()?,
            component: result.component.clone(),
            severity: result.severity.clone(),
            messages,
        })
    }

    pub(crate) fn observe(&self, report: &ValidationReport) -> Result<Observation, String> {
        let results = report
            .results
            .iter()
            .map(|result| self.key(result))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Observation {
            results: counts(results),
            failures: counts(report.failures.iter().cloned()),
        })
    }
}

fn counts<K: Ord>(values: impl IntoIterator<Item = K>) -> BTreeMap<K, usize> {
    let mut counts = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    counts
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Observation {
    pub results: BTreeMap<ResultKey, usize>,
    pub failures: BTreeMap<String, usize>,
}

impl Observation {
    pub(crate) fn result_set(&self) -> BTreeSet<ResultKey> {
        self.results.keys().cloned().collect()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Direction {
    Missed,
    Extra,
    Duplicate,
    Mixed,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
pub(crate) struct Count {
    pub expected: usize,
    pub actual: usize,
}

/// A deviation's reader sees each key's direction beside its counts.
impl fmt::Debug for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let direction = match self.direction() {
            Direction::Missed => "missed",
            Direction::Extra => "extra",
            Direction::Duplicate => "duplicate",
            Direction::Mixed => "mixed",
        };
        write!(
            f,
            "{direction} (expected {}, actual {})",
            self.expected, self.actual
        )
    }
}

impl Count {
    pub(crate) fn direction(self) -> Direction {
        if self.actual < self.expected {
            Direction::Missed
        } else if self.expected == 0 {
            Direction::Extra
        } else {
            Direction::Duplicate
        }
    }
}

pub(crate) type Delta = BTreeMap<String, Count>;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Deviation {
    pub results: Delta,
    pub failures: Delta,
}

fn delta<K: Clone + Ord>(
    expected: &BTreeMap<K, usize>,
    actual: &BTreeMap<K, usize>,
    label: impl Fn(&K) -> String,
) -> Delta {
    let keys: BTreeSet<_> = expected.keys().chain(actual.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let expected = expected.get(key).copied().unwrap_or_default();
            let actual = actual.get(key).copied().unwrap_or_default();
            (expected != actual).then(|| (label(key), Count { expected, actual }))
        })
        .collect()
}

/// Whether a failure is graph-wide: an unsupported `sh:entailment`, which has no focus node
/// and fails every validation (SHACL §1.5).
fn graph_wide(failure: &str) -> bool {
    failure.starts_with("the shapes graph asks for the entailment regime")
}

/// What `entry` is expected to report, given the full validations `before` and `after`.
/// Results: each key new after, once. Failures: the graph-wide ones after, always. Focus-node
/// failures: on a shapes change (C2, whole validation), each one after less a copy for each
/// the state before had; on a data change (C1, the affected walk), at most the ones after,
/// since only the nodes the change reaches are evaluated (rows pin the exact count).
pub(crate) fn compare(
    entry: EntryPoint,
    before: &Observation,
    after: &Observation,
    actual: &Observation,
) -> Deviation {
    let expected = after
        .results
        .keys()
        .filter(|key| !before.results.contains_key(*key))
        .cloned()
        .map(|key| (key, 1))
        .collect();
    let mut failures = BTreeMap::new();
    for (failure, &count) in &after.failures {
        let expected = match entry {
            _ if graph_wide(failure) => count,
            EntryPoint::Shapes => {
                count.saturating_sub(before.failures.get(failure).copied().unwrap_or_default())
            }
            EntryPoint::Data => {
                count.min(actual.failures.get(failure).copied().unwrap_or_default())
            }
        };
        if expected > 0 {
            failures.insert(failure.clone(), expected);
        }
    }
    Deviation {
        results: delta(&expected, &actual.results, |key| format!("{key:?}")),
        failures: delta(&failures, &actual.failures, Clone::clone),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Spec: the SHACL change differential expects one copy of each introduced
    // key and, on a shapes change, every post-state failure the state before didn't have,
    // repeated failures included.
    #[test]
    fn compare_counts_results_and_failures_independently() {
        let node = NamedNode::new_unchecked("urn:focus");
        let term = ResultTerm::Rdf(node.clone().into());
        let key = ResultKey {
            focus: term.clone(),
            path: None,
            value: None,
            shape: term,
            constraint: None,
            component: node.clone(),
            severity: node,
            messages: vec![],
        };
        let before = Observation::default();
        let after = Observation {
            results: BTreeMap::from([(key.clone(), 3)]),
            failures: BTreeMap::from([("validation failed".into(), 2)]),
        };
        let actual = Observation {
            results: BTreeMap::from([(key, 2)]),
            failures: BTreeMap::from([("validation failed".into(), 1)]),
        };
        let deviation = compare(EntryPoint::Shapes, &before, &after, &actual);
        assert_eq!(
            deviation.results.values().copied().collect::<Vec<_>>(),
            [Count {
                expected: 1,
                actual: 2
            }]
        );
        assert_eq!(
            deviation.failures,
            BTreeMap::from([(
                "validation failed".into(),
                Count {
                    expected: 2,
                    actual: 1
                }
            )])
        );
    }

    // Spec (design 9a §6.3): a focus-node failure the state before had too is not a shapes
    // change's; a data change reports focus-node failures only where it reaches, so fewer
    // than the full validation's, never more; a graph-wide failure is expected of both.
    #[test]
    fn failures_are_expected_by_entry_point() {
        let (focus, wide) = (
            "a SPARQL constraint at focus node <urn:n>: failed",
            "the shapes graph asks for the entailment regime <urn:e> (sh:entailment), \
             which this processor doesn't support",
        );
        let observed = |failures: &[(&str, usize)]| Observation {
            results: BTreeMap::new(),
            failures: failures.iter().map(|&(f, n)| (f.to_owned(), n)).collect(),
        };
        let both = observed(&[(focus, 1), (wide, 1)]);
        let count = |expected, actual| Count { expected, actual };
        for (entry, actual, deviation) in [
            (EntryPoint::Shapes, observed(&[(wide, 1)]), vec![]),
            (
                EntryPoint::Shapes,
                observed(&[(focus, 1), (wide, 1)]),
                vec![(focus, count(0, 1))],
            ),
            (EntryPoint::Shapes, observed(&[]), vec![(wide, count(1, 0))]),
            (EntryPoint::Data, observed(&[(wide, 1)]), vec![]),
            (
                EntryPoint::Data,
                observed(&[(focus, 2), (wide, 1)]),
                vec![(focus, count(1, 2))],
            ),
            (
                EntryPoint::Data,
                observed(&[(focus, 1)]),
                vec![(wide, count(1, 0))],
            ),
        ] {
            let expected: Delta = deviation
                .into_iter()
                .map(|(failure, count)| (failure.to_owned(), count))
                .collect();
            assert_eq!(
                compare(entry, &both, &both, &actual).failures,
                expected,
                "{entry:?}: {:?}",
                actual.failures
            );
        }
    }

    // Spec: a deviation names each key's direction (missed, duplicate, extra) with its
    // expected and actual counts.
    #[test]
    fn a_deviation_names_each_direction() {
        let count = |expected, actual| Count { expected, actual };
        let deviation = Deviation {
            results: BTreeMap::from([
                ("lost".into(), count(1, 0)),
                ("repeated".into(), count(1, 2)),
                ("unexpected".into(), count(0, 1)),
            ]),
            failures: BTreeMap::from([("failed".into(), count(2, 1))]),
        };
        assert_eq!(
            format!("{deviation:?}"),
            "Deviation { results: {\"lost\": missed (expected 1, actual 0), \
             \"repeated\": duplicate (expected 1, actual 2), \
             \"unexpected\": extra (expected 0, actual 1)}, \
             failures: {\"failed\": missed (expected 2, actual 1)} }"
        );
    }
}
