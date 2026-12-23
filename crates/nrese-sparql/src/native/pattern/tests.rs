//! What a compiled pattern costs, who pays for it, and how long.
use nrese_engine::{Engine, EngineConfig, TermId};
use nrese_exec::measure::{alone, measure_within};
use nrese_exec::{Envelope, IdTable};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Variable};
use nrese_sparql_syntax::algebra::{Expression, Function};

use super::super::expr::Evaluator;
use super::super::{FilterMask, Solutions, fast};
use super::*;
use crate::QueryEvaluationError;
use crate::results::Refused;

fn patterns(limit: usize) -> (Envelope, Patterns) {
    let envelope = Envelope::new(Some(limit), None);
    let patterns = Patterns::within(Arc::new(envelope.part()), None, None);
    (envelope, patterns)
}

/// Spec: a pattern is charged for as long as anything holds it, and no longer.
#[test]
fn a_pattern_is_charged_until_its_last_holder_lets_it_go() {
    let (envelope, patterns) = patterns(64 << 20);
    let held = patterns.get(r"^\w+$", "", false).expect("compiles");
    let charged = envelope.used();
    assert!(charged >= held.regex.memory_usage(), "{charged}");
    drop(patterns);
    assert!(envelope.used() >= held.regex.memory_usage());
    drop(held);
    assert_eq!(envelope.used(), 0);
}

/// Spec: while a pattern is built its request is charged at least what the build holds, and
/// afterwards at least what the pattern holds, whether its text is cheap or made to be dear.
#[test]
fn a_pattern_holds_no_more_than_its_charge_while_built_and_after() {
    if !alone() {
        return;
    }
    // As many kinds of byte as printable ASCII has, with a gap after each.
    let spread: String = ('0'..='z')
        .step_by(2)
        .filter(char::is_ascii_alphanumeric)
        .collect();
    for (text, flags) in [
        ("^S[12]".to_owned(), ""),
        (r"\w+ing".to_owned(), ""),
        (r"^\w{1,20}$".to_owned(), ""),
        (r"\W|".repeat(150), ""),
        (r"\p{L}".repeat(24), "i"),
        (r"[\p{L}\d]|".repeat(100), "i"),
        (r"\W|".repeat(1000), ""),
        (r"\.".repeat(8192), ""),
        ("|a(".repeat(5000), ""),
        ("(a)".repeat(5000), ""),
        (format!("[a-e][a-e][a-j]{}", spread.repeat(3)), ""),
    ] {
        for capture in [false, true] {
            let (envelope, patterns) = patterns(1 << 30);
            let (built, uncharged) =
                measure_within(&envelope, || patterns.get(&text, flags, capture));
            let name: String = text.chars().take(24).collect();
            assert_eq!(uncharged, 0, "{name}, {flags:?}, {capture}: {built:?}");
        }
    }
}

/// Spec: a replacement that names a group holds no more than its pattern is charged, where the
/// library falls back on its slowest search, with a place for each group in each state.
#[test]
fn a_search_with_groups_holds_no_more_than_the_patterns_charge() {
    if !alone() {
        return;
    }
    // Beside a character outside ASCII `\b` ends the fast search, and the text is too long for the
    // one after it.
    let text = format!("{}c", "é".repeat(1500));
    for (group, groups) in [("(a)?", 30), ("(a)?", 300), ("()", 300)] {
        let (envelope, patterns) = patterns(1 << 30);
        let written = format!(r"\b{}c", group.repeat(groups));
        let (replaced, uncharged) = measure_within(&envelope, || {
            let pattern = patterns.get(&written, "", true).expect("compiles");
            pattern.replace_all(&text, "$1")
        });
        assert_eq!(
            (replaced.as_str(), uncharged),
            (text.as_str(), 0),
            "{group}, {groups}"
        );
    }
}

