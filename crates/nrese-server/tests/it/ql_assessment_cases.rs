use super::*;

const PREFIXES: &str = r#"
@prefix : <urn:example:> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
"#;

const DISJOINT_DATA: &str = ":p a owl:DatatypeProperty ; owl:propertyDisjointWith :q .
    :q a owl:DatatypeProperty . :a a owl:NamedIndividual .";
const A_COMPLEMENT: &str = ":A a owl:Class . _:notA a owl:Class ; owl:complementOf :A .";
const UPDATE: &str = "/dataset/update";
const SPARQL_UPDATE: &str = "application/sparql-update";
const UPDATE_PREFIXES: &str =
    "PREFIX : <urn:example:> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

#[derive(Clone, Copy)]
enum Expected {
    Consistent,
    Inconsistent,
    Undecided(&'static str),
    FixtureUndecided(&'static str),
}

impl Expected {
    fn verdict(self) -> &'static str {
        match self {
            Self::Consistent => "consistent",
            Self::Inconsistent => "inconsistent",
            Self::Undecided(_) | Self::FixtureUndecided(_) => "undecided",
        }
    }
}

const WITNESSES: &str = include_str!("../../../nrese-store/src/ql_consistency/witnesses.tsv");
const ACCEPTANCE: &str = include_str!("../../../nrese-store/src/ql_consistency/acceptance.tsv");

fn fixed_cases() -> impl Iterator<Item = (&'static str, String, Expected)> {
    let witnesses = WITNESSES.lines().map(|line| {
        let mut fields = line.splitn(4, '\t');
        let name = fields.next().unwrap();
        let verdict = fields.next().unwrap();
        let causes = fields.next().unwrap();
        let expected = match verdict {
            "Consistent" => Expected::Consistent,
            "Inconsistent" => Expected::Inconsistent,
            "Undecided" => Expected::FixtureUndecided(causes),
            _ => panic!("unknown verdict {verdict}"),
        };
        (name, fields.next().unwrap().to_owned(), expected)
    });
    let acceptance = ACCEPTANCE.lines().map(|line| {
        let mut fields = line.split('\t');
        let name = fields.next().unwrap();
        let expected = match fields.next().unwrap() {
            "C" | "CN" => Expected::Consistent,
            "I" => Expected::Inconsistent,
            "N" => Expected::Undecided("omitted-negative"),
            "P" => Expected::Undecided("omitted-positive"),
            verdict => panic!("unknown verdict {verdict}"),
        };
        (name, fields.collect::<Vec<_>>().join("\n"), expected)
    });
    witnesses.chain(acceptance)
}

fn fixture_cause(cause: &str) -> &'static str {
    match cause {
        "GlobalRestriction" => "global-restriction",
        "OmittedNegative" => "omitted-negative",
        "OmittedPositive" => "omitted-positive",
        "Residue" => "residue",
        "Unsupported" => "unsupported",
        "UnknownDatatype" => "unknown-datatype",
        _ => panic!("unknown cause {cause}"),
    }
}

fn check_info(info: &Value, expected: Expected) -> TestResult {
    if info["consistency"].as_str() != Some(expected.verdict()) {
        return Err(format!("expected {}, got {info}", expected.verdict()).into());
    }
    if let Expected::Undecided(cause) = expected
        && !info["undecided"]["causes"]
            .as_array()
            .is_some_and(|causes| causes.iter().any(|value| value.as_str() == Some(cause)))
    {
        return Err(format!("expected cause {cause}, got {info}").into());
    }
    if let Expected::FixtureUndecided(causes) = expected {
        let want = causes
            .split(',')
            .map(fixture_cause)
            .collect::<std::collections::BTreeSet<_>>();
        let actual = info["undecided"]["causes"]
            .as_array()
            .ok_or("missing QL causes")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        if want != actual {
            return Err(format!("expected causes {want:?}, got {info}").into());
        }
    }
    Ok(())
}

async fn maintained(input: &str, expected: Expected) -> TestResult {
    let app = app(StoreConfig::in_memory(), ReasoningMode::Owl2Ql)?;
    let before = get(&app, INFO).await?.json()?;
    let write = post(&app, DATA, TURTLE, input).await?;
    let after = get(&app, INFO).await?.json()?;
    if matches!(expected, Expected::Inconsistent) {
        if write.status != StatusCode::BAD_REQUEST
            || write.json()?["type"] != "https://nrese.dev/problems/reasoner-reject"
        {
            return Err(format!(
                "expected an OWL refusal, got {} {}",
                write.status, write.body
            )
            .into());
        }
        if before["revision"] != after["revision"] || before["quad_count"] != after["quad_count"] {
            return Err(format!("refused write changed the snapshot: {before} to {after}").into());
        }
    } else {
        if write.status != StatusCode::NO_CONTENT {
            return Err(format!(
                "expected an applied write, got {} {}",
                write.status, write.body
            )
            .into());
        }
        check_info(&after, expected)?;
    }
    Ok(())
}

