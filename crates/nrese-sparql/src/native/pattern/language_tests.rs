//! What a pattern means: XPath's functions (F&O of 2007, 7.6.1, which SPARQL 1.1 names) and what is read
//! beside it.
use std::sync::Arc;

use nrese_exec::Budget;
use regex_syntax::hir::{Class, HirKind};

use super::{PatternError, PatternLimits, Patterns, Wanted, build, read, xpath_replacement};

fn patterns() -> Patterns {
    Patterns::within(Arc::new(Budget::unlimited()), None, PatternLimits::DEFAULT)
}

fn matches(pattern: &str, flags: &str, text: &str) -> Result<bool, PatternError> {
    Ok(patterns().get(pattern, flags, false)?.is_match(text))
}

/// Spec (F&O 7.6.1, 7.6.1.1, with XML Schema's Appendix F): what differs from the languages of most
/// libraries. The examples of the flags are the specification's.
#[test]
fn a_pattern_means_what_the_standard_says() {
    let mut wrong = Vec::new();
    for (pattern, flags, yes, no) in [
        // Subtraction, and signs that are operators elsewhere.
        ("^[a-z-[aeiou]]+$", "", "xyz", "xay"),
        ("^[a-z-[aeiou]]+$", "", "b", "-"),
        ("^[a&&b]+$", "", "a&b", "c"),
        ("^[a~~b]+$", "", "a~b", "c"),
        ("^[^a-z-[x]]+$", "", "Q1", "Qx"),
        // Blocks and categories.
        (r"^\p{IsGreek}$", "", "\u{3C0}", "\u{1F00}"),
        (r"^\p{IsBasicLatin}+$", "", "a~ 1", "\u{E9}"),
        (r"^\p{Lu}\P{Lu}$", "", "Ab", "AB"),
        (r"^\i\c*$", "", "_a-1", "1a"),
        // A blank is one of four characters: no-break space and form feed are none.
        (r"^\s{4}$", "", " \t\n\r", " \t\n\u{A0}"),
        (r"^\S[^\s]$", "", "\u{A0}\u{C}", "a "),
        (r"^[\i-[:]][\c-[:]]*$", "", "a.b", "a:b"),
        // `i` is of characters and ranges only.
        (r"^\p{Lu}+$", "i", "AB", "ab"),
        (r"^[\p{Lu}x]+$", "i", "AXx", "a"),
        ("^[A-Z-[IO]]+$", "i", "aB", "i"),
        ("^[^Q]$", "i", "x", "q"),
        ("^k$", "i", "\u{212A}", "x"),
        // `x`: blanks go, but not in a class; `#` is a character.
        ("hello world", "x", "helloworld", "hello world"),
        ("hello[ ]world", "x", "hello world", "helloworld"),
        ("hello\\ sworld", "x", "hello world", "helloworld"),
        ("^a#b$", "x", "a#b", "a"),
        // `q`: a text; only `i` counts beside it.
        ("B. OBAMA", "iq", "Mr. B. Obama", "Mr. Bx Obama"),
        (".*", "q", "a.*b", "abcd"),
        ("a b(", "qx", "a b(", "ab("),
        // `s` and `m`.
        ("hello.*world", "s", "hello\nworld", "hello"),
        ("^b$", "m", "a\nb\nc", "a\nbc"),
        // Groups and quantifiers.
        ("^(?:ab){2}?$", "", "abab", "ab"),
        ("^(|a)b$", "", "b", "aab"),
        ("^a{2,}$", "", "aaa", "a"),
        ("^a{0}b$", "", "b", "ab"),
        // Nothing, however often: no larger than once.
        ("((?:^|$)^|(?:^|$)$){100000}a", "", "a", "b"),
    ] {
        for (text, expected) in [(yes, true), (no, false)] {
            let got = matches(pattern, flags, text);
            if !got.as_ref().is_ok_and(|got| *got == expected) {
                wrong.push(format!("{pattern:?} {flags:?} on {text:?}: {got:?}"));
            }
        }
    }
    let newline = [matches("a.c", "", "a\nc"), matches("a.c", "", "a\rc")];
    if !matches!(newline, [Ok(false), Ok(true)]) {
        wrong.push(format!("'.' is all but a newline: {newline:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`docs/limits.md`): what the standard doesn't have is read where others read it alike, `\w` as
/// Unicode has it, and refused by its name where they don't, or where no search here can do it.
#[test]
fn what_the_standard_does_not_have_is_read_or_refused_by_name() {
    for (pattern, yes, no) in [
        (r"\bab\b", "x ab", "xab"),
        (r"\Bb", "ab", "b"),
        (r"\Aab\z", "ab", "abb"),
        (r"^a\/b\@\ c$", "a/b@ c", "a b c"),
        ("^a}]$", "a}]", "a"),
        ("^(?i)ab$", "AB", "b"),
        ("^a(?i:b)c$", "aBc", "aBC"),
        ("^(?:(?i)a|b)c$", "Bc", "BC"),
        ("^(?i)a(?-i)b$", "Ab", "AB"),
        ("(?s)a.b", "a\nb", "a"),
        ("(?m)^b$", "a\nb", "ab"),
        (r"^(?P<x>a)(?<y>b)$", "ab", "a"),
        (r"^\pL\p{Alphabetic}$", "a\u{E9}", "a1"),
        (r"^\p{White_Space}+$", " \u{A0}\u{C}\u{2003}", "_"),
        (r"^\x41\u0042\x{43}\f$", "ABC\u{C}", "ABC"),
        (r"^\w+$", "foo_b\u{E4}r1", "a+b"),
    ] {
        assert!(matches(pattern, "", yes).unwrap(), "{pattern} on {yes:?}");
        assert!(!matches(pattern, "", no).unwrap(), "{pattern} on {no:?}");
    }
    for (pattern, name) in [
        (r"(a)\1", "a back-reference"),
        ("a(?=b)", "a look-around"),
        ("(?<!a)b", "a look-around"),
        ("a*+b", "a possessive quantifier"),
        ("[[:alpha:]]", "a '[' in a class"),
        ("[a[b]]", "a '[' in a class"),
        ("[]", "a ']' that begins a class"),
        ("[]]", "a ']' that begins a class"),
        ("[^]a]", "a ']' that begins a class"),
        (r"\v", "'\\v'"),
        (r"\p{age=16.0}", "the property 'age'"),
        (r"\P{Is_A-ge:3.0}", "the property 'age'"),
        ("(?x)a b", "a flag other than"),
    ] {
        let refused = matches(pattern, "", "ab").unwrap_err();
        assert!(
            matches!(refused, PatternError::Construct(_)),
            "{pattern}: {refused:?}"
        );
        assert!(refused.to_string().contains(name), "{pattern}: {refused}");
    }
    for pattern in [
        "(",
        ")",
        "a**",
        "*a",
        "a{2,1}",
        "a{,2}",
        "[b-a]",
        r"\q",
        r"\p{Nope}",
        r"\p{IsNope}",
        "(?)",
        "(?z)",
        "(?<1",
        "(?<a>b)(?<a>c)",
        r"\x4",
        r"[\b]",
        "a\\",
    ] {
        let refused = matches(pattern, "", "a");
        assert!(
            matches!(refused, Err(PatternError::Invalid)),
            "{pattern}: {refused:?}"
        );
    }
    assert!(matches!(matches("a", "z", "a"), Err(PatternError::Invalid)));
}

/// Spec (F&O 7.6.3, `fn:replace`): of alternatives that match at one place the first is taken, and `$1` is
/// what its group matched: joining those of one character, and what all begin with, changes neither. Held
/// against the library's own reading, where the two languages agree, for beginnings that match in one way.
#[test]
fn seeded_alternatives_are_taken_in_order() {
    let mut x = nrese_seed::seed().unwrap_or(0) | 1 << 40;
    let mut next = move |most: usize| {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (x >> 33) as usize % most
    };
    let parts = [
        "a", "b", r"\s", "[ab]", "[^a]", r"\d", "ab", r"a\s", r"\sa", "abc", r"\s\d", "", "(b)",
        r"(\s|b)", "a[bc]", r"a\sb",
    ];
    // What all begin with decides nothing, however often it may match: the library takes `a*` off, and
    // finds the second one first.
    for (text, pattern, expected) in [
        ("aabx", "a*(abx)|a*b", "[abx]"),
        ("aab", "a{1,2}(ab)|a{1,2}b", "[ab]"),
        ("aab", "a+?(ab)|a+?b", "[ab]"),
        ("xaab", "x(?:a*(ab)|a*b)", "[ab]"),
        ("aab", "a{2}(b)|a{2}", "[b]"),
        ("ab", "(a)b|(a)", "[a]"),
        // A run that what follows can't be part of ends in one place.
        ("a.b@xy", r"[\w.]+@(x)|[\w.]+@(xy)", "[x]y"),
        ("12-34", r"\d+-(3)|\d+-(34)", "[3]4"),
    ] {
        let ours = patterns().get(pattern, "", true).unwrap();
        let marked = xpath_replacement("[$1]", ours.groups()).unwrap();
        assert_eq!(
            ours.replace_all(text, &marked),
            expected,
            "{pattern} on {text:?}"
        );
    }
    let mut replaced = 0;
    for _ in 0..3_000 {
        let mut branches = |from: usize| {
            let all = (0..2 + next(5)).map(|_| {
                let first = parts[next(parts.len())];
                [first, parts[next(parts.len())]][..1 + next(2)].concat()
            });
            let shared = ["", "", "a", r"\s", "(a)b"][from % 5];
            Vec::from_iter(all.map(|branch| format!("{shared}{branch}"))).join("|")
        };
        let inner = format!("(?:{})", branches(0));
        let pattern = match branches(1).len() % 3 {
            0 => format!("({})c?", branches(2)),
            1 => format!("({}|{inner})", branches(3)),
            _ => format!("({inner}|{})+", branches(4)),
        };
        let library = regex::Regex::new(&pattern).unwrap();
        let ours = patterns().get(&pattern, "", true).unwrap();
        let groups = library.captures_len() - 1;
        assert_eq!(ours.groups(), groups, "{pattern}");
        let marked = xpath_replacement("<$0,$1,$2>", groups).unwrap();
        for text in ["ab c1 abca", "b  a1ab\tb", "aab b2 cabc a", "1 a a b"] {
            let expected = library.replace_all(text, marked.as_str());
            assert_eq!(
                ours.replace_all(text, &marked),
                expected,
                "{pattern} on {text:?}"
            );
            replaced += usize::from(expected != text);
        }
    }
    assert!(replaced > 5_000, "{replaced}");
}

/// Spec (F&O 7.6.3): the first alternative that matches is taken, whether its groups are asked for or only the
/// place. A list whose entries begin alike may be as long as one that shares nothing.
#[test]
fn a_list_of_alternatives_that_begin_alike_may_be_long() {
    let list = |entry: &str, entries: u32| {
        let all = (1..=entries).map(|i| entry.replace('#', &i.to_string()));
        Vec::from_iter(all).join("|")
    };
    let asked = [Wanted::Match, Wanted::Place, Wanted::Groups];
    for (entry, entries, text) in [
        (r"[\w.-]+@host#\.org", 2_800, "to: a.b@host2799.org"),
        (r"\w+ing#", 4_600, "xing4600"),
        (r"\d+-#x", 1_500, "12-1500x"),
        (r"\s*word#,", 1_500, " word77,"),
        (".*word#,", 1_500, "a word1200,"),
    ] {
        for wanted in asked {
            let built = patterns().find(&list(entry, entries), "", wanted, 0);
            let matches = built.as_ref().is_ok_and(|p| p.is_match(text));
            assert!(matches, "{entry}, {wanted:?}: {:?}", built.err());
        }
    }
    let same = "((?:^?^|^?$?)+a|(?:^?^|^?$?)b){900}";
    for wanted in asked {
        let built = patterns().find(same, "", wanted, 0).unwrap();
        assert!(built.is_match(&"ab".repeat(450)), "{wanted:?}");
    }
    // One that is read twice asks for the room of its classes once.
    let classes = Vec::from_iter((0..600).map(|_| r"-*\W")).join("|");
    let room_for = |wanted| {
        let mut asked = 0;
        let mut room = |more| {
            asked += more;
            Ok(())
        };
        let flags = read::flags("").unwrap();
        build::build(
            &classes,
            flags,
            wanted,
            build::PROGRAM,
            0,
            &mut room,
            &|| false,
        )
        .unwrap();
        asked
    };
    assert!(room_for(Wanted::Match) > 0);
    assert_eq!(room_for(Wanted::Place), room_for(Wanted::Match));
    // "ing1" stands first in the pattern: it is taken, though "ing2" stands further behind.
    let place = patterns().find(r"\w+ing1|\w+ing2", "", Wanted::Place, 0);
    assert_eq!(place.unwrap().replace_all("xing1ing2", "#"), "#ing2");
}

/// Spec ([`Wanted`]): what all alternatives begin with is held once where only a match is asked for, and for a
/// place too where it ends in one: a pattern is no larger than what is asked of it needs.
#[test]
fn what_alternatives_share_is_held_once() {
    let size = |entry: &str, wanted| {
        let all = Vec::from_iter((1..=12).map(|i| entry.replace('#', &i.to_string())));
        let built = patterns().find(&all.join("|"), "", wanted, 0).unwrap();
        built.regex.memory_usage()
    };
    let (run, apart) = (r"\w+ing#", r"[\w.-]+@host#");
    // Which one matches is clear only from the whole.
    assert!(4 * size(run, Wanted::Match) < size(run, Wanted::Place));
    assert!(size(apart, Wanted::Place) < 2 * size(apart, Wanted::Match));
}

/// Spec (`docs/limits.md`): a stop is heard while a pattern is read, of plain characters too.
#[test]
fn a_stop_is_heard_while_a_pattern_is_read() {
    for text in ["a".repeat(1_000), r"\w".repeat(100), "[a-c]|".repeat(100)] {
        let asked = std::cell::Cell::new(0);
        let stopped = || asked.replace(asked.get() + 1) >= 50;
        let flags = read::flags("").unwrap();
        let read = read::read(&text, flags, true, 0, &mut |_| Ok(()), &stopped);
        assert!(matches!(read.err(), Some(PatternError::Stopped)));
    }
}

/// Spec (`docs/ops/config-reference.md`, `budgets.pattern_work`): the steps are those that are made. A large
/// class beside thousands of small ones is one class, joined once, however they are written.
#[test]
fn a_large_class_beside_many_small_ones_is_joined_once() {
    let spread = (0x800..).step_by(2).filter_map(char::from_u32);
    let listed = spread.take(16_000).collect::<String>();
    let work = |text: &str| {
        let flags = read::flags("").unwrap();
        read::read(text, flags, true, 1 << 24, &mut |_| Ok(()), &|| false).map(|read| read.hir)
    };
    let whole = work(&format!(r"[{listed}\s]")).unwrap();
    let HirKind::Class(Class::Unicode(class)) = whole.kind() else {
        panic!("{whole:?}")
    };
    assert!(class.ranges().len() > 15_000);
    let many = r"|\s".repeat(4_500);
    let inside = r"\s".repeat(4_500);
    for text in [
        format!("[{listed}{inside}]"),
        format!("[{listed}]{many}"),
        format!("(?:[{listed}]{many})|[{listed}]"),
    ] {
        let read = work(&text).unwrap();
        assert!(read == whole, "{}", &text[text.len() - 40..]);
    }
    // What all begin with is taken off.
    let front = work(&format!(r"a[{listed}]{}", r"|a\s".repeat(4_500))).unwrap();
    assert!(front == work(&format!(r"a[{listed}\s]")).unwrap());
}
