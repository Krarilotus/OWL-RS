//! The hypertableau driver of classification (docs/design/owl2-dl.md §7), in phases:
//!
//! 1. **Consistency** of the whole ontology, once. Without nominals the individuals can't
//!    change a subsumption of a consistent ontology (a model of the terminology and one of
//!    the ontology combine as a disjoint union), so the tests then run on the terminology
//!    alone ([`super::Options::tbox_only`]).
//! 2. **Satisfiability** of each class, in waves over the workers, most specific classes
//!    first (by their known subsumers): the model of a class `C` gives `C`'s known
//!    subsumers (its deterministic label) and possible ones (its label), and every other
//!    element of it cuts the possible subsumers of the classes in its label. A class seen
//!    in a model is satisfiable and needs no test of its own.
//! 3. **`owl:Thing`:** the classes in every label seen are its candidates.
//! 4. **Subsumption tests** of the candidates `P(C) \ K(C)` of each class, most general
//!    first: `C ⊓ ¬D` refuted is `C ⊑ D` (and `D`'s known subsumers with it); a model of it
//!    rules out `D`'s known subclasses and every candidate its label leaves out.
//!
//! Everything a test can't decide (a budget, a part of the ontology left out) is
//! reported, never guessed: the taxonomy then holds what was proven.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::limits::Limit;

use nrese_owl::{Normalised, Ontology, Term};

use super::consistency::{self, Decided};
use super::known::{self, Lower};
use super::{Classification, Deadline, Options, Profile, Taxonomy};
use crate::tableau::{
    Answer, At, Base, From, Labels, Omissions, Prepared, Probe, ProbeOutcome, Want,
};
use crate::verdict::Verdict;

/// A class's state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Not known to be satisfiable yet.
    Open,
    Sat,
    Unsat,
    /// A test couldn't decide (why).
    Unknown(String),
}

pub(crate) struct Driver<'a> {
    ontology: &'a Ontology,
    normalised: &'a Normalised,
    classes: &'a [Term],
    options: &'a Options,
    deadline: Deadline,
    profile: Profile,
    incomplete: Vec<String>,
    /// Whether a phase gave up where the run's deadline or cancellation held
    /// ([`Taxonomy::stopped`]).
    stopped: bool,
    status: Vec<Status>,
    /// Known subsumers per class (sorted, without the class).
    known: Vec<Vec<u32>>,
    /// Possible subsumers per class (sorted), `None` before any model had the class.
    possible: Vec<Option<Vec<u32>>>,
    /// The classes in every label seen (`owl:Thing`'s possible subsumers).
    top_possible: Option<Vec<u32>>,
    /// `owl:Thing`'s subsumers where the Horn part has all of them.
    top_known: Option<Vec<u32>>,
}

impl<'a> Driver<'a> {
    pub(crate) fn new(
        ontology: &'a Ontology,
        normalised: &'a Normalised,
        classes: &'a [Term],
        options: &'a Options,
        deadline: Deadline,
    ) -> Self {
        let n = classes.len();
        Self {
            ontology,
            normalised,
            classes,
            options,
            deadline,
            profile: Profile {
                path: "tableau",
                classes: n,
                threads: options.workers.width(),
                ..Profile::default()
            },
            incomplete: Vec::new(),
            stopped: false,
            status: vec![Status::Open; n],
            known: vec![Vec::new(); n],
            possible: vec![None; n],
            top_possible: None,
            top_known: None,
        }
    }

    fn config(&self) -> crate::tableau::Config {
        self.deadline.config(&self.options.tableau)
    }

    /// A phase gave up: stopped where the run's deadline or cancellation holds (a test's
    /// own timeout is no stop of the run's).
    fn gave_up(&mut self) {
        self.stopped |= self.config().stopped().is_some();
    }