/// Spec: what the searches of a request fill is charged to it before it grows: with several
/// requests at once, and more threads than cores, they never hold more than their charges.
#[test]
fn searches_hold_no_more_than_their_requests_are_charged() {
    if !alone() {
        return;
    }
    let threads = 2 * std::thread::available_parallelism().map_or(1, usize::from);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
    let envelope = Envelope::new(Some(4 << 30), None);
    let requests: Vec<Patterns> = (0..4)
        .map(|_| Patterns::within(Arc::new(envelope.part()), None, None))
        .collect();
    let texts = ["é ".repeat(3000), "ab".repeat(20), "ab a".repeat(4000)];
    let written: Vec<String> = (0..8)
        .map(|i| format!(r"\b\w{{1,9}}{i}b?[ab]*a[ab]{{9}}c"))
        .collect();
    let search = |thread: usize| {
        for (text, written) in texts.iter().cycle().zip(written.iter().cycle()).take(24) {
            let pattern = requests[thread % 4].get(written, "", false);
            assert!(!pattern.expect("compiles").is_match(text));
        }
    };
    let (started, searched) = pool.build().unwrap().install(|| {
        // What the pool takes to start work on each thread is nobody's request.
        let ((), started) = measure_within(&envelope, || {
            rayon::broadcast(|_| ());
        });
        let ((), searched) = measure_within(&envelope, || {
            rayon::broadcast(|thread| search(thread.index()));
        });
        (started, searched)
    });
    assert!(searched <= started, "{searched} bytes, {started} to start");
    drop(requests);
    assert_eq!(envelope.used(), 0);
}

/// Spec: the tables of a pattern that its request has let go of are charged for all they keep
/// alive, the names of its groups among it.
#[test]
fn tables_are_charged_for_the_names_of_groups_they_keep() {
    if !alone() {
        return;
    }
    let (envelope, patterns) = patterns(1 << 30);
    let name = "n".repeat(25_000);
    let texts: Vec<String> = (0..1000).map(|i| format!("(?P<{name}{i}>a)b")).collect();
    let ((), uncharged) = measure_within(&envelope, || {
        for text in &texts {
            let pattern = patterns.get(text, "", true).expect("compiles");
            assert_eq!(pattern.replace_all("ab", "$1"), "a");
            drop(pattern);
            patterns.forget_unused();
        }
    });
    assert_eq!(uncharged, 0);
}

/// Spec: tables that the library empties and fills again within a text are charged for the memory
/// they keep: whether the text is read once, by a replacement many times over, once more from its
/// start where a fixed text in the middle of the pattern comes twice, or once more from each byte
/// where the pattern matches the empty text; and where a pattern fills three tables.
#[test]
fn tables_emptied_within_a_text_are_charged_for_what_they_keep() {
    if !alone() {
        return;
    }
    let random = |n: usize, kinds: &[(u8, u8)]| -> String {
        let mut seed = 1_u32;
        let letter = |i: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let (from, count) = kinds[i % kinds.len()];
            char::from(from + (seed >> 16) as u8 % count)
        };
        (0..n).map(letter).collect()
    };
    let letters = random(34_000, &[(b'a', 26)]);
    let marks = random(71, &[(b'a', 26), (b'!', 15)]) + "é";
    let twice = format!("A@#{}@#", &letters[..500]);
    let part = |i: usize| &letters[i * 11_300..(i + 1) * 11_300];
    let (one, two, three, end) = (part(0), part(1), part(2), &letters[33_980..]);
    let three = format!("!{one}@#{two}@#!{three}@#m{end}7");
    // `W` tells every byte of ASCII from the next, so that each state is large.
    let every: String = (0..64).map(|i| format!(r"\x{:02X}", 2 * i)).collect();
    let uncharged = [
        (r"[a-z]*[a-m][a-z]{N}[W][\x00-\x1F]", 20, &letters[..1000]),
        (
            r"[a-z]*[a-m][a-z]{N}[W][\x00-\x1F]|[a-z]",
            100,
            &letters[..67],
        ),
        (r"[A-Z]+@#[a-z@#]*[a-m][a-z@#]{N}[W][\x00-\x1F]", 20, &twice),
        (
            r"[a-z!-/]*[a-m!-'][a-z!-/]{N}[W][\x00-\x1F]|(?-u:\B)|[a&&b]",
            75,
            &marks,
        ),
        (
            r"[a-z.:]{N}[a-m][a-z.:]*@#[a-z@#]*[a-m][a-z@#]{20}[0-9]",
            20,
            &three,
        ),
    ]
    .map(|(written, states, text)| {
        let (envelope, patterns) = patterns(1 << 30);
        let written = |i: i32| written.replace('N', &i.to_string()).replace('W', &every);
        let written: Vec<String> = (states..states + 20).map(written).collect();
        let ((), uncharged) = measure_within(&envelope, || {
            for written in &written {
                let pattern = patterns.get(written, "", false).expect("compiles");
                pattern.is_match("0");
                if written.contains(r"\B") {
                    pattern.is_match(text);
                } else {
                    pattern.replace_all(text, "");
                }
            }
        });
        uncharged
    });
    assert_eq!(uncharged, [0; 5]);
}

