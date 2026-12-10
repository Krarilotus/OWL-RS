//! Classification and realisation (docs/design/owl2-dl.md §7, package 3.4): never one test
//! per pair of classes.
//!
//! - **Dispatch:** an ontology the context core's Horn stage takes is classified there
//!   completely ([`crate::context`]); every other goes to the hypertableau driver below.
//! - **Known subsumers** `K(C)`: the Horn part's (the context core on the Horn clauses, a
//!   lower bound: fewer clauses, fewer consequences) and the deterministic part of the
//!   label of `C`'s model in the hypertableau ([`known`]).
//! - **Possible subsumers** `P(C)`: the label of `C`'s model, cut down by every label `C` is
//!   part of in any model the driver sees (HermiT's pruning; Glimm, Horrocks, Motik,
//!   Shearer and Stoilos, *A Novel Approach to Ontology Classification*, JWS 2012). Only
//!   `P(C) \ K(C)` is tested, most general first: a non-subsumption rules out every known
//!   subclass of the candidate, and its model's label rules out what it leaves out
//!   (`driver`).
//! - **Parallel:** satisfiability tests run in waves over every core, a class seen in a
//!   model needs none; candidate tests run per class over every core; only the merging of
//!   results is serialised.
//! - **Realisation** is the same over individuals, with the consistency run's labels as
//!   known and possible types and every refutation's model pruning the others
//!   ([`realise`](mod@realise)).
//!
//! The output is the context core's [`Classification`] (whose `canonical` is the DL lab's
//! taxonomy format) and a [`Realisation`] in the reference runner's format; both report
//! whether they are complete and, if not, why.

mod consistency;
mod driver;
pub mod inline;
pub mod known;
mod profile;
pub mod realise;

use std::time::{Duration, Instant};

use nrese_exec::workers::Workers;
use nrese_owl::{Normalised, Ontology, Poll, Term, normalise_within};

pub use crate::context::Classification;
use crate::tableau::{self, Omissions};
pub use profile::Profile;
pub use realise::{Realisation, realise};

/// How to classify; every optimisation has a switch ("on" and "off" give the same
/// taxonomy).
#[derive(Debug, Clone)]
pub struct Options {
    /// The workers the tests and saturations run on (serial by default).
    pub workers: Workers,
    /// Classify Horn ontologies with the context core (else the tableau driver only).
    pub context_core: bool,
    /// Eliminate the fresh names resolution can eliminate ([`inline`]).
    pub inline: bool,
    /// Known subsumers from the context core on the Horn part of a non-Horn ontology.
    pub horn_lower_bound: bool,
    /// Where that part is exact (nothing left out but data clauses no value needs), take
    /// its taxonomy without testing a class (else the hypertableau checks every class).
    pub exact_lower_bound: bool,
    /// Cut possible subsumers by every model's labels (else only the class's own model).
    pub model_pruning: bool,
    /// A class seen in a model needs no satisfiability test of its own where it has no
    /// candidates left (else every class gets one).
    pub skip_seen: bool,
    /// Classify without the individuals where they can't matter (no nominals): their
    /// consistency is checked once, then the tests run on the terminology alone.
    pub tbox_only: bool,
    /// With nominals: test on the terminology first and keep a model whose probed part
    /// is detached from the individuals (else the test runs again with the assertions).
    pub detached_probes: bool,
    /// Tests with the individuals start from their model built once (else each builds it
    /// again): completion-graph reuse ([`crate::tableau::Base`]).
    pub reuse_model: bool,
    /// Each hypertableau test's budgets ([`crate::limits`]: none by default; a caller that
    /// sets `max_memory` sets it per test, the envelope in `memory` is shared by all).
    pub tableau: tableau::Config,
    /// A deadline for the whole classification; what isn't decided by then is reported.
    pub timeout: Option<Duration>,
    /// The longest the Horn lower bound may take (it is only an optimisation), and never
    /// more than half of what is left of [`Options::timeout`]; `None`: only that half. A
    /// route threshold, not a budget: past it the classes go to the hypertableau.
    pub lower_bound_timeout: Option<Duration>,
    /// How the lower bound's context core picks successor contexts.
    pub lower_bound_strategy: crate::context::Strategy,
    /// The most conclusions one join of the context core may produce, per run (`None`: no
    /// limit). A route threshold: past it the lower bound stops, the hypertableau decides.
    pub max_join: Option<usize>,
    /// The most steps one Pred join of the context core may take; a join past them is
    /// left, and the classes whose saturation reaches its context go to the hypertableau
    /// (`None`: no limit).
    pub max_join_steps: Option<usize>,
    /// The most memory the process may hold while the context core runs (bytes; `None`
    /// or `Some(0)`: no watch).
    pub max_memory: Option<u64>,
    /// Sampled capacity envelope of each context saturation, independent of the process
    /// ceiling. `None` disables observations. Tableau limits remain in `tableau`.
    pub task_memory: Option<usize>,
    /// The context core takes functional properties with its Eq rule
    /// ([`crate::context::Options::equality`]).
    pub equality: bool,
    /// How `nrese-owl` normalises (never with lazy definitions: see the default).
    pub normalise: nrese_owl::Options,
}

