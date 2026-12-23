//! What a compiled pattern costs, who pays for it, and how long.
use nrese_exec::Envelope;
use nrese_exec::measure::{alone, measure_within};

use super::*;

fn patterns(limit: usize) -> (Envelope, Patterns) {
    let envelope = Envelope::new(Some(limit), None);
    let patterns = Patterns::within(Arc::new(envelope.part()), None);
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
    // Beside a character outside ASCII `\b` ends the fast search.
    let text = format!("{}c", "é".repeat(100));
    for groups in [30, 300] {
        let (envelope, patterns) = patterns(1 << 30);
        let written = format!(r"\b{}c", "(a)?".repeat(groups));
        let (replaced, uncharged) = measure_within(&envelope, || {
            let pattern = patterns.get(&written, "", true).expect("compiles");
            pattern.replace_all(&text, "$1")
        });
        assert_eq!(
            (replaced.as_str(), uncharged),
            (text.as_str(), 0),
            "{groups}"
        );
    }
}

/// Spec: where a request has no room for one more pattern it lets go those nobody uses, and
/// only then is refused for memory; a refusal is no mark on the pattern.
#[test]
fn a_request_without_room_lets_unused_patterns_go_before_it_is_refused() {
    let one = {
        let (envelope, patterns) = patterns(64 << 20);
        patterns.get(r"^\w{1,15}a", "", false).expect("compiles");
        envelope.used()
    };
    let (envelope, patterns) = patterns(build::ceiling(64) + 2 * one);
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
    assert!(envelope.peak() <= build::ceiling(64) + 2 * one);
}

/// Spec: a stopped request builds no more patterns: it reserves nothing for one, and the stop
/// doesn't make it invalid.
#[test]
fn a_stopped_request_builds_no_pattern() {
    let token = CancellationToken::new();
    let envelope = Envelope::new(Some(64 << 20), None);
    let patterns = Patterns::within(Arc::new(envelope.part()), Some(token.clone()));
    token.cancel();
    let stopped = patterns.get("b", "", false).unwrap_err();
    assert!(matches!(stopped, PatternError::Stopped), "{stopped:?}");
    assert_eq!(envelope.peak(), 0);
}

/// Spec: a pattern past a limit of the engine is refused by that limit's name, and only one
/// that isn't a regular expression is called invalid.
#[test]
fn each_limit_refuses_by_its_name() {
    let (_, patterns) = patterns(1 << 30);
    let refused = |text: &str, flags: &str| patterns.get(text, flags, false).unwrap_err();
    for (text, flags, limit) in [
        ("a".repeat(build::TEXT + 1), "", PatternLimit::Text),
        (
            format!("{}a{}", "(".repeat(251), ")".repeat(251)),
            "",
            PatternLimit::Nesting,
        ),
        (r"\W".repeat(1000), "", PatternLimit::Classes),
        (r"\p{Any}".repeat(200), "i", PatternLimit::Classes),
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