/// Spec: the room for what searches add is reserved for each thread, not for each pattern: a
/// request keeps hundreds of patterns, and their tables, within little memory.
#[test]
fn hundreds_of_patterns_on_one_thread_reserve_the_growth_of_one() {
    let (envelope, patterns) = patterns(64 << 20);
    let get = |i: usize| patterns.get(&format!("^{i}k[ab]+$"), "", false).unwrap();
    for _ in 0..2 {
        assert!((0..500).all(|i| get(i).is_match(&format!("{i}kabba"))));
    }
    // None had to go to make room for another.
    let known = patterns.known.lock().unwrap().len();
    assert_eq!(known, 500, "{} bytes", envelope.used());
}

/// Spec: a request that searches on one thread pays for what one search adds, not two, whichever
/// thread of the process that is.
#[test]
fn a_request_on_one_thread_pays_for_one_seat() {
    let search = || {
        let (envelope, patterns) = patterns(1 << 30);
        let pattern = patterns.get("^a+k$", "", false).expect("compiles");
        assert!(pattern.is_match("aak"));
        let used = envelope.used();
        assert!(used < 2 * Tables::PATTERN, "{used}");
    };
    for _ in 0..2 {
        std::thread::spawn(search).join().unwrap();
    }
}

/// Spec: a thread with more patterns than it keeps tables for throws none away: each pattern has
/// its tables, and a second round over all of them makes no more.
#[test]
fn patterns_past_a_threads_own_tables_keep_theirs() {
    let (envelope, patterns) = patterns(1 << 30);
    let get = |i: usize| patterns.get(&format!("^{i}k[ab]+$"), "", false).unwrap();
    let all: Vec<_> = (0..3 * Tables::KEPT).map(get).collect();
    let used = [(); 2].map(|()| {
        let mut found = all.iter().enumerate();
        assert!(found.all(|(i, pattern)| pattern.is_match(&format!("{i}kabba"))));
        envelope.used()
    });
    assert!(used[0] >= all.len() * Tables::PATTERN, "{used:?}");
    assert_eq!(used[0], used[1]);
}