impl Options {
    /// The context core's options for a run of the driver within `budget` (no proofs).
    pub(crate) fn core(&self, budget: crate::context::Budget) -> crate::context::Options {
        crate::context::Options {
            threads: self.workers.width(),
            proofs: false,
            budget,
            strategy: self.lower_bound_strategy,
            equality: self.equality,
            ..crate::context::Options::default()
        }
    }
}

/// Default route thresholds for [`Options`], shared with `nrese-store` and `nrese-server`.
pub const DEFAULT_LOWER_BOUND_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_MAX_JOIN: usize = 1 << 20;
pub const DEFAULT_MAX_JOIN_STEPS: usize = 1 << 16;

impl Default for Options {
    fn default() -> Self {
        Self {
            workers: Workers::serial(),
            context_core: true,
            inline: true,
            horn_lower_bound: true,
            exact_lower_bound: true,
            model_pruning: true,
            skip_seen: true,
            tbox_only: true,
            detached_probes: true,
            reuse_model: true,
            // No budget of its own (crate::limits): its caller's memory envelope, or a
            // `max_memory` per test the caller sets.
            tableau: tableau::Config::default(),
            timeout: None,
            // ore_ont_7127 (65 k classes) needs 3.9 s, and then no class needs a test: at
            // 2 s it ran out, and 65 k tests took 43 s.
            lower_bound_timeout: Some(Duration::from_secs(DEFAULT_LOWER_BOUND_TIMEOUT_SECS)),
            // Split: successors whose filler isn't certain get a context per Skolem
            // function, not one shared by all (where it formed, that hub held up to 99 %
            // of the clauses; ORE development A/B in the commit that made it default).
            lower_bound_strategy: crate::context::Strategy::Split,
            // Route thresholds, measured on the ORE development set: a join past them is
            // cheaper to leave to the hypertableau than to finish.
            max_join: Some(DEFAULT_MAX_JOIN),
            max_join_steps: Some(DEFAULT_MAX_JOIN_STEPS),
            max_memory: None,
            task_memory: None,
            equality: false,
            // No lazy unfolding: it under-approximates the unfolded classes in a model, and
            // the driver reads its subsumers off model labels. No proofs are read here, so
            // the minimal automata do.
            normalise: nrese_owl::Options {
                lazy_definitions: false,
                exact_provenance: false,
                ..nrese_owl::Options::default()
            },
        }
    }
}

/// A classification with whether it is complete.
#[derive(Debug, Clone)]
pub struct Taxonomy {
    pub classification: Classification,
    /// Why it isn't complete (empty: it is): budgets that ran out, parts of the ontology
    /// left out. What it does contain is entailed.
    pub incomplete: Vec<String>,
    /// Whether its run's deadline ([`Options::timeout`]) or cancellation stopped a phase it
    /// lacks: what it lacks, a run with time may find, so a caller that keeps
    /// classifications keeps none that is.
    pub stopped: bool,
    pub profile: Profile,
    /// What the engines left out of the ontology, by cause, where that made this the
    /// driver's lower bound (empty on every other path).
    pub left_out: Omissions,
}