    pub(crate) fn classify(mut self) -> Taxonomy {
        let started = Instant::now();
        super::trace("lower bound");
        // Known subsumers from the Horn part (perhaps all of them).
        let mut exact = false;
        let mut lower_top = Vec::new();
        if self.options.horn_lower_bound {
            let t = Instant::now();
            let core = self.options.core(self.deadline.budget(
                self.options,
                // Unlimited: half of what is left of the deadline.
                Some(self.options.lower_bound_timeout.unwrap_or(Duration::MAX)),
            ));
            if let Some(lower) = known::horn_lower_bound(
                self.normalised,
                self.classes,
                &core,
                &self.options.workers,
                self.options.tableau.cancel.clone(),
            ) {
                if lower.inconsistent {
                    return self.inconsistent();
                }
                let shortcut = self.options.exact_lower_bound;
                exact = shortcut && lower.exact;
                lower_top.clone_from(&lower.top);
                if shortcut && lower.top_exact {
                    self.top_known = Some(lower.top.clone());
                }
                self.apply_lower(&lower, shortcut);
            }
            self.profile.lower_bound = t.elapsed();
        }
        // Axioms every test leaves out (an irregular role hierarchy, …): no test can show a
        // class satisfiable or a subsumption absent, so the lower bound is the answer, now,
        // instead of after a search whose every "no" is unsupported.
        let left_out = crate::tableau::left_out(self.ontology, self.normalised);
        if !left_out.is_empty() {
            let why = left_out.messages().join("; ");
            self.incomplete
                .push(format!("consistency not decided (unsupported): {why}"));
            if self.top_known.is_none() {
                self.incomplete
                    .push(format!("owl:Thing not decided (unsupported): {why}"));
            }
            for s in &mut self.status {
                if matches!(s, Status::Open) {
                    *s = Status::Unknown(format!("unsupported: {why}"));
                }
            }
            let known = self.known.clone();
            let consistency = Verdict::Unknown(format!("unsupported: {why}"));
            let mut taxonomy = self.finish(&known, &lower_top, consistency, started);
            taxonomy.left_out = left_out;
            return taxonomy;
        }
        super::trace("consistency");
        // 1. Consistency: the context core where it can, else the hypertableau.
        let t = Instant::now();
        let by_core = if self.options.context_core {
            consistency::by_context_core(
                self.ontology,
                self.normalised,
                self.classes,
                &self.config(),
                &self.options.core(self.deadline.budget(self.options, None)),
                &self.options.workers,
            )
        } else {
            None
        };
        if matches!(by_core, Some(Decided::Inconsistent)) {
            return self.inconsistent();
        }
        // Decided by the context core, else by the hypertableau below.
        let mut consistency = Verdict::Consistent;
        let full = if by_core.is_none() || !exact {
            match super::prepare_program(
                self.ontology,
                self.normalised,
                self.classes,
                &[],
                &self.config(),
            ) {
                Ok(program) => {
                    self.profile.compile += program.compile_time();
                    Some(program)
                }
                // What was found so far holds; no test says more.
                Err(gave_up) => {
                    self.stopped |= gave_up.stopped;
                    self.incomplete.push(gave_up.why.clone());
                    let known = self.known.clone();
                    let unknown = Verdict::Unknown(gave_up.why);
                    return self.finish(&known, &lower_top, unknown, started);
                }
            }
        } else {
            None
        };
        let mut base = None;
        match by_core {
            Some(_) => self.profile.consistency_by = "context-core",
            None => {
                let program = full.as_ref().expect("tableau consistency program");
                let (out, retained) = program.consistency_with_base(
                    &self.config(),
                    Want {
                        elements: self.options.model_pruning && !exact,
                        individuals: false,
                        detached: false,
                    },
                    !exact && self.needs_base(program),
                );
                base = retained;
                self.profile.tests += 1;
                self.profile.add(&out.telemetry);
                self.profile.consistency_by = "tableau";
                match &out.answer {
                    Answer::Inconsistent => return self.inconsistent(),
                    Answer::Consistent => {}
                    other => {
                        self.gave_up();
                        self.incomplete.push(format!(
                            "consistency not decided ({}): {}",
                            other.class(),
                            reason(other)
                        ));
                        consistency =
                            Verdict::Unknown(format!("{}: {}", other.class(), reason(other)));
                    }
                }
                if let Some(labels) = &out.labels {
                    self.observe(labels, None);
                }
            }
        }
        self.profile.consistency = t.elapsed();
        let (subsumers, top) = if exact {
            // The Horn part's taxonomy is the terminology's, and the individuals can't
            // change it (no nominals in an exact part).
            self.profile.exact = true;
            for s in &mut self.status {
                if *s == Status::Open {
                    *s = Status::Sat;
                }
            }
            (self.known.clone(), lower_top)
        } else {
            self.tableau_phases(
                full.as_ref().expect("non-exact program"),
                base,
                by_core.is_some(),
                lower_top,
            )
        };
        self.finish(&subsumers, &top, consistency, started)
    }