/// Spec: a filter whose rows are decided partly on ids and partly by the general evaluator is
/// answered with room for one thread's tables: a block of rows never waits for itself.
#[test]
fn a_block_of_mixed_rows_is_answered_on_one_seat() {
    let (sent, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let name = NamedNode::new_unchecked("http://example.org/a");
        let values = [Literal::new_simple_literal("ab"), Literal::from(7)];
        let mut tx = engine.transaction();
        for value in &values {
            let quad = Quad::new(
                name.clone(),
                name.clone(),
                value.clone(),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let ids = values.map(|value| snapshot.lookup(value.as_ref().into()).unwrap().raw());
        let variable = Variable::new_unchecked("v");
        let text =
            Expression::FunctionCall(Function::Str, vec![Expression::Variable(variable.clone())]);
        let pattern = Expression::Literal(Literal::new_simple_literal("^[a-z]+b$|^[0-9]$"));
        let expression = Expression::FunctionCall(Function::Regex, vec![text, pattern]);
        let solutions = Solutions {
            vars: vec![variable],
            table: IdTable::from_columns(vec![ids.repeat(50)]),
            ordered: false,
        };
        let (_, patterns) = patterns(10 << 20);
        let evaluator = Evaluator::with_base(None).with_patterns(Arc::new(patterns));
        let compiled = fast::compile(&expression, &snapshot, &evaluator);
        let mask = FilterMask {
            snapshot: &snapshot,
            evaluator: &evaluator,
            compiled: Some(&compiled.expect("compiles")),
            expression: &expression,
            solutions: &solutions,
        };
        let rows = mask.rows(0..100, &|id| snapshot.decode(TermId::from_raw(id)));
        sent.send((rows, evaluator.refusal().is_none())).unwrap();
    });
    let answer = answer.recv_timeout(std::time::Duration::from_secs(60));
    assert_eq!(
        answer.expect("no thread waits for itself"),
        (vec![true; 100], true)
    );
}

/// Spec: where a request has room for one searching thread only, the others take turns with it:
/// each search is answered, and the request holds no more than its limit.
#[test]
fn threads_without_room_for_tables_take_turns() {
    // For the tables of one thread, and the pattern while it is built.
    let limit = 10 << 20;
    let (envelope, patterns) = patterns(limit);
    let pattern = patterns.get(r"^\w+k$", "", false).expect("compiles");
    std::thread::scope(|threads| {
        for i in 0..8 {
            let pattern = &pattern;
            threads.spawn(move || {
                for j in 0..200 {
                    let text = format!("{i}é{j}");
                    let found = pattern.is_match(&format!("{text}k"));
                    assert!(found && !pattern.is_match(&text));
                }
            });
        }
    });
    assert!(envelope.peak() <= limit);
    assert!(!envelope.refused(), "what it can do without is no refusal");
}

/// Spec: one client's long matches keep no other client waiting, however many run at once.
#[test]
fn long_matches_of_one_request_do_not_hold_up_another() {
    let (_, slow) = patterns(4 << 30);
    let (_, quick) = patterns(1 << 30);
    // Beside a character outside ASCII `\b` leaves the slowest search, over some thousand states.
    let slow = slow.get(r"\b\w{1,15}[xy]\b", "", false).unwrap();
    let quick = quick.get(r"^\w+k$", "", false).unwrap();
    let text = "é".repeat(60_000);
    let threads = 2 * std::thread::available_parallelism().map_or(1, usize::from);
    let (ended, searched) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let waited = std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while searched.load(Relaxed) < 50 {
                    slow.is_match(&text);
                    ended.fetch_add(1, Relaxed);
                }
            });
        }
        while ended.load(Relaxed) == 0 {
            std::thread::yield_now();
        }
        // A quick one that has to wait, waits for a long one to end.
        let waits = |_: &i32| {
            std::thread::sleep(std::time::Duration::from_millis(1));
            let before = ended.load(Relaxed);
            quick.is_match("ék");
            searched.fetch_add(1, Relaxed);
            ended.load(Relaxed) > before
        };
        (0..50).filter(waits).count()
    });
    assert!(waited < 25, "{waited} of 50 quick searches waited");
}

/// Spec: where a request has no room for one more pattern it lets go those nobody uses, and
/// only then is refused for memory; a refusal is no mark on the pattern.
#[test]
fn a_request_without_room_lets_unused_patterns_go_before_it_is_refused() {
    // The first also takes the room for a searching thread.
    let (first, second) = {
        let (envelope, patterns) = patterns(64 << 20);
        patterns.get(r"^\w{1,15}a", "", false).expect("compiles");
        let first = envelope.used();
        patterns.get(r"^\w{1,15}b", "", false).expect("compiles");
        (first, envelope.used() - first)
    };
    let limit = build::ceiling(64) + first + second;
    let (envelope, patterns) = patterns(limit);
    for i in 0..8 {
        let built = patterns.get(&format!(r"^\w{{1,15}}a{i}"), "", false);
        assert!(built.is_ok(), "{i}: {built:?}");
    }
    let used: Vec<_> = (0..8)
        .map_while(|i| patterns.get(&format!(r"^\w{{1,15}}b{i}"), "", false).ok())
        .collect();
    assert!(used.len() < 8 && !used.is_empty(), "{}", used.len());
    let refused = patterns.get(r"^\w{1,15}c", "", false).unwrap_err();
    assert!(matches!(refused, PatternError::Memory(_)), "{refused:?}");
    drop(used);
    assert!(patterns.get(r"^\w{1,15}c", "", false).is_ok());
    assert!(envelope.peak() <= limit);
}

