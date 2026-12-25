//! Parallel index builds run their parallel parts on scoped lanes beside the caller, leaving
//! the caller's Rayon pool free for concurrent readers and sibling builds, and produce the same
//! indexes as serial builds.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use nrese_rdf::vocab::xsd;
use nrese_rdf::{BlankNode, Literal, NamedNode, Term};

use super::{Dictionary, TermView, view_key};
use crate::term::TextQuery;
use crate::term::text::test_support::{BuildProbe, Site};
use crate::term::text::{TextIndex, local_name_text};

/// Entries per kind for parallel builds: above `2 * BUILD_PART` (32,768) so every site runs in
/// parallel chunks.
const DOCS_PER_KIND: usize = 36_000;

/// Bound for waiting on a non-holder item during setup before retrying the attempt.
const SETUP_BOUND: Duration = Duration::from_secs(15);

/// Maximum setup attempts before reporting setup failure.
const SETUP_ATTEMPTS: usize = 8;

/// Bound for pool jobs to report their executing thread witness.
const WITNESS_DEADLINE: Duration = Duration::from_secs(10);

/// Bound for a build, writer, or pool job to return after release.
const DEADLINE: Duration = Duration::from_secs(10);

/// Bound for the multi-batch equality test.
const EQUALITY_DEADLINE: Duration = Duration::from_secs(60);

struct ReleaseOnDrop(Arc<BuildProbe>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

fn until(limit: Duration, state: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !state() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

fn build_pool() -> Arc<rayon::ThreadPool> {
    Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .build()
            .expect("3-thread pool"),
    )
}

fn populated_dictionary(count: usize) -> Arc<Dictionary> {
    let dictionary = Dictionary::default();
    let letters = b"abcdefghijklmnopqrstuvwxyz";
    for i in 0..count {
        let c0 = letters[i % letters.len()] as char;
        let c1 = letters[(i / 7) % letters.len()] as char;
        let iri = format!("http://example.org/ns/{c0}Entity{c1}Item{i}");
        dictionary.intern(NamedNode::new_unchecked(iri).as_ref().into());
        let lit = format!("{c0}word{} {c1}term{} shared{}", i % 1021, i % 97, i % 13);
        dictionary.intern(Literal::new_simple_literal(lit).as_ref().into());
    }
    Arc::new(dictionary)
}

fn query(text: &str) -> TextQuery {
    TextQuery {
        text: text.to_owned(),
        all_words: false,
        prefix: false,
        stem: None,
    }
}

#[derive(Debug, Clone, Copy)]
enum Schedule {
    WriterAndReader,
    SiblingBuild,
}

impl Schedule {
    fn label(self) -> &'static str {
        match self {
            Self::WriterAndReader => "writer-and-with_views",
            Self::SiblingBuild => "no-writer-sibling-build",
        }
    }
}

