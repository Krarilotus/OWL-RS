//! What a compiled pattern costs, who pays for it, and how long.
use nrese_engine::{Engine, EngineConfig, TermId};
use nrese_exec::measure::{alone, measure_within};
use nrese_exec::{Envelope, IdTable};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Variable};
use nrese_sparql_syntax::algebra::{Expression, Function};

use super::super::expr::Evaluator;
use super::super::{Context, FilterMask, Solutions, fast, native_pattern};
use super::*;
use crate::QueryEvaluationError;
use crate::results::Refused;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

fn patterns(limit: usize) -> (Envelope, Patterns) {
    let envelope = Envelope::new(Some(limit), None);
    let patterns = Patterns::within(Arc::new(envelope.part()), None, PatternLimits::DEFAULT);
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
    for (group, groups) in [("(a)?", 300), ("()", 300)] {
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

/// Spec: a request keeps hundreds of patterns within little memory: their tables never push a
/// pattern out.
#[test]
fn hundreds_of_patterns_are_kept_within_little_memory() {
    let (envelope, patterns) = patterns(64 << 20);
    let get = |i: usize| patterns.get(&format!("^{i}k[ab]+$"), "", false).unwrap();
    for _ in 0..2 {
        assert!((0..500).all(|i| get(i).is_match(&format!("{i}kabba"))));
    }
    // None had to go to make room for another.
    let known = patterns.known.lock().unwrap().len();
    assert_eq!(known, 500, "{} bytes", envelope.used());
}

/// Spec: a pattern that a row supplies keeps no tables once its row is done, and neither does one of
/// a filter that is made for each row: patterns from many rows hold no more of them, uncharged, than
/// one.
#[test]
fn patterns_from_rows_keep_no_tables() {
    if !alone() {
        return;
    }
    let mut seed = 1_u32;
    let letter = |_| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        char::from(b'a' + (seed >> 16) as u8 % 26)
    };
    let text: String = (0..20_000).map(letter).collect();
    let [t, p] = ["t", "p"].map(Variable::new_unchecked);
    let regex = |pattern| {
        let arguments = vec![Expression::Variable(t.clone()), pattern];
        Expression::FunctionCall(Function::Regex, arguments)
    };
    let written = |i: i32| format!("[a-z]*[a-m][a-z]{{{}}}[0-9]", 20 + i);
    let from_row = regex(Expression::Variable(p));
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let (name, value) = (
        NamedNode::new_unchecked("http://example.org/a"),
        Literal::new_simple_literal(&text),
    );
    let mut tx = engine.transaction();
    let quad = Quad::new(name.clone(), name, value.clone(), GraphName::DefaultGraph);
    tx.insert(quad.as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let id = snapshot.lookup(value.as_ref().into()).unwrap().raw();
    let solutions = Solutions {
        vars: vec![t.clone()],
        table: IdTable::from_columns(vec![vec![id]]),
        ordered: false,
    };
    let (envelope, patterns) = patterns(1 << 30);
    let evaluator = Evaluator::with_base(None).with_patterns(Arc::new(patterns));
    let ((), uncharged) = measure_within(&envelope, || {
        for i in 0..40 {
            let pattern = written(i);
            let value = |v: &Variable| {
                let value = if *v == t { &text } else { &pattern };
                Some(Literal::new_simple_literal(value).into())
            };
            assert!(!evaluator.filter(&from_row, &value));
        }
    });
    let ((), filters) = measure_within(&envelope, || {
        for i in 40..80 {
            let expression = regex(Expression::Literal(Literal::new_simple_literal(written(i))));
            let compiled = fast::compile(&expression, &snapshot, &evaluator).expect("compiles");
            let mask = FilterMask {
                snapshot: &snapshot,
                evaluator: &evaluator,
                compiled: Some(&compiled),
                expression: &expression,
                solutions: &solutions,
            };
            let rows = mask.rows(0..1, &|id| snapshot.decode(TermId::from_raw(id)));
            assert_eq!(rows, [false]);
        }
    });
    assert!(evaluator.refusal().is_none());
    assert!(uncharged.max(filters) < 9 << 20, "{uncharged}, {filters}");
}

/// Spec: a constant pattern keeps its tables for the rows that its filter leaves to the general
/// evaluator, though the filter asked for the pattern first.
#[test]
fn a_filters_pattern_keeps_tables_for_the_rows_it_leaves_over() {
    let (_, patterns) = patterns(1 << 30);
    let text = r"\w+[0-9]\w";
    let filter = patterns.matcher(text, "").expect("compiles");
    let pattern = patterns.find(text, "", false, 16).expect("compiles");
    assert!(filter.is_match("ab7c") && pattern.is_match("ab7c"));
    let tables = |pattern: &Pattern| pattern.lend(|cache| cache.memory_usage());
    assert!(tables(&pattern) > tables(&patterns.get(r"\w+[1-9]\w", "", false).unwrap()));
}

/// Spec: patterns that rows supplied and nobody uses any more leave the memory to what comes after
/// them: they take half of it at most.
#[test]
fn unused_patterns_leave_most_of_the_memory_free() {
    let limit = 64 << 20;
    let (envelope, patterns) = patterns(limit);
    for i in 0..20_000 {
        assert!(patterns.get(&format!("^{i}$"), "", false).is_ok(), "{i}");
    }
    assert!(envelope.used() < limit / 2, "{}", envelope.used());
}

/// Spec: only a replacement that names a group pays for the places of the groups: an escaped `$` is a
/// character.
#[test]
fn an_escaped_dollar_names_no_group() {
    let replaced = |replacement: &str| {
        let (_, patterns) = patterns(10 << 20);
        let evaluator = Evaluator::with_base(None).with_patterns(Arc::new(patterns));
        let text = format!("{}bcdefgh", "a".repeat(4000));
        let pattern = "^(a{4000})(b)(c)(d)(e)(f)(g)(h)$";
        let arguments = [&text, pattern, replacement];
        let arguments = arguments.map(|s| Expression::Literal(Literal::new_simple_literal(s)));
        let replace = Expression::FunctionCall(Function::Replace, arguments.to_vec());
        evaluator
            .eval(&replace, &|_| None)
            .map(|term| term.to_string())
    };
    assert_eq!(replaced(r"\$1").as_deref(), Some(r#""$1""#));
    assert_eq!(replaced(r"\\\$1").as_deref(), Some(r#""\\$1""#));
    // They pay, and there is no room.
    assert_eq!([replaced("$1"), replaced(r"\\$1")], [None, None]);
}

/// Spec: whether a replacement names a group is read as the replacement itself is, for each string of
/// up to seven of the characters that matter.
#[test]
fn a_replacement_names_a_group_where_one_is_put_in() {
    let mut all = vec![String::new()];
    let mut from = 0;
    for _ in 0..7 {
        let longer = all[from..].iter();
        let longer: Vec<_> = longer
            .flat_map(|s| ['\\', '$', '0', '1', 'é'].map(|c| format!("{s}{c}")))
            .collect();
        from = all.len();
        all.extend(longer);
    }
    let mut named = 0;
    for replacement in &all {
        if let Some(read) = xpath_replacement(replacement, 9) {
            let names = read.contains("${1}");
            assert_eq!(
                names_a_group(replacement),
                names,
                "{replacement:?}: {read:?}"
            );
            named += usize::from(names);
        }
    }
    assert!(named > 1000, "{named} of {}", all.len());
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
    let (first, second) = {
        let (envelope, patterns) = patterns(64 << 20);
        patterns.get(r"^\w{1,15}a", "", false).expect("compiles");
        let first = envelope.used();
        patterns.get(r"^\w{1,15}b", "", false).expect("compiles");
        (first, envelope.used() - first)
    };
    let limit = build::ceiling(64, build::PROGRAM) + first + second;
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

/// Spec: a pattern nobody uses goes before another is refused, also where only the charge for its
/// many groups has no room, once it is built.
#[test]
fn an_unused_pattern_goes_before_a_built_one_is_refused() {
    let (envelope, patterns) = patterns(41 << 19);
    for letter in ["a", "b"] {
        let text = format!("^({}{letter})+$", "()".repeat(160));
        let built = patterns.get(&text, "", true);
        assert!(
            built.is_ok(),
            "{letter}: {built:?}, {} bytes",
            envelope.used()
        );
    }
    assert!(!envelope.refused());
}

/// Spec (`docs/limits.md`): an ordinary pattern needs no more memory than a small query has.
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
        let (_, patterns) = patterns(8 << 20);
        let built = patterns.get(text, flags, true);
        let missed = built.as_ref().is_ok_and(|pattern| !pattern.is_match("é"));
        assert!(missed, "{text}: {built:?}");
    }
}

/// Spec: where memory is short, a short pattern takes little of it while it is built, so that as many
/// can be built at once as have room for that.
#[test]
fn a_short_pattern_leaves_room_for_others_where_memory_is_short() {
    let limit = 32 << 20;
    let (envelope, patterns) = patterns(limit);
    for text in ["^a", r"^\d{4}-\d{2}$", r"(\w+)@x"] {
        assert!(patterns.get(text, "", false).is_ok(), "{text}");
    }
    assert!(envelope.peak() < limit / 6, "{}", envelope.peak());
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
        ("a".repeat(PatternLimits::DEFAULT.text + 1), ""),
        (".".repeat(PatternLimits::DEFAULT.text / 2 + 1), "q"),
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
    let patterns = Patterns::within(
        Arc::new(envelope.part()),
        Some(token.clone()),
        PatternLimits::DEFAULT,
    );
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
            PatternLimits::DEFAULT,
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

/// Spec: a query pays for the store of its patterns only if it has one: without a regular expression
/// none is made, with one it is.
#[test]
fn a_query_without_a_pattern_makes_no_store_for_patterns() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let name = NamedNode::new_unchecked("http://example.org/a");
    let value = Literal::new_simple_literal("ab");
    let mut tx = engine.transaction();
    tx.insert(Quad::new(name.clone(), name, value, GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (filter, made) in [
        ("", false),
        ("FILTER(STRLEN(?o) = 2)", false),
        (r#"FILTER REGEX(?o, "b$")"#, true),
        (r#"FILTER(REPLACE(?o, "b", "") = "a")"#, true),
    ] {
        let query = nrese_sparql_syntax::SparqlParser::new()
            .parse_query(&format!("SELECT * {{ ?s ?p ?o {filter} }}"))
            .unwrap();
        let options = Default::default();
        let context = Context::for_query(&snapshot, &query, &options);
        let (pattern, ..) = native_pattern(&query, &options, &context, false).unwrap();
        let found = context.eval(&pattern).map_err(QueryEvaluationError::from);
        assert_eq!(context.evaluator.has_patterns(), made, "{filter}");
        assert_eq!(found.unwrap().table.len(), 1, "{filter}");
    }
}

/// A class of so many characters, no two adjacent, and beside them `item` so many times.
fn scattered(characters: usize, item: &str, times: usize) -> String {
    let spread = (0x800..).step_by(2).filter_map(char::from_u32);
    let listed: String = spread.take(characters).collect();
    format!("[{listed}{}]", item.repeat(times))
}

/// Spec: a pattern past a limit of the engine is refused by that limit's name, and only one
/// that isn't a regular expression is called invalid.
#[test]
fn each_limit_refuses_by_its_name() {
    let (_, patterns) = patterns(1 << 30);
    let refused = |text: &str, flags: &str| patterns.get(text, flags, false).unwrap_err();
    let nested = |inner: &str| format!("{}{inner}{}", "(?:".repeat(60), "|c)".repeat(60));
    for (text, flags, limit) in [
        (
            "a".repeat(PatternLimits::DEFAULT.text + 1),
            "",
            PatternLimit::Text(PatternLimits::DEFAULT.text),
        ),
        (
            format!("{}a{}", "(".repeat(251), ")".repeat(251)),
            "",
            PatternLimit::Nesting,
        ),
        (r"\W".repeat(2000), "", PatternLimit::Work),
        (r"\p{Any}".repeat(200), "i", PatternLimit::Work),
        ("[[:^digit:]0&&0]".repeat(256), "i", PatternLimit::Work),
        (scattered(16_000, r"\s", 4_500), "", PatternLimit::Work),
        (scattered(16_000, "[a]", 4_500), "", PatternLimit::Work),
        (
            scattered(16_000, r"\p{age=16.0}", 300),
            "",
            PatternLimit::Work,
        ),
        (
            scattered(16_000, "", 0) + &r"|\s".repeat(4_500),
            "",
            PatternLimit::Work,
        ),
        (
            scattered(16_000, "", 0) + &"|(?:b|a)".repeat(4_500),
            "",
            PatternLimit::Work,
        ),
        (
            scattered(16_000, "", 0) + &"|a".repeat(4_500),
            "i",
            PatternLimit::Work,
        ),
        // What all begin with is taken off, and inner alternatives are joined again in each around them.
        (
            format!("a{}{}", scattered(16_000, "", 0), r"|a\s".repeat(4_500)),
            "",
            PatternLimit::Work,
        ),
        (
            nested(&(scattered(16_000, "", 0) + &r"|\s".repeat(100) + "|ab")),
            "",
            PatternLimit::Work,
        ),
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

/// Spec (`docs/ops/config-reference.md`, `budgets.pattern_text` and `budgets.pattern_work`): each limit holds
/// by itself, and 0 is none.
#[test]
fn each_limit_has_its_setting_and_zero_is_none() {
    // The library joins alternatives that are all classes to one.
    let classes = r"\W|".repeat(1_600) + "[ab]";
    let PatternLimits { text, work } = PatternLimits::DEFAULT;
    // As it is built, `(?x)` is in front.
    let long = "-".to_owned() + &" ".repeat(text);
    // Little work, but more than a lower limit.
    let small = "-".to_owned() + &"[ab]?".repeat(40);
    for (pattern, limits, refused) in [
        (&classes, (text, work), Some(PatternLimit::Work)),
        (&classes, (0, work), Some(PatternLimit::Work)),
        (&classes, (text, 0), None),
        (&classes, (text, 2 * work), None),
        (&long, (text, 0), Some(PatternLimit::Text(text))),
        (&long, (0, work), None),
        (&long, (text + 5, work), None),
        (&small, (text, work), None),
        (&small, (text, 1_000), Some(PatternLimit::Work)),
    ] {
        let limits = PatternLimits {
            text: limits.0,
            work: limits.1,
        };
        let patterns = Patterns::within(Arc::new(Budget::unlimited()), None, limits);
        let got = match patterns.get(pattern, "x", false) {
            Ok(pattern) => {
                assert!(pattern.is_match("-b"));
                None
            }
            Err(PatternError::Limit(limit)) => Some(limit),
            Err(error) => panic!("{limits:?}: {error:?}"),
        };
        assert_eq!(got, refused, "{limits:?}, {} bytes", pattern.len());
    }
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
    assert!(matches!(refused, PatternError::Limit(PatternLimit::Work)));
    assert!(refused.to_string().contains("(budgets.pattern_work)"));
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
        (vec!["[a-cx-z0-9_-]"; 3200].join("|"), "7".to_owned()),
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

/// The library's pattern, `flags` written in it.
fn library(pattern: &str, flags: &str) -> regex::Regex {
    let flags: String = flags.chars().map(|flag| format!("(?{flag})")).collect();
    regex::Regex::new(&(flags + pattern)).unwrap()
}

/// One that has its pattern without the run from the first search on.
fn shortened(patterns: &Patterns, pattern: &str, flags: &str) -> Matcher {
    let matcher = patterns.matcher(pattern, flags).unwrap();
    if let Some(shortened) = &matcher.shortened {
        shortened.build();
    }
    matcher
}

/// Spec: a pattern matches a text where the library says so, for drawn patterns whose fixed text
/// stands at the end, in the middle or in a group, and texts that hold it or don't.
#[test]
fn a_matcher_answers_as_the_library() {
    let (_, patterns) = patterns(1 << 30);
    let seed = std::env::var("NRESE_FUZZ_SEED").ok();
    let mut x = seed.and_then(|s| s.trim().parse().ok()).unwrap_or(0_u64) | 1 << 40;
    let mut draw = |from: &[&str], most: usize| {
        let mut text = String::new();
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        for i in 0..=(x >> 33) as usize % most {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(i as u64 | 1);
            text += from[(x >> 33) as usize % from.len()];
        }
        text
    };
    let parts = [
        r"\w+",
        r"\w*",
        "[a-c]+",
        "[a-c]{2,3}",
        "(b|c)+",
        r"(\w+)",
        "ab",
        "ca",
        "(ab)",
        "é",
        r"\w?",
        r"\s",
        r"\b",
        ".*",
        "(?:ab|c)",
        "[^a]",
        "a",
        "((bc))",
        r"\w+?",
        "(?i:a)",
        "^",
        "$",
        r"(\w+ab)",
        r"(?:[a-c]+ab\s)",
        ".*?",
        r"(?:\s+?)??",
        "(?:b{2})?",
        "(?:(?:ab)+)*?",
        r"(?-u:\w)+",
    ];
    let letters = ["a", "b", "c", "ab", "ca", "bc", "é", " ", "x", "abc"];
    let (mut with, mut missing, mut matched) = (0, 0, 0);
    // Told by the pattern without its run: yes, no, and left open.
    let mut told = [0; 3];
    for _ in 0..4_000 {
        let (pattern, flags) = (draw(&parts, 5), draw(&["", "", "i", "s", "m", "x"], 2));
        let library = library(&pattern, &flags);
        let ours = shortened(&patterns, &pattern, &flags);
        for _ in 0..12 {
            let text = draw(&letters, 9);
            let expected = library.is_match(&text);
            assert_eq!(
                ours.is_match(&text),
                expected,
                "{pattern:?} with {flags:?} on {text:?}"
            );
            if let Some(super::Literal::Fixed(fixed)) = ours.literal.as_deref() {
                with += 1;
                missing += usize::from(fixed.text.find(text.as_bytes()).is_none());
                matched += usize::from(expected);
                if ours.shortened.as_ref().is_some_and(|s| s.is_built()) {
                    let clear = ours.told(ours.literal.as_deref().unwrap(), &text);
                    assert!(clear.is_none_or(|clear| clear == expected));
                    told[clear.map_or(2, |clear| usize::from(!clear))] += 1;
                }
            }
        }
    }
    let enough = with > 4_000
        && missing > 1_000
        && matched > 1_000
        && told[0].min(told[1]) > 200
        && told[2] > 0;
    assert!(
        enough,
        "{with} with a fixed text, {missing} without it, {matched} match, told {told:?}"
    );
}

/// Spec: what a shortened pattern can't tell by itself is told as the library does: overlapping
/// places, assertions that see the text before, least counts, and flags.
#[test]
fn a_shortened_pattern_answers_as_the_whole_one() {
    let (_, patterns) = patterns(1 << 30);
    for (pattern, flags, text, expected) in [
        (r"\w+aa", "", "aaa", true),
        (r"\w+aa\s", "", "aaa ", true),
        (r"\w+ing\s", "", "ing sing ", true),
        (r"\w+ing\s", "", " ing ing ", false),
        (r"\w+ing\s[a-z]+", "", "ing a xing b", true),
        (r"\w+ing\b", "", "singer", false),
        (r"\w*ing\s", "", "ing ", true),
        (r"(\w+ing)?x", "", "x", true),
        (r"\w+ing(?:\sa+){2}", "", "sing aa a", true),
        (r"\w+ing(?:\sa+){2}", "", "sing aa", false),
        (r"\w+ing\s", "", "éing ", true),
        (r"[a-z]+ing\s", "", "éing ", false),
        (r"\w*\bing\s", "", "xing ", false),
        (r"(?:\b\w)+ing\s", "", "xaing ", false),
        (r"\d\w+ing\s", "", "xing ", false),
        (r"\w+in\s\w+river", "", "xin ariver", true),
        (r"\w+ing\ [a-z]+", "x", "xinga", false),
        (r"\w+ing\ [a-z]+", "x", "xing a", true),
        (r"\w+(?-i:ing)\s", "i", "xING ", false),
        (r"\w+(?-i:ing)\sA", "i", "Xing a", true),
        (r"\w+ing\s*\d*", "", "xing", true),
        (r"\w+ing.*river", "", "xing a\nriver", false),
        (r"\w+ing.*river", "s", "xing a\nriver", true),
        (r"\w+ing.*?river", "", "xing a river river", true),
        (r"\w+ing\s[a-z]+", "", "xinga ing b", false),
        (r"\w+ing\s[a-z]+", "", "xing 7 ing a xing b", true),
        (r"\w+ing\s[a-z]+", "", "xing 7 ing a xing 7", false),
        (r"\w*ing\s[a-z]+", "", "ing 7 ing a", true),
        (r"\w+ing(?R:$)\s", "m", "xing\r\n", true),
        (r"\w+ing[a&&b]", "", "xinga", false),
        (r"\w+ing(?:\s+?)??x", "", "singx", true),
        (r"\w+ing(?:\d{2})??x", "", "singx", true),
        (r"\w+ing(?:\s+?){0,1}?x", "", "singx", true),
        (r"(?-U)\w+ing(?:\s+)?x", "", "singx", true),
        (r"(?U)\w+ing\s+x", "", "sing  x", true),
        (r"(?-u:\w)+ing\s", "", "éing ", false),
    ] {
        let library = library(pattern, flags);
        assert_eq!(library.is_match(text), expected, "{pattern} on {text:?}");
        let ours = shortened(&patterns, pattern, flags);
        assert_eq!(ours.is_match(text), expected, "{pattern} on {text:?}");
    }
}

/// Spec: a filter's pattern without its run is built once its searches have paid for it; then it tells by
/// itself, and answers are alike before and after. A pattern that a row supplies has none, however often
/// it is searched with, and neither has a long one.
#[test]
fn a_pattern_is_shortened_once_it_is_worth_it() {
    let (_, patterns) = patterns(1 << 30);
    let ours = patterns.matcher(r"\w+ing\s[a-z]+", "").unwrap();
    let shortened = ours.shortened.as_ref().unwrap();
    for i in 0..=fixed::WORTH_IT {
        assert!(!shortened.is_built(), "after {i}");
        assert!(ours.is_match("a painting of"));
    }
    assert!(shortened.is_built());
    let tells = |text: &str| ours.told(ours.literal.as_deref().unwrap(), text);
    assert_eq!(tells("a painting of"), Some(true));
    assert_eq!(tells("a painting 7, a painting of"), Some(true));
    assert_eq!(tells("a painting 7"), Some(false));
    assert_eq!(tells("a painting 7, ing a"), None);
    assert!(!ours.is_match("a painting 7, ing a"));
    // A flag given many times is written once, and what is kept stays short.
    let flagged = patterns
        .matcher(r"\w+ing\s[a-z]+", &"sm".repeat(30_000))
        .unwrap();
    assert_eq!(
        flagged.shortened.as_ref().unwrap().written(),
        r"(?s)(?m)\w+ing\s[a-z]+"
    );
    assert!(flagged.is_match("a painting of"));
    let flags = patterns.matcher("a", &"i".repeat(PatternLimits::DEFAULT.text + 1));
    assert!(matches!(
        flags,
        Err(PatternError::Limit(PatternLimit::Text(_)))
    ));
    let long = r"\w+ing\s".to_owned() + &"[a-z]".repeat(50);
    let long = patterns.matcher(&long, "").unwrap();
    assert!(long.shortened.is_none() && !long.is_match("a painter"));
}

#[derive(Debug, PartialEq)]
enum Kind {
    /// Its text only says no.
    No,
    /// The character before its text decides.
    Before,
    /// That and what follows.
    Short,
}

/// Spec: the fixed text is found wherever a run that could also be it stands before it, and only
/// where the pattern starts with the two do that place and what follows it decide.
#[test]
fn a_fixed_text_is_found_behind_a_run_that_could_be_it() {
    use Kind::{Before, No, Short};
    let (_, patterns) = patterns(1 << 30);
    for (pattern, expected) in [
        (r"\w+ing", Some(("ing", Before))),
        (r"(\w*)(ing)", Some(("ing", Before))),
        (r"\w+ing\s*", Some(("ing", Short))),
        (r"\w+ing\s[a-z]+", Some(("ing", Short))),
        (r"(\w+)ing\s", Some(("ing", Short))),
        (r"\w+(ing)\s\d", Some(("ing", Short))),
        (r"(\w+ing)\s", Some(("ing", Short))),
        (r"\w+ing\b", Some(("ing", Short))),
        (r"(?m)\w+ing$", Some(("ing", Short))),
        (r"\w+ing\s\w+rth", Some(("ing", Short))),
        (r"\w+in\s\w+river", Some(("river", No))),
        (r"\w+ed\s+States", Some(("ed", No))),
        (r"\w+ed\s+by", Some(("ed", No))),
        (r"\w+s\s+\(", Some(("s", No))),
        (r"\w+s\s+\(\w+", Some(("s", No))),
        (r"\w+ing\s*\.{3}", Some(("ing", No))),
        (r"\w{2,}ing", Some(("ing", No))),
        (r"\w+\bing\s", Some(("ing", No))),
        (r"(?m)^\w+ing\s", Some(("ing", No))),
        (r"(a|b)*(\w+ing\s[a-z]+)", Some(("ing", No))),
        (r"\s\w+er[a-z]+ing\s", Some(("ing", No))),
        (r"a\w+ing", None),
        (r"\w+\s+Holmes", None),
        (r"\w+ing|x", None),
        (r"(\w+ing)?\s", None),
        (r"^\w+ing\s", None),
        (r"(?s)^\w+ing\s", None),
        (r"\A\w+ing\s", None),
        (r"(^\w+)ing\s", None),
        (r"\w+ing\s\z", None),
    ] {
        let built = patterns.get(pattern, "", false).unwrap();
        let found = match built.literal.as_deref() {
            Some(super::Literal::Fixed(found)) => Some(found),
            _ => None,
        };
        let found = found.map(|found| {
            let kind = match &found.start {
                None => No,
                Some(start) if start.ends => Before,
                Some(_) => Short,
            };
            (found.text.needle(), kind)
        });
        let expected = expected.map(|(text, kind): (&str, _)| (text.as_bytes(), kind));
        assert_eq!(found, expected, "{pattern}");
    }
}

/// Spec: a filter's pattern without its run is paid for by its request before it is built, as long as the
/// filter lives, and built only where that is little of what is free; else the whole one tells, which is
/// no refusal, and later it is tried again.
#[test]
fn a_shortened_pattern_is_charged_or_not_built() {
    if !alone() {
        return;
    }
    let (envelope, patterns) = patterns(128 << 20);
    let ours = patterns.matcher(r"\w+ing\s[a-z]+", "").unwrap();
    let shortened = ours.shortened.as_ref().unwrap();
    let before = envelope.used();
    let search = |times: u32| {
        for _ in 0..times {
            assert!(ours.is_match("a painting of") && !ours.is_match("a painting 7"));
        }
    };
    let elsewhere = envelope.part();
    elsewhere.charge(100 << 20).unwrap();
    let peak = envelope.peak();
    search(fixed::WORTH_IT);
    assert!(!shortened.is_built());
    assert_eq!(envelope.peak(), peak, "charged for a moment");
    drop(elsewhere);
    assert_eq!(envelope.used(), before);
    // Nor beside others that take a sixteenth already.
    let others = Arc::clone(patterns.beside.get().unwrap().as_ref().unwrap());
    others.charge(8 << 20).unwrap();
    shortened.build();
    assert!(!shortened.is_built());
    others.release(8 << 20);
    let ((), uncharged) = measure_within(&envelope, || search(fixed::WORTH_IT));
    assert!(shortened.is_built() && envelope.used() > before);
    // Searches fill tables, which nobody counts.
    assert!(uncharged < 1 << 20, "{uncharged} bytes");
    assert!(!envelope.refused());
    drop(ours);
    assert_eq!(envelope.used(), before);
}

/// Spec: classes are counted before the library joins them, also in the count: many ways to write the name
/// of one that is made of many are refused after a part of them.
#[test]
fn many_names_of_a_joined_class_are_refused_early() {
    // The library drops `_` and `-` from a name.
    let bit = |i: usize, at: usize| if i >> at & 1 == 0 { '_' } else { '-' };
    let name = |i: usize| (0..13).map(|at| bit(i, at)).collect::<String>();
    let class = |i: usize| format!(r"\p{{age{}=16.0}}", name(i));
    let text: String = (0..7_000).map(class).collect();
    let joined = std::cell::Cell::new(0);
    let asked = || {
        joined.set(joined.get() + 1);
        false
    };
    let built = build::build(
        &text,
        false,
        build::PROGRAM,
        PatternLimits::DEFAULT.work,
        &mut |_| Ok(()),
        &asked,
    );
    let refused = built.err();
    assert!(
        matches!(refused, Some(PatternError::Limit(PatternLimit::Work))),
        "{refused:?}"
    );
    assert!(
        (100..4_000).contains(&joined.get()),
        "{} joined",
        joined.get()
    );
    // What the count joined is no part of the limit: the last number of them accepted is as before.
    let (_, patterns) = patterns(1 << 30);
    for (times, accepted) in [(2_866, true), (2_867, false)] {
        let text = format!("[{}]", class(0).repeat(times));
        let built = patterns.get(&text, "", false);
        assert_eq!(built.is_ok(), accepted, "{times}");
    }
}