/// Spec (`docs/limits.md`): a query limited to 10 MiB has room for an ordinary pattern and its tables.
#[test]
fn a_small_query_has_room_for_an_ordinary_pattern() {
    let literal = "a".repeat(63);
    for (text, flags) in [
        ("^a", "i"),
        (r"\w+ing", "i"),
        (r"^\d{4}-\d{2}-\d{2}$", "i"),
        (r"(\w+)@(\w+)\.org", "i"),
        (&literal, "q"),
    ] {
        let (_, patterns) = patterns(10 << 20);
        let built = patterns.get(text, flags, true);
        assert!(built.is_ok(), "{text}: {built:?}");
    }
}

/// Spec: a text past the limit is refused for its length, whatever memory there is: it asks for
/// none, and costs the request none of its patterns.
#[test]
fn a_text_past_the_limit_is_refused_before_it_takes_memory() {
    let (envelope, patterns) = patterns(16 << 20);
    let kept = patterns.get("^a", "", false).expect("compiles");
    let peak = envelope.peak();
    // The second is as long once each `.` is escaped.
    for (text, flags) in [
        ("a".repeat(Patterns::TEXT + 1), ""),
        (".".repeat(Patterns::TEXT / 2 + 1), "q"),
    ] {
        let refused = patterns.get(&text, flags, false).unwrap_err();
        assert!(
            matches!(refused, PatternError::Limit(PatternLimit::Text(_))),
            "{flags}: {refused:?}"
        );
    }
    assert_eq!(envelope.peak(), peak);
    assert!(Arc::ptr_eq(&kept, &patterns.get("^a", "", false).unwrap()));
}

/// Spec: a stopped request gets no more patterns, neither one it has nor a new one, for which it
/// reserves nothing; the stop doesn't make a pattern invalid.
#[test]
fn a_stopped_request_gets_no_pattern() {
    let token = CancellationToken::new();
    let envelope = Envelope::new(Some(64 << 20), None);
    let patterns = Patterns::within(Arc::new(envelope.part()), Some(token.clone()), None);
    drop(patterns.get("a", "", false).expect("compiles"));
    let charged = (envelope.used(), envelope.peak());
    token.cancel();
    for text in ["a", "b"] {
        let stopped = patterns.get(text, "", false).unwrap_err();
        assert!(matches!(stopped, PatternError::Stopped), "{stopped:?}");
    }
    assert_eq!((envelope.used(), envelope.peak()), charged);
}

/// Spec: once a request is stopped its filter matches no more texts, with a pattern it has too,
/// and the request fails: the rows after the stop are missing.
#[test]
fn a_filter_matches_no_text_after_the_stop() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let (name, value) = (
        NamedNode::new_unchecked("http://example.org/a"),
        Literal::new_simple_literal("ab"),
    );
    let mut tx = engine.transaction();
    let quad = Quad::new(name.clone(), name, value.clone(), GraphName::DefaultGraph);
    tx.insert(quad.as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let id = snapshot.lookup(value.as_ref().into()).unwrap().raw();
    let variable = Variable::new_unchecked("v");
    let expression = Expression::FunctionCall(
        Function::Regex,
        vec![
            Expression::Variable(variable.clone()),
            Expression::Literal(Literal::new_simple_literal("b$")),
        ],
    );
    let solutions = Solutions {
        vars: vec![variable],
        table: IdTable::from_columns(vec![vec![id; 2]]),
        ordered: false,
    };
    for ahead in [true, false] {
        let token = CancellationToken::new();
        let budget = Arc::new(Budget::unlimited());
        let evaluator = Evaluator::with_base(None).with_patterns(Arc::new(Patterns::within(
            budget,
            Some(token.clone()),
            None,
        )));
        let compiled = fast::compile(&expression, &snapshot, &evaluator).expect("compiles");
        let mask = FilterMask {
            snapshot: &snapshot,
            evaluator: &evaluator,
            compiled: ahead.then_some(&compiled),
            expression: &expression,
            solutions: &solutions,
        };
        let rows = || mask.rows(0..2, &|id| snapshot.decode(TermId::from_raw(id)));
        assert_eq!(
            (rows(), evaluator.refusal().is_none()),
            (vec![true; 2], true)
        );
        token.cancel();
        assert_eq!(rows(), [false; 2], "{ahead}");
        assert!(matches!(evaluator.refusal(), Some(Refused::Stopped)));
    }
}