    /// The taxonomy from the subsumers and `owl:Thing`'s equivalents found, with what
    /// stays undecided.
    fn finish(
        mut self,
        subsumers: &[Vec<u32>],
        top: &[u32],
        consistency: Verdict,
        started: Instant,
    ) -> Taxonomy {
        let mut c = Classification::new(self.classes.to_vec(), consistency);
        for (i, found) in subsumers.iter().enumerate() {
            if self.status[i] == Status::Unsat {
                c.unsatisfiable.push(self.classes[i]);
                continue;
            }
            // Undecided classes keep what was proven of them.
            let proven = if found.is_empty() {
                &self.known[i]
            } else {
                found
            };
            for &d in proven {
                c.subsumptions
                    .push((self.classes[i], self.classes[d as usize]));
            }
        }
        let unknown = self
            .status
            .iter()
            .filter(|s| matches!(s, Status::Unknown(_) | Status::Open))
            .count();
        if unknown > 0 {
            let why = self.status.iter().find_map(|s| match s {
                Status::Unknown(w) => Some(w.clone()),
                _ => None,
            });
            self.incomplete.push(format!(
                "{unknown} classes not decided ({})",
                why.unwrap_or_else(|| Limit::Time.reached("the deadline passed"))
            ));
        }
        // Complete despite a phase that gave up (the tests after it found the rest): kept.
        let stopped = self.stopped && !self.incomplete.is_empty();
        c.top = top.iter().map(|&t| self.classes[t as usize]).collect();
        c.subsumptions.sort_unstable();
        c.subsumptions.dedup();
        c.unsatisfiable.sort_unstable();
        c.top.sort_unstable();
        self.profile.total = started.elapsed();
        Taxonomy {
            classification: c,
            stopped,
            incomplete: self.incomplete,
            profile: self.profile,
            left_out: Omissions::default(),
        }
    }

    /// Phases 2 to 4 on the hypertableau: the subsumers of each class and `owl:Thing`'s.
    fn terminology_first(&self, full: &Prepared) -> bool {
        self.options.tbox_only
            && has_facts(self.normalised)
            && (!full.features().nominals || self.options.detached_probes)
    }

    fn needs_base(&self, full: &Prepared) -> bool {
        self.options.reuse_model
            && full.has_individuals()
            && (!self.terminology_first(full) || full.features().nominals)
    }

