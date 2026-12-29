//! A rule's constants: which literals a ruleset set anew may name, which a stored one keeps, and
//! what a refusal says.

use std::sync::Arc;

use nrese_engine::{Dictionary, TermId};
use nrese_rdf::{DatatypeRef, Literal, LiteralRef, NamedNodeRef};

use crate::ir::{self, ParseError, Vocabulary};
use crate::program::{RuleFormat, RuleProgram, UserRules};
use crate::vocabulary::LocalVocabulary;

/// Rule constants as terms of a store's dictionary.
struct Interned(Dictionary);

impl Vocabulary for Interned {
    fn iri(&mut self, iri: &str) -> u64 {
        let iri = NamedNodeRef::new_unchecked(iri);
        self.0.intern(iri.into()).raw()
    }

    fn literal(&mut self, lexical: &str, datatype: DatatypeRef<'_>) -> u64 {
        let literal = LiteralRef::new_typed_literal(lexical, datatype);
        self.0.intern(literal.into()).raw()
    }

    fn language_literal(&mut self, _: &str, _: &str) -> u64 {
        unreachable!("no rule here names a tagged literal")
    }
}

/// Spec: a constant's datatype is an IRI (RDF 1.2 Concepts §3.3), so it holds no U+0000
/// (RFC 3987 §2.2), which separates a datatype from its text in a dictionary key: with one
/// in it, `"x"` of `rdf:langString`, U+0000 and `z` would come back as another literal, of
/// `rdf:langString`. Both rule syntaxes refuse it, as they refuse the two language
/// datatypes, at the rule's or the axiom's line; a neighbour of each name is taken.
#[test]
fn a_rule_datatype_that_is_no_datatype_iri_is_refused() {
    let mut wrong = Vec::new();
    for name in ["langString", "dirLangString"] {
        for (ending, right) in [("", false), ("\0z", false), ("X", true)] {
            let datatype = format!("rdf:{name}{ending}");
            let axiom = format!(
                "Prefices\n{{\n  rdf : {}\n}}\nAxioms\n{{\n  <urn:s> <urn:p> \"x\"^^<{datatype}>\n}}\n",
                ir::RDF
            );
            let pie = UserRules::pie("r.pie", axiom).map(drop);
            let rule = format!("\nr: (?x rdf:value \"x\"^^{datatype}) -> (?x rdf:type rdf:List)");
            let ir = ir::parse_rules(&rule, &mut LocalVocabulary::default()).map(drop);
            for (syntax, line, got) in [("pie", 7, pie), ("rule", 2, ir)] {
                let as_specified = match &got {
                    Ok(()) => right,
                    Err(error) => !right && error.position.is_some_and(|at| at.line == line),
                };
                if !as_specified {
                    wrong.push(format!("{syntax} {datatype:?}: {got:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: a constant's language tag is well-formed (BCP 47 §2.2.9), so not empty: a ruleset
/// set anew is refused at the axiom's line, and one already stored is taken with that
/// refusal beside it. U+0000 ends a tag, so neither takes what follows it.
#[test]
fn a_rule_literal_whose_language_tag_is_malformed_is_refused() {
    for (tag, new, stored) in [
        ("en", true, true),
        ("EN-gb", true, true),
        ("", false, true),
        ("en-", false, true),
        ("\u{fc}bung", false, true),
        ("en\0z", false, false),
        ("\0", false, false),
    ] {
        let axiom = format!("Axioms\n{{\n  <urn:s> <urn:p> \"x\"@{tag}\n}}\n");
        let at = |error: ParseError| error.position.map(|at| at.line);
        let refused = UserRules::pie("r.pie", axiom.as_str()).err().map(at);
        assert_eq!(refused, (!new).then_some(Some(3)), "new: {tag:?}");
        let taken = UserRules::stored("r.pie", &axiom, RuleFormat::Pie);
        let warned = taken.map(|(_, refusal)| refusal.map(at)).map_err(at);
        let expected = stored.then_some(refused).ok_or(Some(3));
        assert_eq!(warned, expected, "stored: {tag:?}");
    }
}

/// Spec: the refusal a stored ruleset is taken with is one line of bounded length, for a
/// log: it names the rules, the rule, the literal and its datatype or tag, each cut to 100
/// characters, control characters and line separators escaped.
#[test]
fn a_refusal_is_one_line_of_bounded_length() {
    let (long, cut) = ("y".repeat(1000), format!("{}…", "y".repeat(100)));
    for (literal, shown) in [
        (
            "\"a\\nb\u{2028}\"^^<c\u{1b}d>".to_owned(),
            "\"a\\nb\\u{2028}\"^^<c\\u{1b}d>: ".to_owned(),
        ),
        (
            format!("\"{long}\"^^<{long}>"),
            format!("\"{cut}\"^^<{cut}>: "),
        ),
        (format!("\"{long}\"@{long}"), format!("\"{cut}\"@{cut}: ")),
    ] {
        let text =
            format!("Rules\n{{\nId: {long}\n  s <urn:p> {literal}\n  ---\n  s <urn:q> s\n}}\n");
        let (_, refusal) = UserRules::stored("r\n.pie", &text, RuleFormat::Pie).unwrap();
        let refusal = refusal.unwrap().to_string();
        let expected = format!("line 3, column 1: rule r\\n.pie#{cut}: {shown}");
        assert!(refusal.starts_with(&expected), "{refusal}\n{expected}");
        assert!(refusal.len() < expected.len() + 100, "{refusal}");
        assert!(!refusal.contains(char::is_control), "{refusal:?}");
    }
}

/// Spec: U+0000 in a constant's text is the text's own: the literal comes back as written.
#[test]
fn a_rule_literal_whose_text_holds_a_separator_keeps_it() {
    let axiom = "Axioms\n{\n  <urn:s> <urn:p> \"x\0y\"^^<urn:datatype>\n}\n";
    let rules = UserRules::pie("r.pie", axiom).unwrap();
    let program = RuleProgram::new(None, Some(Arc::new(rules))).unwrap();
    let mut store = Interned(Dictionary::default());
    let [_, _, object] = program.axiom_triples(&mut store).unwrap()[0];
    let datatype = NamedNodeRef::new_unchecked("urn:datatype");
    let written = Literal::new_typed_literal("x\0y", DatatypeRef::new(datatype).unwrap());
    assert_eq!(
        store.0.decode(TermId::from_raw(object)),
        Some(written.into())
    );
}