/// Spec: a query stopped before a pattern it needed ends as stopped, whatever error follows; after
/// any other refusal an error stays what it is, a stop too.
#[test]
fn an_error_after_a_stop_is_the_stop() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query("ASK {}")
        .unwrap();
    let snapshot = engine.snapshot();
    let ends = |refused, error: QueryEvaluationError| {
        let context = super::super::Context::for_query(&snapshot, &query, &Default::default());
        context.evaluator.refuse(refused);
        QueryEvaluationError::from(context.cause(error.into())).to_string()
    };
    let another = || QueryEvaluationError::Argument("another".to_owned());
    let stop = QueryEvaluationError::Cancelled.to_string();
    let limit = Refused::Pattern(PatternLimit::Text(1));
    assert_eq!(ends(Refused::Stopped, another()), stop);
    assert_eq!(ends(limit, QueryEvaluationError::Cancelled), stop);
    assert_eq!(ends(limit, another()), another().to_string());
}

/// Spec: a pattern past a limit of the engine is refused by that limit's name, and only one
/// that isn't a regular expression is called invalid.
#[test]
fn each_limit_refuses_by_its_name() {
    let (_, patterns) = patterns(1 << 30);
    let refused = |text: &str, flags: &str| patterns.get(text, flags, false).unwrap_err();
    for (text, flags, limit) in [
        (
            "a".repeat(Patterns::TEXT + 1),
            "",
            PatternLimit::Text(Patterns::TEXT),
        ),
        (
            format!("{}a{}", "(".repeat(251), ")".repeat(251)),
            "",
            PatternLimit::Nesting,
        ),
        (r"\W".repeat(2000), "", PatternLimit::Classes),
        (r"\p{Any}".repeat(200), "i", PatternLimit::Classes),
        ("[[:^digit:]0&&0]".repeat(256), "i", PatternLimit::Classes),
        (r"\w{1,30}".to_owned(), "", PatternLimit::Program),
    ] {
        let error = refused(&text, flags);
        assert!(
            matches!(error, PatternError::Limit(l) if l == limit),
            "{limit:?}: {error:?}"
        );
    }
    assert!(matches!(refused("(", ""), PatternError::Invalid));
    assert!(matches!(refused("a", "z"), PatternError::Invalid));
}

/// Spec (`docs/limits.md`): classes are estimated, rather too high: one ASCII digit, written as
/// 6,000 classes in 180 brackets, is refused under the flag `i`, as a limit of the engine and no
/// error in the expression.
#[test]
fn one_class_repeated_in_many_brackets_is_refused_as_a_limit() {
    let (_, patterns) = patterns(1 << 30);
    let (open, close) = ("[".repeat(180), "]".repeat(180));
    let text = format!("(?-u){open}{}{close}", r"\d".repeat(6000));
    let plain = patterns.get(&text, "", false);
    assert!(plain.is_ok_and(|p| p.is_match("7") && !p.is_match("a")));
    let refused = patterns.get(&text, "i", false).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "is a regular expression with too many large character classes (such as \\W or \\p{L}): a \
         limit of this engine, not an error in the expression"
    );
}