impl Taxonomy {
    pub fn complete(&self) -> bool {
        self.incomplete.is_empty()
    }

    /// A classification no engine ran for, `why`: nothing found, its consistency unknown,
    /// incomplete (never a complete answer).
    pub fn refused(why: String) -> Self {
        Self {
            classification: Classification::new(
                Vec::new(),
                crate::verdict::Verdict::Unknown(why.clone()),
            ),
            incomplete: vec![why],
            stopped: false,
            profile: Profile::default(),
            left_out: Omissions::default(),
        }
    }

    /// A classification a preparation gave up before any engine ran ([`Taxonomy::refused`]),
    /// stopped where its run was.
    pub(crate) fn gave_up(gave_up: GaveUp) -> Self {
        Self {
            stopped: gave_up.stopped,
            ..Self::refused(gave_up.why)
        }
    }
}

/// Why a preparation gave up, and whether its run's deadline or cancellation stopped it
/// (its poll's stop), not a limit a run with time meets again.
pub(crate) struct GaveUp {
    pub(crate) why: String,
    pub(crate) stopped: bool,
}

/// The deadline of a run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Deadline(Option<Instant>);

impl Deadline {
    pub(crate) fn new(timeout: Option<Duration>) -> Self {
        Self(timeout.map(|t| Instant::now() + t))
    }

    pub(crate) fn passed(&self) -> bool {
        self.0.is_some_and(|d| Instant::now() >= d)
    }