async fn imported_and_reopened(input: &str, expected: Expected) -> TestResult {
    // The route's store opens, loads, rebuilds and reopens as on any disk
    // ([`crate::support::store_dir`]).
    let directory = crate::support::store_dir()?;
    let open = || {
        app(
            StoreConfig::on_disk(directory.path()),
            ReasoningMode::Owl2Ql,
        )
    };
    let first = open()?;
    let imported = post(&first, IMPORT, TURTLE, input).await?;
    if imported.status != StatusCode::OK {
        return Err(format!(
            "expected a bulk load, got {} {}",
            imported.status, imported.body
        )
        .into());
    }
    check_info(&get(&first, INFO).await?.json()?, expected)?;
    let rebuilt = post(&first, REBUILD, "", "").await?;
    if rebuilt.status != StatusCode::OK {
        return Err(format!(
            "expected a rebuild, got {} {}",
            rebuilt.status, rebuilt.body
        )
        .into());
    }
    check_info(&get(&first, INFO).await?.json()?, expected)?;
    drop(first);
    check_info(&get(&open()?, INFO).await?.json()?, expected)
}

/// A write and a published snapshot give the same OWL verdict on the same asserted input.
/// The bulk-load route's store is kept in memory where the machine has one
/// ([`crate::support::store_dir`]); it is opened, rebuilt and reopened all the same.
#[tokio::test]
async fn assessments_follow_asserted_input_across_routes() {
    let mut failures = Vec::new();
    for (name, body, expected) in fixed_cases() {
        let input = format!("{PREFIXES}{body}");
        for (route, result) in [
            ("maintained write", maintained(&input, expected).await),
            (
                "bulk load, rebuild and reopen",
                imported_and_reopened(&input, expected).await,
            ),
        ] {
            match result {
                Ok(()) => println!("{name}\t{route}\tmatched"),
                Err(error) => failures.push(format!("{name}\t{route}\t{error}")),
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_second_insertion_uses_witnesses_from_the_base() -> TestResult {
    for (base, added, cause) in [
        (
            format!("{A_COMPLEMENT}\n:a a owl:NamedIndividual, _:notA ."),
            ":a a :A .",
            "omitted-negative",
        ),
        (
            format!(r#"{DISJOINT_DATA} :a :p "v"^^:t ."#),
            r#":a :q "v"^^:t ."#,
            "unknown-datatype",
        ),
    ] {
        let app = app(StoreConfig::in_memory(), ReasoningMode::Owl2Ql)?;
        let first = post(&app, DATA, TURTLE, &format!("{PREFIXES}{base}")).await?;
        assert_eq!(first.status, StatusCode::NO_CONTENT, "{}", first.body);
        let before = get(&app, INFO).await?.json()?;
        let second = post(&app, DATA, TURTLE, &format!("{PREFIXES}{added}")).await?;
        assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.body);
        assert_eq!(
            second.json()?["type"],
            "https://nrese.dev/problems/reasoner-reject"
        );
        check_info(&before, Expected::Undecided(cause))?;
        let after = get(&app, INFO).await?.json()?;
        assert_eq!(before["revision"], after["revision"]);
        assert_eq!(before["quad_count"], after["quad_count"]);
    }
    Ok(())
}

#[tokio::test]
async fn a_deletion_repairs_an_imported_data_property_clash() -> TestResult {
    let app = app(StoreConfig::in_memory(), ReasoningMode::Owl2Ql)?;
    let input =
        format!(r#"{PREFIXES}{DISJOINT_DATA} :a :p "1"^^xsd:integer ; :q "01"^^xsd:integer ."#);
    let imported = post(&app, IMPORT, TURTLE, &input).await?;
    assert_eq!(imported.status, StatusCode::OK, "{}", imported.body);
    check_info(&get(&app, INFO).await?.json()?, Expected::Inconsistent)?;
    let repaired = post(
        &app,
        UPDATE,
        SPARQL_UPDATE,
        &format!(r#"{UPDATE_PREFIXES} DELETE DATA {{ :a :q "01"^^xsd:integer . }}"#),
    )
    .await?;
    assert_eq!(repaired.status, StatusCode::NO_CONTENT, "{}", repaired.body);
    check_info(&get(&app, INFO).await?.json()?, Expected::Consistent)?;
    assert_eq!(get(&app, READY).await?.status, StatusCode::OK);
    let rebuilt = post(&app, REBUILD, "", "").await?;
    assert_eq!(rebuilt.status, StatusCode::OK, "{}", rebuilt.body);
    check_info(&get(&app, INFO).await?.json()?, Expected::Consistent)
}

#[tokio::test]
async fn versioned_reports_publish_the_owl_verdict() -> TestResult {
    let app = app(StoreConfig::in_memory(), ReasoningMode::Owl2Ql)?;
    let input = format!("{PREFIXES}owl:Thing rdfs:subClassOf owl:Nothing .");
    let imported = post(&app, IMPORT, TURTLE, &input).await?;
    assert_eq!(imported.status, StatusCode::OK, "{}", imported.body);
    let rebuilt = post(&app, REBUILD, "", "").await?;
    assert_eq!(rebuilt.status, StatusCode::OK, "{}", rebuilt.body);
    for report in [imported.json()?["reasoning"].clone(), rebuilt.json()?] {
        assert_eq!(report["consistency"]["verdict"], "inconsistent", "{report}");
        assert_eq!(report["violations"], 0, "{report}");
    }
    let ready = get(&app, READY).await?;
    assert_eq!(
        ready.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        ready.body
    );
    let ready = ready.json()?;
    assert_eq!(ready["status"], "quarantined");
    assert!(ready.get("consistency_reason").is_none());
    let info = get(&app, INFO).await?.json()?;
    assert_eq!(
        info["consistency_reason"],
        "the asserted data are inconsistent under OWL 2 QL",
    );
    check_info(&info, Expected::Inconsistent)?;
    let read = post(&app, QUERY, SPARQL, UNRELATED).await?;
    assert!(
        read.completeness
            .as_deref()
            .is_some_and(|word| word.starts_with("sound-only")),
        "{:?}",
        read.completeness
    );
    let openapi = get(&app, "/api/v1/openapi.json").await?.json()?;
    let schema = &openapi["components"]["schemas"]["ReasoningRun"]["properties"];
    assert!(schema.get("consistency").is_some(), "{schema}");
    let violations = schema["violations"]["description"]
        .as_str()
        .unwrap_or_default();
    assert!(
        violations.contains("rules") || violations.contains("rule match"),
        "{schema}"
    );
    Ok(())
}

#[tokio::test]
async fn published_omissions_group_constructs_and_explain_affected_reads() -> TestResult {
    let dir = tempfile::tempdir()?;
    let open = || {
        let state = test_state_with_store_config(
            StoreConfig {
                query_cache_bytes: 1 << 20,
                ..StoreConfig::on_disk(dir.path())
                    .with_ql_consistency(nrese_store::QlConsistency::On)
            },
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Owl2Ql),
        )?;
        Ok::<_, Box<dyn std::error::Error>>(crate::support::build_app(state))
    };
    let marked = open()?;
    let write = post(&marked, DATA, TURTLE, FIXTURE).await?;
    assert_eq!(write.status, StatusCode::NO_CONTENT, "{}", write.body);
    assert_eq!(get(&marked, READY).await?.status, StatusCode::OK);
    let info = get(&marked, INFO).await?.json()?;
    check_info(&info, Expected::Undecided("omitted-positive"))?;
    let constructs = info["undecided"]["constructs"]
        .as_array()
        .ok_or("missing construct groups")?;
    assert_eq!(constructs.len(), 2, "{info}");
    for (kind, term) in [
        ("left-existential", "urn:ex:takesCourse"),
        ("outside-profile", "urn:ex:subOrganizationOf"),
    ] {
        let construct = constructs
            .iter()
            .find(|entry| entry["kind"] == kind)
            .ok_or_else(|| format!("missing {kind}: {info}"))?;
        assert_eq!(construct["terms"], json!([term]), "{construct}");
        assert_eq!(construct["decided_by"], "owl2-dl", "{construct}");
    }
    let query = post(&marked, QUERY, SPARQL, STUDENTS).await?;
    let header = query.completeness.as_deref().unwrap_or_default();
    assert!(
        header.starts_with("sound-only;")
            && header.contains("ql:")
            && header.contains("consistency:"),
        "{header}"
    );
    assert!(header.contains("(owl2-dl decides this)"), "{header}");
    assert!(
        !header.contains("through anonymous individuals"),
        "{header}"
    );
    let cached = post(&marked, QUERY, SPARQL, STUDENTS).await?;
    assert_eq!(cached.body, query.body);
    assert_eq!(cached.completeness, query.completeness);
    let unrelated = post(&marked, QUERY, SPARQL, UNRELATED)
        .await?
        .completeness
        .unwrap_or_default();
    assert!(
        unrelated.starts_with("sound-only;")
            && unrelated.contains("consistency:")
            && !unrelated.contains("ql:"),
        "{unrelated}"
    );
    let negated =
        "SELECT ?s WHERE { ?s a <urn:ex:Person> FILTER NOT EXISTS { ?s a <urn:ex:Student> } }";
    let negative = post(&marked, QUERY, SPARQL, negated)
        .await?
        .completeness
        .unwrap_or_default();
    assert!(
        negative.starts_with("unsound;") && negative.contains("consistency:"),
        "{negative}"
    );
    let explain = post(&marked, EXPLAIN, SPARQL, STUDENTS).await?.json()?;
    let reasons = explain["completeness"]["reasons"]
        .as_array()
        .ok_or("missing reasons")?;
    assert!(
        reasons.iter().any(|reason| reason["source"] == "ql"
            && reason["text"]
                .as_str()
                .is_some_and(|note| note.ends_with("(owl2-dl decides this)"))),
        "{explain}"
    );
    let imported = post(&marked, IMPORT, TURTLE, FIXTURE).await?;
    assert_eq!(imported.status, StatusCode::OK, "{}", imported.body);
    assert_eq!(
        get(&marked, INFO).await?.json()?["undecided"],
        info["undecided"]
    );
    let rebuilt = post(&marked, REBUILD, "", "").await?;
    assert_eq!(rebuilt.status, StatusCode::OK, "{}", rebuilt.body);
    assert_eq!(
        get(&marked, INFO).await?.json()?["undecided"],
        info["undecided"]
    );
    drop(marked);
    let reopened = open()?;
    assert_eq!(
        get(&reopened, INFO).await?.json()?["undecided"],
        info["undecided"]
    );
    assert_eq!(
        post(&reopened, QUERY, SPARQL, STUDENTS).await?.completeness,
        query.completeness
    );
    Ok(())
}

#[tokio::test]
async fn user_rule_rejection_has_its_own_attribution() -> TestResult {
    let app = with_user_rule("Consistency: require\n  x <rdf:type> <urn:example:A>\n  ---")?;
    let update = user_rule_input();
    let reply = post(&app, DATA, TURTLE, &update).await?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(
        reply.json()?["type"],
        "https://nrese.dev/problems/rule-reject"
    );
    let imported = post(&app, IMPORT, TURTLE, &update).await?;
    assert_eq!(imported.status, StatusCode::OK, "{}", imported.body);
    let ready = get(&app, READY).await?;
    assert_eq!(
        ready.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        ready.body
    );
    assert_eq!(ready.json()?["status"], "quarantined");
    check_info(
        &get(&app, INFO).await?.json()?,
        Expected::Undecided("custom-rules"),
    )
}

#[tokio::test]
async fn a_derivation_rule_leaves_the_owl_verdict_undecided() -> TestResult {
    let app = with_user_rule(
        "Id: derive\n  x <rdf:type> <urn:example:A>\n  ---\n  x <rdf:type> <urn:example:B>",
    )?;
    let reply = post(&app, DATA, TURTLE, &user_rule_input()).await?;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let query = post(
        &app,
        QUERY,
        SPARQL,
        "ASK { <urn:example:a> a <urn:example:B> }",
    )
    .await?;
    assert_eq!(query.json()?["boolean"], true, "{}", query.body);
    check_info(
        &get(&app, INFO).await?.json()?,
        Expected::Undecided("custom-rules"),
    )
}

fn with_user_rule(rule: &str) -> TestResult<axum::Router> {
    use std::sync::Arc;

    let text = format!(
        "Prefices {{ rdf : http://www.w3.org/1999/02/22-rdf-syntax-ns# }}\nRules {{\n{rule}\n}}"
    );
    let user = nrese_reasoner::UserRules::pie("user.pie", text)?;
    let reasoner =
        ReasonerConfig::for_mode(ReasoningMode::Owl2Ql).with_rules(Some(Arc::new(user)))?;
    test_app_with_store_config(
        StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On),
        PolicyConfig::default(),
        reasoner,
    )
}

fn user_rule_input() -> String {
    format!("{PREFIXES}:A a owl:Class . :B a owl:Class . :a a owl:NamedIndividual, :A .")
}