fn run_pool_interleaving(site: Site, schedule: Schedule) -> Result<(), String> {
    let iris = matches!(site, Site::IriNames);
    for attempt in 1..=SETUP_ATTEMPTS {
        let dictionary = populated_dictionary(DOCS_PER_KIND);
        let limit = dictionary.len();
        let pool = build_pool();
        let probe = BuildProbe::new(Some(site), Some(Arc::clone(&pool)), None);
        *dictionary.build_probe.lock() = Some(Arc::clone(&probe));
        let _release = ReleaseOnDrop(Arc::clone(&probe));

        let build_rx = {
            let dictionary = Arc::clone(&dictionary);
            let pool = Arc::clone(&pool);
            spawn(move || {
                pool.install(|| dictionary.prepare_text(iris, None));
            })
        };

        if !probe.wait_parked(SETUP_BOUND) {
            probe.release();
            let _ = build_rx.recv_timeout(DEADLINE);
            if attempt == SETUP_ATTEMPTS {
                return Err(format!(
                    "setup failed ({}, {site:?}): no non-holder item ran in {SETUP_ATTEMPTS} attempts",
                    schedule.label()
                ));
            }
            continue;
        }

        let writer_rx = match schedule {
            Schedule::WriterAndReader => {
                let writer_dict = Arc::clone(&dictionary);
                let rx = spawn(move || {
                    let fresh: Term = Literal::new_simple_literal("fresh concurrent term").into();
                    writer_dict.intern(fresh.as_ref())
                });
                if !until(DEADLINE, || dictionary.inner.try_read().is_none()) {
                    probe.release();
                    let _ = build_rx.recv_timeout(DEADLINE);
                    let _ = rx.recv_timeout(DEADLINE);
                    return Err(format!(
                        "setup failed ({}, {site:?}): writer did not queue on inner",
                        schedule.label()
                    ));
                }
                Some(rx)
            }
            Schedule::SiblingBuild => None,
        };

        // Run two independent jobs on the caller's pool while the build holds its guards,
        // expecting two independent witnesses inside the guard window.
        let (witness_tx, witness_rx) = channel::<(ThreadId, Instant)>();
        let (job_done_tx, job_done_rx) = channel::<ThreadId>();
        for _ in 0..2 {
            let dictionary = Arc::clone(&dictionary);
            let witness_tx = witness_tx.clone();
            let job_done_tx = job_done_tx.clone();
            pool.spawn(move || {
                let tid = std::thread::current().id();
                let at = Instant::now();
                let _ = witness_tx.send((tid, at));
                match schedule {
                    Schedule::WriterAndReader => {
                        dictionary.with_views(limit, |_| ());
                    }
                    Schedule::SiblingBuild => {
                        dictionary.prepare_text(iris, None);
                    }
                }
                let _ = job_done_tx.send(tid);
            });
        }
        drop(witness_tx);
        drop(job_done_tx);

        let mut witnesses = Vec::with_capacity(2);
        let witness_end = Instant::now() + WITNESS_DEADLINE;
        while witnesses.len() < 2 {
            let Some(rem) = witness_end.checked_duration_since(Instant::now()) else {
                break;
            };
            match witness_rx.recv_timeout(rem) {
                Ok(w) => witnesses.push(w),
                Err(_) => break,
            }
        }

        let window = probe.window().ok_or_else(|| {
            format!(
                "setup failed ({}, {site:?}): no guard window",
                schedule.label()
            )
        })?;

        let mut holder_witnesses = Vec::new();
        let mut in_window_count = 0usize;
        for &(tid, at) in &witnesses {
            let on_holder = tid == window.holder;
            let in_window = window.contains(at);
            println!(
                "witness schedule={} site={site:?} holder={:?} witness={tid:?} on_holder={on_holder} in_guard_window={in_window}",
                schedule.label(),
                window.holder,
            );
            if in_window {
                in_window_count += 1;
            }
            if on_holder && in_window {
                holder_witnesses.push(tid);
            }
        }

        // Release the parked item independently of the build finishing.
        probe.release();

        let build_ok = build_rx.recv_timeout(DEADLINE).is_ok();
        let writer_ok = writer_rx
            .as_ref()
            .is_none_or(|rx| rx.recv_timeout(DEADLINE).is_ok());
        let mut jobs_done = 0usize;
        let jobs_end = Instant::now() + DEADLINE;
        while jobs_done < 2 {
            let Some(rem) = jobs_end.checked_duration_since(Instant::now()) else {
                break;
            };
            if job_done_rx.recv_timeout(rem).is_ok() {
                jobs_done += 1;
            } else {
                break;
            }
        }

        let short = if witnesses.len() != 2 || in_window_count != 2 {
            format!(
                "; setup incomplete: expected 2 witnesses inside guard window, got {} total ({in_window_count} in window)",
                witnesses.len()
            )
        } else {
            String::new()
        };
        if !build_ok || !writer_ok || jobs_done < 2 {
            std::mem::forget(pool);
            if !holder_witnesses.is_empty() {
                return Err(format!(
                    "schedule={} site={site:?}: holder {:?} ran pool job while guards were held (witnesses={witnesses:?}); build_ok={build_ok} writer_ok={writer_ok} jobs_done={jobs_done}/2{short}",
                    schedule.label(),
                    window.holder,
                ));
            }
            return Err(format!(
                "inconclusive (schedule={} site={site:?}): timed out without holder witness (holder={:?}, witnesses={witnesses:?}, build_ok={build_ok}, writer_ok={writer_ok}, jobs_done={jobs_done}/2){short}",
                schedule.label(),
                window.holder,
            ));
        }

        if !holder_witnesses.is_empty() {
            return Err(format!(
                "schedule={} site={site:?}: holder {:?} ran pool job during guard window (witnesses={witnesses:?})",
                schedule.label(),
                window.holder,
            ));
        }
        if witnesses.len() != 2 || in_window_count != 2 {
            return Err(format!(
                "setup incomplete (schedule={} site={site:?}): expected 2 witnesses inside guard window, got {} total ({in_window_count} in window)",
                schedule.label(),
                witnesses.len()
            ));
        }
        return Ok(());
    }
    unreachable!("setup loop returns on final attempt")
}