    fn tableau_phases<'p>(
        &mut self,
        full: &'p Prepared,
        mut base: Option<Base<'p>>,
        consistency_by_core: bool,
        lower_top: Vec<u32>,
    ) -> (Vec<Vec<u32>>, Vec<u32>) {
        super::trace("tableau programs");
        let tbox;
        let nominals = full.features().nominals;
        let terminology_first = self.terminology_first(full);
        // The context verdict had no tableau state to retain. Build it once only
        // where full probes can use it; an auxiliary unknown is not a refutation.
        if consistency_by_core && self.needs_base(full) {
            let (out, retained) = full.consistency_with_base(
                &self.config(),
                Want {
                    elements: self.options.model_pruning,
                    ..Want::default()
                },
                true,
            );
            base = retained;
            self.profile.tests += 1;
            self.profile.add(&out.telemetry);
            if let Some(labels) = &out.labels {
                self.observe(labels, None);
            }
        }
        let first = if terminology_first {
            let mut terminology = self.normalised.clone();
            terminology.facts = Default::default();
            tbox = match super::prepare_program(
                self.ontology,
                &terminology,
                self.classes,
                &[],
                &self.config(),
            ) {
                Ok(program) => program,
                Err(gave_up) => {
                    self.stopped |= gave_up.stopped;
                    self.incomplete.push(gave_up.why);
                    return (self.known.clone(), lower_top);
                }
            };
            self.profile.compile += tbox.compile_time();
            self.profile.tbox_only = true;
            // With nominals, the individuals can matter: a model counts only where the
            // probed part is detached from them, else the test runs again with them.
            Some((&tbox, nominals))
        } else {
            None
        };
        let tests = Tests {
            first,
            base,
            full,
            detached: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            from_model: AtomicU64::new(0),
            from_deterministic: AtomicU64::new(0),
        };
        let tests = &tests;
        // 2. Satisfiability.
        super::trace("satisfiability");
        let t = Instant::now();
        self.satisfiability(tests);
        self.profile.satisfiability = t.elapsed();
        // 3. owl:Thing.
        super::trace("owl:Thing");
        let t = Instant::now();
        let top = match self.top_known.take() {
            Some(top) => top,
            None => {
                // A test that gave up shows less than the Horn part proved.
                let mut top = self.top(tests);
                union_into(&mut top, &lower_top);
                top
            }
        };
        self.profile.top = t.elapsed();
        // 4. Subsumption tests.
        super::trace("subsumption tests");
        let t = Instant::now();
        let subsumers = self.subsumptions(tests, &top);
        self.profile.subsumption = t.elapsed();
        self.profile.detached = tests.detached.load(Relaxed);
        self.profile.fallbacks = tests.fallbacks.load(Relaxed);
        self.profile.from_model = tests.from_model.load(Relaxed);
        self.profile.from_deterministic = tests.from_deterministic.load(Relaxed);
        (subsumers, top)
    }

    fn inconsistent(self) -> Taxonomy {
        let mut c = Classification::new(self.classes.to_vec(), Verdict::Inconsistent);
        c.unsatisfiable = self.classes.to_vec();
        // The verdict is decided whatever the deadline left.
        Taxonomy {
            classification: c,
            stopped: false,
            incomplete: self.incomplete,
            profile: self.profile,
            left_out: Omissions::default(),
        }
    }

    fn apply_lower(&mut self, lower: &Lower, shortcut: bool) {
        for (i, k) in lower.known.iter().enumerate() {
            union_into(&mut self.known[i], k);
            if lower.unsat[i] {
                self.status[i] = Status::Unsat;
            } else if shortcut && lower.exact_for[i] {
                // Its saturation reaches nothing left out: satisfiable, and its known
                // subsumers are all.
                self.status[i] = Status::Sat;
                self.possible[i] = Some(self.known[i].clone());
                self.profile.exact_classes += 1;
            }
        }
        self.profile.lower_known = lower.known.iter().map(Vec::len).sum();
        self.profile.lower_unsat = lower.unsat.iter().filter(|&&u| u).count();
    }

    /// Takes what a model shows: the probed class's label (`probed`), every other
    /// element's.
    fn observe(&mut self, labels: &Labels, probed: Option<u32>) {
        if let Some(c) = probed {
            let label = &labels.probe;
            let mut known = label.known.clone();
            known.retain(|&k| k != c);
            union_into(&mut self.known[c as usize], &known);
            self.see(&label.classes);
        }
        if self.options.model_pruning {
            for label in &labels.elements {
                self.see(label);
            }
        }
    }

    /// One element's label: each class in it is satisfiable, with no subsumer outside it.
    fn see(&mut self, label: &[u32]) {
        intersect_opt(&mut self.top_possible, label);
        for &b in label {
            let b = b as usize;
            if self.status[b] == Status::Open {
                self.status[b] = Status::Sat;
            }
            intersect_opt(&mut self.possible[b], label);
        }
        self.profile.labels_seen += 1;
    }

    fn satisfiability(&mut self, tests: &Tests<'_, '_>) {
        let n = self.classes.len();
        // Most specific first: their models show their superclasses.
        let mut order: Vec<u32> = (0..n as u32).collect();
        order.sort_by_key(|&c| std::cmp::Reverse(self.known[c as usize].len()));
        let wave = self.options.workers.width() * 2;
        let mut at = 0;
        while at < order.len() {
            if self.deadline.passed() {
                self.stopped = true;
                return;
            }
            let mut batch = Vec::with_capacity(wave);
            while at < order.len() && batch.len() < wave {
                let c = order[at];
                at += 1;
                match self.status[c as usize] {
                    Status::Open => batch.push(c),
                    // Seen in a model: satisfiable. Its own model still pays where it has
                    // candidates left: one test for its known subsumers instead of one
                    // per candidate.
                    Status::Sat if !self.options.skip_seen || self.has_candidates(c) => {
                        batch.push(c);
                    }
                    _ => {}
                }
            }
            if batch.is_empty() {
                continue;
            }
            let config = self.config();
            let want = Want {
                elements: self.options.model_pruning,
                individuals: false,
                detached: false,
            };
            let outcomes: Vec<(u32, ProbeOutcome)> = self.options.workers.map(&batch, |&c| {
                let probe = Probe {
                    at: At::Fresh,
                    positive: std::slice::from_ref(&c),
                    negative: &[],
                };
                (c, tests.probe(&probe, &config, want))
            });
            for (c, out) in outcomes {
                self.profile.tests += 1;
                self.profile.sat_tests += 1;
                self.profile.add(&out.telemetry);
                match out.answer {
                    Answer::Inconsistent => self.status[c as usize] = Status::Unsat,
                    Answer::Consistent => {
                        self.status[c as usize] = Status::Sat;
                        if let Some(labels) = &out.labels {
                            self.observe(labels, Some(c));
                        }
                    }
                    other => {
                        self.gave_up();
                        self.status[c as usize] =
                            Status::Unknown(format!("{}: {}", other.class(), reason(&other)));
                    }
                }
            }
        }
        self.profile.sat_skipped = n - self.profile.sat_tests as usize;
    }

    /// Whether `c` has possible subsumers that aren't known.
    fn has_candidates(&self, c: u32) -> bool {
        let known = &self.known[c as usize];
        self.possible[c as usize].as_ref().is_some_and(|p| {
            p.iter()
                .any(|&d| d != c && known.binary_search(&d).is_err())
        })
    }

    /// The classes equivalent to `owl:Thing`.
    fn top(&mut self, tests: &Tests<'_, '_>) -> Vec<u32> {
        let config = self.config();
        let out = tests.probe(
            &Probe {
                at: At::Fresh,
                positive: &[],
                negative: &[],
            },
            &config,
            Want::default(),
        );
        self.profile.tests += 1;
        let mut top: Vec<u32> = Vec::new();
        match (&out.answer, &out.labels) {
            (Answer::Consistent, Some(labels)) => {
                intersect_opt(&mut self.top_possible, &labels.probe.classes);
                top = labels.probe.known.clone();
            }
            (Answer::Inconsistent, _) => {
                // Not reached for a consistent ontology: a fresh element always exists.
                self.incomplete
                    .push("a fresh element is refuted in a consistent ontology".into());
                return top;
            }
            (other, _) => {
                self.gave_up();
                self.incomplete.push(format!(
                    "owl:Thing not decided ({}): {}",
                    other.class(),
                    reason(other)
                ));
                return top;
            }
        }
        let candidates: Vec<u32> = self
            .top_possible
            .clone()
            .unwrap_or_default()
            .into_iter()
            .filter(|c| top.binary_search(c).is_err())
            .collect();
        for d in candidates {
            if self.deadline.passed() {
                self.stopped = true;
                self.incomplete
                    .push("owl:Thing's candidates: the deadline".into());
                break;
            }
            let out = tests.probe(
                &Probe {
                    at: At::Fresh,
                    positive: &[],
                    negative: std::slice::from_ref(&d),
                },
                &config,
                Want::default(),
            );
            self.profile.tests += 1;
            self.profile.candidate_tests += 1;
            match out.answer {
                Answer::Inconsistent => {
                    insert_sorted(&mut top, d);
                }
                Answer::Consistent => {}
                other => {
                    self.gave_up();
                    self.incomplete.push(format!(
                        "owl:Thing ⊑ class {d} not decided ({}): {}",
                        other.class(),
                        reason(&other)
                    ));
                }
            }
        }
        top
    }

    /// The subsumers of every satisfiable class.
    fn subsumptions(&mut self, tests: &Tests<'_, '_>, top: &[u32]) -> Vec<Vec<u32>> {
        let n = self.classes.len();
        let unsat: Vec<bool> = self.status.iter().map(|s| *s == Status::Unsat).collect();
        let config = self.config();
        let todo: Vec<u32> = (0..n as u32)
            .filter(|&c| self.status[c as usize] == Status::Sat)
            .collect();
        let this = &*self;
        let results: Vec<(u32, Vec<u32>, Stats)> = this.options.workers.map(&todo, |&c| {
            let (s, stats) = this.subsumers_of(tests, c, top, &unsat, &config);
            (c, s, stats)
        });
        let mut out = vec![Vec::new(); n];
        for (c, s, stats) in results {
            self.profile.tests += stats.tests;
            self.profile.candidate_tests += stats.tests;
            self.profile.candidates += stats.candidates;
            self.profile.positive += stats.positive;
            self.profile.pruned += stats.pruned;
            if let Some(why) = stats.undecided {
                self.stopped |= stats.stopped;
                self.status[c as usize] = Status::Unknown(why);
            }
            out[c as usize] = s;
        }
        out
    }

    /// `C`'s subsumers: the known ones, `owl:Thing`'s, and the candidates the tests prove.
    fn subsumers_of(
        &self,
        tests: &Tests<'_, '_>,
        c: u32,
        top: &[u32],
        unsat: &[bool],
        config: &crate::tableau::Config,
    ) -> (Vec<u32>, Stats) {
        let mut stats = Stats::default();
        let mut s = self.known[c as usize].clone();
        union_into(&mut s, top);
        let possible = match &self.possible[c as usize] {
            Some(p) => p.clone(),
            None => {
                stats.undecided = Some("no model of the class".into());
                return (s, stats);
            }
        };
        let mut candidates: Vec<u32> = possible
            .into_iter()
            .filter(|&d| d != c && !unsat[d as usize] && s.binary_search(&d).is_err())
            .collect();
        stats.candidates = candidates.len() as u64;
        // Most general first.
        candidates.sort_by_key(|&d| (self.known[d as usize].len(), d));
        let mut out: Vec<bool> = vec![false; candidates.len()];
        for i in 0..candidates.len() {
            let d = candidates[i];
            if out[i] || s.binary_search(&d).is_ok() {
                continue;
            }
            if self.deadline.passed() {
                stats.undecided = Some("the deadline".into());
                stats.stopped = true;
                break;
            }
            let probe = Probe {
                at: At::Fresh,
                positive: std::slice::from_ref(&c),
                negative: std::slice::from_ref(&d),
            };
            let result = tests.probe(&probe, config, Want::default());
            stats.tests += 1;
            match result.answer {
                Answer::Inconsistent => {
                    stats.positive += 1;
                    insert_sorted(&mut s, d);
                    union_into(&mut s, &self.known[d as usize]);
                }
                Answer::Consistent => {
                    out[i] = true;
                    let label = result.labels.map(|l| l.probe.classes).unwrap_or_default();
                    for j in i + 1..candidates.len() {
                        if out[j] {
                            continue;
                        }
                        let e = candidates[j];
                        // E ⊑ D known: C ⋢ E. E outside the model's label: C ⋢ E.
                        if self.known[e as usize].binary_search(&d).is_ok()
                            || label.binary_search(&e).is_err()
                        {
                            out[j] = true;
                            stats.pruned += 1;
                        }
                    }
                }
                other => {
                    stats.undecided = Some(format!("{}: {}", other.class(), reason(&other)));
                    stats.stopped |= config.stopped().is_some();
                }
            }
        }
        s.retain(|&d| d != c);
        (s, stats)
    }
}