    /// The context core's budget within the deadline (and `limit` from now, if given).
    pub(crate) fn budget(
        &self,
        options: &Options,
        limit: Option<Duration>,
    ) -> crate::context::Budget {
        let now = Instant::now();
        let limit = limit.and_then(|l| {
            // At most half of what is left: the tests still need time if it fails.
            let left = self.0.map_or(l, |d| d.saturating_duration_since(now) / 2);
            now.checked_add(l.min(left))
        });
        let deadline = match (self.0, limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        crate::context::Budget {
            deadline,
            max_join: options.max_join,
            max_join_steps: options.max_join_steps,
            // A saturation is only an optimisation here: past the limit it stops, where an
            // allocation failure would end the process (ore_ont_9724 under equality).
            max_memory: options.max_memory.filter(|&bytes| bytes != 0),
            task_memory: options.task_memory,
            memory: options.tableau.memory.clone(),
        }
    }

    /// The tableau's per-test configuration within the deadline (each test's own
    /// `timeout` counts from its start).
    pub(crate) fn config(&self, base: &tableau::Config) -> tableau::Config {
        tableau::Config {
            deadline: match (base.deadline, self.0) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            ..base.clone()
        }
    }
}

fn prepare_program(
    ontology: &Ontology,
    normalised: &Normalised,
    classes: &[Term],
    individuals: &[Term],
    config: &tableau::Config,
) -> Result<tableau::Prepared, GaveUp> {
    let run = config;
    let config = config.started();
    let stop = || config.stopped().is_some();
    let program = nrese_owl::Poll::new(&stop).and_then(|mut poll| {
        tableau::Prepared::new_within(ontology, normalised, classes, individuals, &mut poll)
    });
    program.map_err(|failure| GaveUp {
        // The poll's stop is also the test's own timeout: the run's deadline or
        // cancellation only where it holds.
        stopped: matches!(failure, nrese_exec::Stop::Cancelled) && run.stopped().is_some(),
        why: config
            .stopped()
            .map_or_else(|| failure.to_string(), str::to_owned),
    })
}

/// With `NRESE_CLASSIFY_TRACE` set, the phases as they start, on stderr (for the lab).
pub(crate) fn trace(what: &str) {
    static ON: std::sync::OnceLock<Option<Instant>> = std::sync::OnceLock::new();
    if let Some(start) =
        ON.get_or_init(|| std::env::var_os("NRESE_CLASSIFY_TRACE").map(|_| Instant::now()))
    {
        eprintln!(
            "trace {:>9.1} ms {what}",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Classifies `ontology`.
pub fn classify(ontology: &Ontology, options: &Options) -> Taxonomy {
    let started = Instant::now();
    let deadline = Deadline::new(options.timeout);
    let classes = crate::context::signature(ontology);
    let t = Instant::now();
    trace("normalise");
    let (ontology, normalised, inlined) = match clauses(ontology, options, deadline) {
        Ok(prepared) => prepared,
        Err(gave_up) => return Taxonomy::gave_up(gave_up),
    };
    let normalise = t.elapsed();
    trace("context core");
    // With parts left out (an axiom the normaliser or the reader dropped), the context
    // core's taxonomy says nothing of the whole: the driver reports it, after a Horn
    // inconsistency, which stands.
    if options.context_core && tableau::left_out(&ontology, &normalised).is_empty() {
        let core = options.core(deadline.budget(options, None));
        let t = Instant::now();
        if let Ok(saturated) = crate::context::saturate_normalised(
            &normalised,
            &classes,
            &core,
            options.tableau.cancel.clone(),
            &options.workers,
        ) && saturated.complete()
        {
            let classification = saturated.classification();
            let profile = Profile {
                path: "context-core",
                normalise,
                inlined,
                lower_bound: t.elapsed(),
                classes: classes.len(),
                total: started.elapsed(),
                threads: options.workers.width(),
                ..Profile::default()
            };
            return Taxonomy {
                classification,
                incomplete: Vec::new(),
                stopped: false,
                profile,
                left_out: Omissions::default(),
            };
        }
    }
    trace("driver");
    let mut taxonomy = classify_normalised(&ontology, &normalised, &classes, options, deadline);
    taxonomy.profile.normalise += normalise;
    taxonomy.profile.inlined = inlined;
    taxonomy.profile.total = started.elapsed();
    taxonomy
}

/// The prepared ontology and clauses, with the fresh names eliminated that can be ([`inline`]).
fn clauses<'a>(
    ontology: &'a Ontology,
    options: &Options,
    deadline: Deadline,
) -> Result<(std::borrow::Cow<'a, Ontology>, Normalised, inline::Inlined), GaveUp> {
    let config = deadline.config(&options.tableau);
    let stop = || config.stopped().is_some();
    // The run's own configuration: its poll stops only at the run's deadline or cancellation.
    let stopped = |failure: nrese_exec::Stop| GaveUp {
        stopped: matches!(failure, nrese_exec::Stop::Cancelled),
        why: config
            .stopped()
            .map_or_else(|| failure.to_string(), str::to_owned),
    };
    let mut poll = Poll::new(&stop).map_err(stopped)?;
    let ontology = tableau::prepared_charged(ontology, &mut nrese_exec::Unmetered, &mut poll)
        .map_err(stopped)?;
    let normalised = normalise_within(&ontology, options.normalise, &mut poll).map_err(stopped)?;
    let (normalised, inlined) = if options.inline {
        inline::eliminate(&normalised)
    } else {
        (normalised, inline::Inlined::default())
    };
    Poll::new(&stop).map_err(stopped)?;
    Ok((ontology, normalised, inlined))
}

/// Classifies `normalised` (of `ontology`, prepared) over `classes` with the tableau driver.
pub(crate) fn classify_normalised(
    ontology: &Ontology,
    normalised: &Normalised,
    classes: &[Term],
    options: &Options,
    deadline: Deadline,
) -> Taxonomy {
    driver::Driver::new(ontology, normalised, classes, options, deadline).classify()
}

#[cfg(test)]
mod memory_policy_tests {
    use super::*;

    #[test]
    fn the_process_watch_is_the_callers_and_none_is_built_in() {
        let deadline = Deadline::new(None);
        let mut options = Options {
            max_memory: Some(0),
            ..Options::default()
        };
        assert_eq!(deadline.budget(&options, None).max_memory, None);
        options.max_memory = Some(1);
        assert_eq!(deadline.budget(&options, None).max_memory, Some(1));
        options.max_memory = None;
        assert_eq!(deadline.budget(&options, None).max_memory, None);
    }
}