/// Spec: a list of dates or fields is no list of large classes under the flag `i` either: a digit,
/// a space or a word character has no other case to look up. A flag counts where it holds: not
/// after its group, nor once it is switched off, and without `u` a class is of ASCII.
#[test]
fn a_long_list_of_dates_is_accepted_whatever_the_case() {
    let (_, patterns) = patterns(1 << 30);
    let date = r"\d\d\d\d-\d\d-\d\d";
    let dates = (0..12).map(|i| format!("d{i} {date}"));
    let dates = Vec::from_iter(dates).join("|");
    let fields = r"\S\s".repeat(80);
    let bracketed = r"[\d.][\s,]".repeat(80);
    let ascii = format!(r"(?-u){}(?u)\w", r"\w".repeat(165));
    let ascii_bracketed = format!("(?-u){}", r"[\w]".repeat(35));
    let grouped = format!("(?i:a){}", r"[\S]".repeat(44));
    let switched_off = format!("(?i)a(?-i){}", r"[\S]".repeat(44));
    let after = format!("A{}", "x".repeat(44));
    for (text, flags, yes) in [
        (&dates, "i", "D7 2026-12-23".to_owned()),
        (&fields, "i", "é ".repeat(80)),
        (&bracketed, "i", "1,".repeat(80)),
        (&ascii, "", format!("{}é", "a".repeat(165))),
        (&ascii_bracketed, "i", "a".repeat(35)),
        (&grouped, "", after.clone()),
        (&switched_off, "", after),
    ] {
        let built = patterns.get(text, flags, false);
        let matches = built.as_ref().is_ok_and(|p| p.is_match(&yes));
        assert!(matches, "{}: {built:?}", &text[..20]);
    }
}

/// Spec: small classes count for what they hold, under the flag `i` too: a long list of them, and
/// sets made of them, compile here as they do in the library.
#[test]
fn many_small_classes_are_no_large_ones() {
    let (_, patterns) = patterns(1 << 30);
    let fields =
        |value: &str| Vec::from_iter((1..=48).map(|i| format!("f{i:02}={value}"))).join(",");
    for (text, yes) in [
        (format!("(?-u)^{}$", fields(r"[\w-]+")), fields("a")),
        (vec!["[0-9]"; 4097].join("|"), "7".to_owned()),
        (vec!["[a-z]"; 4097].join("|"), "K".to_owned()),
        (vec!["[!-~]"; 1000].join("|"), "7".to_owned()),
        ("[0&&0]".repeat(61), "0".repeat(61)),
    ] {
        let mut library = regex::RegexBuilder::new(&text);
        library.case_insensitive(true).size_limit(build::PROGRAM);
        assert!(library.build().is_ok());
        let built = patterns.get(&text, "i", false);
        let matches = built.as_ref().is_ok_and(|p| p.is_match(&yes));
        assert!(matches, "{}: {built:?}", &text[..12]);
    }
}

/// Spec: a record of some dozens of fields compiles under the flag `i` whatever its script: large
/// classes cost their request more room while they are built, and are refused where it has none.
#[test]
fn large_classes_cost_room_and_are_no_limit() {
    let fields = |value: &str, n| Vec::from_iter((0..n).map(|i| format!("f{i}={value}"))).join(",");
    for (class, value, n) in [
        (r"[\p{L}\p{N}_-]+", "é", 20),
        ("[一-龥]", "東", 48),
        ("[가-힣]", "한", 48),
        (r"[\S]", "a", 48),
    ] {
        let (_, patterns) = patterns(64 << 20);
        let built = patterns.get(&fields(class, n), "i", false);
        let matches = built.as_ref().is_ok_and(|p| p.is_match(&fields(value, n)));
        assert!(matches, "{class}: {built:?}");
    }
    let (_, patterns) = patterns(24 << 20);
    let refused = patterns.get(&r"\W|".repeat(1000), "", false);
    assert!(
        matches!(refused, Err(PatternError::Memory(_))),
        "{refused:?}"
    );
}

/// Spec: a list of codes with a hyphen in each holds no large class, however long it is.
#[test]
fn a_long_list_of_codes_is_no_list_of_large_classes() {
    let (_, patterns) = patterns(1 << 30);
    let codes = (0..1500)
        .map(|i| format!("ID{i}-[0-9]"))
        .collect::<Vec<_>>()
        .join("|");
    let built = patterns.get(&codes, "i", false);
    assert!(
        built.as_ref().is_ok_and(|p| p.is_match("id77-5")),
        "{built:?}"
    );
}