/// The programs class tests run on, cheapest first:
/// 1. the terminology alone, where it says enough: always without nominals; with them,
///    a refutation, or a model whose probed part is detached from the individuals
///    ([`crate::tableau::Labels::detached`]);
/// 2. the individuals' part built once ([`Base`]): from their model, else from their
///    deterministic state;
/// 3. the whole program from scratch (no base).
struct Tests<'p, 't> {
    /// The terminology's program, and whether its models must be detached.
    first: Option<(&'t Prepared, bool)>,
    base: Option<Base<'p>>,
    full: &'p Prepared,
    /// Tests the terminology answered with a detached model, tests that went on with the
    /// individuals, and of those, how many the base answered from the model or from the
    /// deterministic state.
    detached: AtomicU64,
    fallbacks: AtomicU64,
    from_model: AtomicU64,
    from_deterministic: AtomicU64,
}

impl Tests<'_, '_> {
    fn probe(
        &self,
        probe: &Probe<'_>,
        config: &crate::tableau::Config,
        want: Want,
    ) -> ProbeOutcome {
        // The detached attempt and its fallback share the test's one deadline; a test
        // whose wave was queued past it does no work.
        let config = &*config.started();
        if let Some(why) = config.stopped() {
            return ProbeOutcome::stopped(why);
        }
        let mut previous = crate::tableau::Telemetry::default();
        if let Some((terminology, check)) = self.first {
            let want_first = Want {
                detached: check,
                ..want
            };
            let out = terminology.probe(probe, config, want_first);
            if !check {
                return out;
            }
            match &out.answer {
                // Refuted without the assertions: refuted with them.
                Answer::Inconsistent => return out,
                Answer::Consistent if out.labels.as_ref().is_some_and(|l| l.detached) => {
                    self.detached.fetch_add(1, Relaxed);
                    return out;
                }
                _ => {}
            }
            self.fallbacks.fetch_add(1, Relaxed);
            previous = out.telemetry;
        }
        let mut out = match self
            .base
            .as_ref()
            .and_then(|b| b.probe(probe, config, want))
        {
            Some((out, from)) => {
                let counter = match from {
                    From::Model => &self.from_model,
                    From::Deterministic => &self.from_deterministic,
                };
                counter.fetch_add(1, Relaxed);
                out
            }
            None => self.full.probe(probe, config, want),
        };
        out.telemetry.accumulate(&previous);
        out
    }
}

#[derive(Debug, Default)]
struct Stats {
    tests: u64,
    candidates: u64,
    positive: u64,
    pruned: u64,
    undecided: Option<String>,
    /// Whether a test gave up where the run's deadline or cancellation held.
    stopped: bool,
}

fn has_facts(n: &Normalised) -> bool {
    let f = &n.facts;
    !(f.concepts.is_empty()
        && f.roles.is_empty()
        && f.data.is_empty()
        && f.same.is_empty()
        && f.different.is_empty()
        && f.not_roles.is_empty()
        && f.not_data.is_empty())
}

pub(crate) fn reason(answer: &Answer) -> &str {
    match answer {
        Answer::Unsupported(why) | Answer::GaveUp(why) => why,
        _ => "",
    }
}

// Sorted sets of class indexes -------------------------------------------------------------

pub(crate) fn union_into(a: &mut Vec<u32>, b: &[u32]) {
    if b.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => {
                out.push(a[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(b[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    *a = out;
}

pub(crate) fn intersect_opt(a: &mut Option<Vec<u32>>, b: &[u32]) {
    match a {
        None => *a = Some(b.to_vec()),
        Some(v) => {
            let mut j = 0;
            v.retain(|&x| {
                while j < b.len() && b[j] < x {
                    j += 1;
                }
                j < b.len() && b[j] == x
            });
        }
    }
}

pub(crate) fn insert_sorted(a: &mut Vec<u32>, x: u32) {
    if let Err(i) = a.binary_search(&x) {
        a.insert(i, x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_probe_observes_the_operation_deadline_even_with_a_base() {
        use nrese_owl::{Axiom, ClassExpr, ExprId};
        let mut ontology = Ontology::default();
        let class = ExprId(ontology.classes.intern(ClassExpr::Class(1)));
        ontology.axioms.push(Axiom::ClassAssertion(class, 100));
        let prepared = Prepared::new(&ontology, &nrese_owl::normalise(&ontology), &[1], &[100]);
        let config = crate::tableau::Config::default();
        let (_, base) = prepared.consistency_with_base(&config, Want::default(), true);
        assert!(base.is_some());
        let tests = Tests {
            first: Some((&prepared, true)),
            base,
            full: &prepared,
            detached: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            from_model: AtomicU64::new(0),
            from_deterministic: AtomicU64::new(0),
        };
        let probe = Probe {
            at: At::Fresh,
            positive: &[0],
            negative: &[],
        };
        let expired = crate::tableau::Config {
            deadline: Some(Instant::now()),
            ..config
        };
        let out = tests.probe(&probe, &expired, Want::default());
        assert!(matches!(out.answer, Answer::GaveUp(_)));
        assert!(out.labels.is_none());
        assert_eq!(out.telemetry.nodes_created, 0);
        assert_eq!(tests.fallbacks.load(Relaxed), 0);
        assert_eq!(tests.from_model.load(Relaxed), 0);
    }

    /// What the Horn part proved holds whatever stops the run after it: a stop while the
    /// hypertableau's program is compiled keeps the pairs and the classes with no instance.
    #[test]
    fn a_stop_compiling_the_program_keeps_what_the_horn_part_proved() {
        use nrese_owl::{Axiom, ClassExpr};
        let mut o = Ontology::default();
        let [a, b, c, x, none] =
            [1, 2, 3, 4, 5].map(|t| nrese_owl::ExprId(o.classes.intern(ClassExpr::Class(t))));
        let nothing = nrese_owl::ExprId(o.classes.intern(ClassExpr::Nothing));
        let either = nrese_owl::ExprId(o.classes.intern(ClassExpr::Or(vec![b, c])));
        for (sub, sup) in [(a, b), (b, c), (none, nothing), (x, either)] {
            o.axioms.push(Axiom::SubClassOf(sub, sup));
            o.sources.push(Vec::new());
        }
        // No time for a test or its program; the Horn part has the run's, unlimited.
        let options = Options {
            tableau: crate::tableau::Config {
                timeout: Some(Duration::ZERO),
                ..crate::tableau::Config::default()
            },
            timeout: None,
            ..Options::default()
        };
        let taxonomy = crate::classify::classify(&o, &options);
        assert!(!taxonomy.complete(), "premise: the program is stopped");
        let found = &taxonomy.classification;
        for pair in [(1, 2), (1, 3), (2, 3)] {
            assert!(found.subsumptions.contains(&pair), "{pair:?}: {found:?}");
        }
        assert_eq!(found.unsatisfiable, [5], "{found:?}");
    }

    /// The same stop where the Horn part gave nothing, as where the time ends in it: what the
    /// ontology states, and what follows from that by transitivity alone, is at hand without any
    /// engine. The answer lists it and says that it isn't complete.
    #[test]
    #[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
    fn a_stop_compiling_the_program_keeps_what_the_ontology_states() {
        use nrese_owl::{Axiom, ClassExpr, ExprId};
        let mut o = Ontology::default();
        let [a, b, c, x] = [1, 2, 3, 4].map(|t| ExprId(o.classes.intern(ClassExpr::Class(t))));
        let either = ExprId(o.classes.intern(ClassExpr::Or(vec![b, c])));
        for (sub, sup) in [(a, b), (b, c), (x, either)] {
            o.axioms.push(Axiom::SubClassOf(sub, sup));
            o.sources.push(Vec::new());
        }
        // No time for a test or its program, and no Horn part.
        let options = Options {
            tableau: crate::tableau::Config {
                timeout: Some(Duration::ZERO),
                ..crate::tableau::Config::default()
            },
            timeout: None,
            horn_lower_bound: false,
            ..Options::default()
        };
        let taxonomy = crate::classify::classify(&o, &options);
        assert!(!taxonomy.complete(), "premise: the program is stopped");
        let found = &taxonomy.classification.subsumptions;
        for pair in [(1, 2), (2, 3), (1, 3)] {
            assert!(found.contains(&pair), "{pair:?}: {found:?}");
        }
    }

    /// The same where the test of a fresh element gives up: a class the Horn part proved
    /// equivalent to `owl:Thing` stays one. No renaming makes the union and the disjointness
    /// Horn, so the part is never the whole answer.
    #[test]
    fn a_probe_of_a_fresh_element_that_gives_up_keeps_the_universal_classes_proved() {
        use nrese_owl::{Axiom, ClassExpr, ExprId};
        let mut o = Ontology::default();
        let [t, b, c, d] = [1, 2, 3, 4].map(|t| ExprId(o.classes.intern(ClassExpr::Class(t))));
        let thing = ExprId(o.classes.intern(ClassExpr::Thing));
        let nothing = ExprId(o.classes.intern(ClassExpr::Nothing));
        let any = ExprId(o.classes.intern(ClassExpr::Or(vec![b, c, d])));
        let all = ExprId(o.classes.intern(ClassExpr::And(vec![b, c, d])));
        for (sub, sup) in [(thing, t), (thing, any), (all, nothing)] {
            o.axioms.push(Axiom::SubClassOf(sub, sup));
            o.sources.push(Vec::new());
        }
        let options = Options {
            tableau: crate::tableau::Config {
                max_branch_points: Some(0),
                ..crate::tableau::Config::default()
            },
            ..Options::default()
        };
        let taxonomy = crate::classify::classify(&o, &options);
        let top = &taxonomy.classification.top;
        assert_eq!(top, &[1], "{:?}", taxonomy.incomplete);
        assert!(!taxonomy.complete(), "premise: the test gives up");
    }

    /// The same where the program without the individuals is what a stop cuts short: the
    /// classes the Horn part proved equivalent to `owl:Thing` stay.
    #[test]
    fn a_stop_preparing_the_terminology_keeps_the_universal_classes_proved() {
        use nrese_owl::{Axiom, ClassExpr, ExprId};
        let mut o = Ontology::default();
        let class = ExprId(o.classes.intern(ClassExpr::Class(1)));
        o.axioms.push(Axiom::ClassAssertion(class, 100));
        let normalised = nrese_owl::normalise(&o);
        let classes = [1];
        let full = Prepared::new(&o, &normalised, &classes, &[]);
        let options = Options {
            tableau: crate::tableau::Config {
                timeout: Some(Duration::ZERO),
                ..crate::tableau::Config::default()
            },
            ..Options::default()
        };
        let mut driver = Driver::new(&o, &normalised, &classes, &options, Deadline::new(None));
        assert!(driver.terminology_first(&full), "premise");
        let (_, top) = driver.tableau_phases(&full, None, true, vec![0]);
        assert!(
            !driver.incomplete.is_empty(),
            "premise: the program is stopped"
        );
        assert_eq!(top, [0]);
    }

    /// Spec ([`Taxonomy::stopped`]): a phase its run's cancellation cut short leaves the
    /// taxonomy marked stopped, though the run has no deadline at all.
    #[test]
    fn a_satisfiability_phase_its_cancellation_cut_short_marks_the_taxonomy_stopped() {
        use nrese_owl::{Axiom, ClassExpr, ExprId};
        let mut ontology = Ontology::default();
        let a = ExprId(ontology.classes.intern(ClassExpr::Class(1)));
        let b = ExprId(ontology.classes.intern(ClassExpr::Class(2)));
        ontology.axioms.push(Axiom::SubClassOf(a, b));
        ontology.sources = vec![Vec::new()];
        let normalised = nrese_owl::normalise(&ontology);
        let classes = [1, 2];
        let prepared = Prepared::new(&ontology, &normalised, &classes, &[]);
        let cancel = crate::Cancel::default();
        cancel.cancel();
        let options = Options {
            tableau: crate::tableau::Config {
                cancel: Some(cancel),
                ..crate::tableau::Config::default()
            },
            timeout: None,
            ..Options::default()
        };
        let mut driver = Driver::new(
            &ontology,
            &normalised,
            &classes,
            &options,
            Deadline::new(None),
        );
        let tests = Tests {
            first: None,
            base: None,
            full: &prepared,
            detached: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            from_model: AtomicU64::new(0),
            from_deterministic: AtomicU64::new(0),
        };
        driver.satisfiability(&tests);
        assert!(
            driver
                .status
                .iter()
                .all(|s| matches!(s, Status::Unknown(_))),
            "premise: the cancelled tests decide nothing"
        );
        let none = vec![Vec::new(); classes.len()];
        let taxonomy = driver.finish(&none, &[], Verdict::Consistent, Instant::now());
        assert!(!taxonomy.complete(), "premise: {:?}", taxonomy.incomplete);
        assert!(taxonomy.stopped, "{:?}", taxonomy.incomplete);
    }
}