/// Index builds entered on a Rayon pool leave the pool free for concurrent readers behind a
/// queued writer across all three parallel build sites.
#[test]
fn index_builds_leave_the_callers_pool_free_for_concurrent_readers() {
    let mut failures = Vec::new();
    for site in [Site::IriNames, Site::TextParts, Site::TextShards] {
        if let Err(err) = run_pool_interleaving(site, Schedule::WriterAndReader) {
            failures.push(err);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Index builds entered on a Rayon pool leave the pool free for sibling builds of the same
/// index with no writer present, across all three parallel build sites.
#[test]
fn index_builds_leave_the_callers_pool_free_for_sibling_builds() {
    let mut failures = Vec::new();
    for site in [Site::IriNames, Site::TextParts, Site::TextShards] {
        if let Err(err) = run_pool_interleaving(site, Schedule::SiblingBuild) {
            failures.push(err);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn check_pool_build_runs_on_lanes(iris: bool) -> Result<(), String> {
    let expected_sites: &[Site] = if iris {
        &[Site::IriNames, Site::TextParts, Site::TextShards]
    } else {
        &[Site::TextParts, Site::TextShards]
    };
    let park_site = expected_sites[0];
    let label = if iris {
        "iri-on-pool"
    } else {
        "literal-on-pool"
    };

    for attempt in 1..=SETUP_ATTEMPTS {
        let dictionary = populated_dictionary(DOCS_PER_KIND);
        let pool = build_pool();
        let probe = BuildProbe::new(Some(park_site), Some(Arc::clone(&pool)), None);
        *dictionary.build_probe.lock() = Some(Arc::clone(&probe));
        let _release = ReleaseOnDrop(Arc::clone(&probe));

        let build_rx = {
            let dictionary = Arc::clone(&dictionary);
            let pool = Arc::clone(&pool);
            spawn(move || {
                pool.install(|| {
                    if iris {
                        dictionary.iri_search(&query("entity"))
                    } else {
                        dictionary.text_search(&query("shared0"))
                    }
                })
            })
        };

        if !probe.wait_parked(SETUP_BOUND) {
            probe.release();
            let _ = build_rx.recv_timeout(DEADLINE);
            if attempt == SETUP_ATTEMPTS {
                return Err(format!(
                    "setup failed ({label}): no non-holder item ran at {park_site:?} in {SETUP_ATTEMPTS} attempts"
                ));
            }
            continue;
        }

        // Run probe jobs on the caller's pool while the guards are held to verify the holder
        // runs no Rayon job inside its guard window.
        let (witness_tx, witness_rx) = channel::<(ThreadId, Instant)>();
        let probe_jobs = 8usize;
        for _ in 0..probe_jobs {
            let witness_tx = witness_tx.clone();
            pool.spawn(move || {
                let _ = witness_tx.send((std::thread::current().id(), Instant::now()));
            });
        }
        drop(witness_tx);

        let mut witnesses = Vec::with_capacity(probe_jobs);
        let end = Instant::now() + WITNESS_DEADLINE;
        while witnesses.len() < probe_jobs {
            let Some(rem) = end.checked_duration_since(Instant::now()) else {
                break;
            };
            match witness_rx.recv_timeout(rem) {
                Ok(w) => witnesses.push(w),
                Err(_) => break,
            }
        }

        probe.release();
        let build_ok = build_rx.recv_timeout(DEADLINE).is_ok();
        if !build_ok {
            std::mem::forget(pool);
            let short = if witnesses.len() != probe_jobs {
                format!(
                    "; setup incomplete: expected {probe_jobs} witnesses, got {}",
                    witnesses.len()
                )
            } else {
                String::new()
            };
            return Err(format!("{label}: build did not return by deadline{short}"));
        }

        let window = probe
            .window()
            .ok_or_else(|| format!("setup incomplete ({label}): guard window not recorded"))?;

        let mut errs = Vec::new();
        for &site in expected_sites {
            if !probe.non_holder_ran(site) {
                errs.push(format!("{label}: {site:?} ran no item on a lane"));
            }
            if probe.non_holder_on_rayon(site) {
                errs.push(format!(
                    "{label}: {site:?} ran non-holder item(s) on a Rayon worker"
                ));
            }
        }
        let in_window_count = witnesses
            .iter()
            .filter(|&&(_, at)| window.contains(at))
            .count();
        let holder_hits: Vec<ThreadId> = witnesses
            .iter()
            .filter(|&&(tid, at)| tid == window.holder && window.contains(at))
            .map(|&(tid, _)| tid)
            .collect();
        if !holder_hits.is_empty() {
            errs.push(format!(
                "{label}: holder {:?} ran {} Rayon job(s) during guard window",
                window.holder,
                holder_hits.len()
            ));
        }
        if witnesses.len() != probe_jobs || in_window_count != probe_jobs {
            errs.push(format!(
                "setup incomplete ({label}): expected {probe_jobs} witnesses inside guard window, got {} total ({in_window_count} in window)",
                witnesses.len()
            ));
        }
        if errs.is_empty() {
            return Ok(());
        }
        let only_unscheduled = errs.iter().all(|e| e.contains("ran no item on a lane"));
        if !only_unscheduled || attempt == SETUP_ATTEMPTS {
            return Err(errs.join("; "));
        }
    }
    unreachable!("setup loop returns on final attempt")
}

fn check_plain_caller_runs_on_lanes(iris: bool) -> Result<(), String> {
    let expected_sites: &[Site] = if iris {
        &[Site::IriNames, Site::TextParts, Site::TextShards]
    } else {
        &[Site::TextParts, Site::TextShards]
    };
    let label = if iris {
        "iri-plain-caller"
    } else {
        "literal-plain-caller"
    };
    let lane_available = rayon::current_num_threads() >= 2;

    for attempt in 1..=SETUP_ATTEMPTS {
        let dictionary = populated_dictionary(DOCS_PER_KIND);
        let probe = BuildProbe::new(None, None, None);
        *dictionary.build_probe.lock() = Some(Arc::clone(&probe));
        let _release = ReleaseOnDrop(Arc::clone(&probe));

        // Run from a freshly spawned OS thread belonging to no Rayon pool.
        let build_rx = {
            let dictionary = Arc::clone(&dictionary);
            spawn(move || {
                assert!(
                    rayon::current_thread_index().is_none(),
                    "plain caller must not belong to a Rayon pool"
                );
                if iris {
                    dictionary.iri_search(&query("entity"))
                } else {
                    dictionary.text_search(&query("shared0"))
                }
            })
        };

        if build_rx.recv_timeout(DEADLINE).is_err() {
            return Err(format!("{label}: build did not return by deadline"));
        }

        let mut errs = Vec::new();
        for &site in expected_sites {
            if probe.any_on_rayon(site) {
                errs.push(format!("{label}: {site:?} ran item(s) on a Rayon worker"));
            }
            if lane_available && !probe.non_holder_ran(site) {
                errs.push(format!("{label}: {site:?} ran no item on a lane"));
            }
        }
        if errs.is_empty() {
            return Ok(());
        }
        let only_unscheduled = errs.iter().all(|e| e.contains("ran no item on a lane"));
        if !only_unscheduled || attempt == SETUP_ATTEMPTS {
            return Err(errs.join("; "));
        }
    }
    unreachable!("setup loop returns on final attempt")
}

/// Index builds run their parallel parts on scoped lanes beside the caller, not on a Rayon
/// pool, for both literal and IRI indexes from a pool caller and from a plain thread.
#[test]
fn index_builds_run_their_parallel_parts_beside_the_caller_not_on_a_pool() {
    let mut failures = Vec::new();
    for res in [
        check_pool_build_runs_on_lanes(false),
        check_pool_build_runs_on_lanes(true),
        check_plain_caller_runs_on_lanes(false),
        check_plain_caller_runs_on_lanes(true),
    ] {
        if let Err(err) = res {
            failures.push(err);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn intern_mixed_batch(dictionary: &Dictionary, start: usize, count: usize) {
    let letters = b"abcdefghijklmnopqrstuvwxyz0123456789";
    for i in start..start + count {
        let c0 = letters[i % letters.len()] as char;
        let c1 = letters[(i / 11) % letters.len()] as char;
        match i % 9 {
            0..=3 => {
                let iri = format!("http://example.org/{c0}Kind/{c1}CamelCase{i}Name");
                dictionary.intern(NamedNode::new_unchecked(iri).as_ref().into());
            }
            4..=6 => {
                let lit = format!(
                    "{c0}alpha{} {c1}beta{} {c0}alpha{} café{}",
                    i % 503,
                    i % 89,
                    i % 503,
                    i % 19
                );
                dictionary.intern(Literal::new_simple_literal(lit).as_ref().into());
            }
            7 => {
                let lit = format!("{c1}lang{} common{}", i % 311, i % 17);
                dictionary.intern(
                    Literal::new_language_tagged_literal_unchecked(lit, "en")
                        .as_ref()
                        .into(),
                );
            }
            _ => match (i / 9) % 4 {
                0 => {
                    let iri = format!("http://example.org/trailing/{i}/");
                    dictionary.intern(NamedNode::new_unchecked(iri).as_ref().into());
                }
                1 => {
                    dictionary.intern(Literal::new_simple_literal("--- !!!").as_ref().into());
                }
                2 => {
                    dictionary.intern(
                        Literal::new_typed_literal(format!("{i}"), xsd::DECIMAL)
                            .as_ref()
                            .into(),
                    );
                }
                _ => {
                    dictionary.intern(BlankNode::new_unchecked(format!("b{i}")).as_ref().into());
                }
            },
        }
    }
}

/// Multi-batch builds (including across a batch boundary, a small serial tail, and a concurrent
/// literal-and-IRI build) match serial builds in `covered`, document lengths, and every word's
/// postings.
#[test]
fn parallel_index_builds_match_serial_builds_across_batches_and_concurrent_runs() {
    let done_rx = spawn(move || {
        // Use a 90,000-entry batch size so every full batch has ~40,000 literals and ~40,000 IRIs
        // (above `2 * BUILD_PART` = 32,768 for parallel execution) while crossing batch boundaries.
        let dictionary = Arc::new(Dictionary::default());
        let probe = BuildProbe::new(None, None, Some(90_000));
        *dictionary.build_probe.lock() = Some(probe);

        // Batch 1: 90,000 entries -> initial parallel build of both indexes.
        intern_mixed_batch(&dictionary, 0, 90_000);
        dictionary.prepare_text(false, None);
        dictionary.prepare_text(true, None);

        // Batch 2: 110,000 more entries -> crosses a 90,000-entry batch boundary inside one
        // `prepare_text` call.
        intern_mixed_batch(&dictionary, 90_000, 110_000);
        dictionary.prepare_text(false, None);

        // Batch 3: 5,000 more entries -> small serial extension below `2 * BUILD_PART`.
        intern_mixed_batch(&dictionary, 200_000, 5_000);
        dictionary.prepare_text(false, None);

        // Batch 4: 100,000 more entries -> concurrent literal and IRI build across a batch
        // boundary (matching autocomplete's concurrent join).
        intern_mixed_batch(&dictionary, 205_000, 100_000);
        rayon::join(
            || dictionary.prepare_text(false, None),
            || dictionary.prepare_text(true, None),
        );

        let actual_literal = dictionary.text.read().snapshot_for_test();
        let actual_iri = dictionary.iri_text.read().snapshot_for_test();

        let mut serial_literal = TextIndex::default();
        let mut serial_iri = TextIndex::default();
        {
            let inner = dictionary.inner.read();
            let len = inner.len();
            for index in 0..len {
                let key = inner.key(index);
                match view_key(&key) {
                    TermView::String(value) | TermView::LangString { value, .. } => {
                        serial_literal.add(index, value);
                    }
                    TermView::Iri(iri) => {
                        if let Some(words) = local_name_text(iri) {
                            serial_iri.add(index, &words);
                        }
                    }
                    _ => {}
                }
            }
            serial_literal.cover(len);
            serial_iri.cover(len);
        }

        assert_eq!(
            actual_literal,
            serial_literal.snapshot_for_test(),
            "literal index differs from serial build"
        );
        assert_eq!(
            actual_iri,
            serial_iri.snapshot_for_test(),
            "IRI index differs from serial build"
        );
    });

    done_rx
        .recv_timeout(EQUALITY_DEADLINE)
        .expect("equality test did not return before deadline");
}
