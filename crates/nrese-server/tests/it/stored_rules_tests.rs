//! A server that upgrades with rules an earlier version accepted: a GraphDB ruleset that names
//! `"x"^^rdf:langString`, which no program set anew may (RDF 1.2 Concepts §3.3).

use super::language_string_commands_tests::{assert_by_id, iri, log_format, untagged};
use super::upgrade_tests::{Server, configure};

const LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
const TOKEN: &str = "http://www.w3.org/2001/XMLSchema#token";

/// One rule, `flagged`, whose premise names a literal of two lines of `datatype`.
fn ruleset(datatype: &str) -> String {
    format!(
        "Prefices\n{{\n  e : http://e/\n}}\nRules\n{{\nId: flagged\n  s <e:p> \"x\\ny\"^^<{datatype}>\n  \
         ---\n  s <e:is> s\n}}\n"
    )
}

/// Spec: the API refuses such rules, with the rule and the literal (another datatype is
/// taken), for a repository that names a mode and for one that names none. A server that
/// reasons, whose stored repositories and whose configured rules file hold them, starts,
/// serves all its repositories, and warns once of each, naming the rule and the literal on one
/// line. The rules run alone where the repository names no mode (docs/ops/http-api.md, "A
/// repository's own rules"). A change of another setting, the mode taken away included, gives
/// no further warning.
#[tokio::test]
async fn a_server_starts_with_the_rules_it_has_and_takes_no_new_ones()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let config = configure(dir.path(), &data)?;
    let repository = |id: &str| format!("/api/v1/repositories/{id}");
    let stored = [("named", Some("custom")), ("modeless", None)];
    {
        let server = Server::start(&config).await?;
        for (id, mode) in stored {
            let put = |datatype: &str| {
                let rules = serde_json::json!({
                    "name": format!("{id}.pie"), "format": "pie", "text": ruleset(datatype)
                });
                serde_json::json!({ "reasoning": mode, "rules": rules }).to_string()
            };
            let refused = server
                .send(reqwest::Method::PUT, &repository(id), &put(LANG_STRING))
                .await
                .expect_err("a new ruleset with the literal")
                .to_string();
            assert!(
                refused.contains("400")
                    && refused.contains("flagged")
                    && refused.contains(LANG_STRING),
                "{id}: {refused}"
            );
            server
                .send(reqwest::Method::PUT, &repository(id), &put(TOKEN))
                .await?;
        }
    }
    // As an earlier version left them: the settings files and the configured rules file.
    for (id, _) in stored {
        let settings = data.join("repositories").join(id).join("repository.json");
        let text = std::fs::read_to_string(&settings)?;
        assert!(text.contains(TOKEN), "{text}");
        std::fs::write(&settings, text.replace(TOKEN, LANG_STRING))?;
    }
    let rules = dir.path().join("server.pie");
    std::fs::write(&rules, ruleset(LANG_STRING))?;
    let text = std::fs::read_to_string(&config)?;
    let ours = "[reasoner]\nmode = \"owl2-rl\"\n";
    assert!(text.contains(ours), "{text}");
    let theirs = format!(
        "{ours}rules = \"{}\"\n",
        rules.display().to_string().replace('\\', "/")
    );
    std::fs::write(&config, text.replace(ours, &theirs))?;

    let server = Server::start(&config).await?;
    for change in [r#"{"title": "A title"}"#, r#"{"reasoning": null}"#] {
        for (id, _) in stored {
            let changed = server
                .send(reqwest::Method::PATCH, &repository(id), change)
                .await?;
            let changed: serde_json::Value = serde_json::from_str(&changed)?;
            assert_eq!(changed["reasoning"], "custom", "{id}, {change}: {changed}");
        }
    }
    for id in ["nrese", "named", "modeless"] {
        server.query(id, "SELECT ?s WHERE { ?s ?p ?o }").await?;
    }
    let output = server.output();
    let warnings: Vec<&str> = (output.lines())
        .filter(|line| line.contains("WARN") && line.contains(LANG_STRING))
        .collect();
    let rules = [
        "server.pie#flagged",
        "named.pie#flagged",
        "modeless.pie#flagged",
    ];
    for rule in rules {
        let of_rule = |line: &&&str| line.contains(rule) && line.contains(r#""x\ny""#);
        assert_eq!(
            warnings.iter().filter(of_rule).count(),
            1,
            "{rule}:\n{output}"
        );
    }
    assert_eq!(warnings.len(), rules.len(), "{output}");
    Ok(())
}

/// Spec: a server whose configured rules name such a literal converts neither the default repository
/// nor one that names no reasoning of its own, whose rules are the server's. Both keep their values,
/// their rules match them, and the log says at each start that they stay and why. A repository with
/// reasoning of its own is converted. `query` leaves the store as the server does.
#[tokio::test(flavor = "multi_thread")]
async fn a_store_is_converted_unless_the_rules_in_effect_name_an_old_literal()
-> Result<(), Box<dyn std::error::Error>> {
    use nrese_engine::{Engine, EngineConfig};
    use nrese_rdf::{GraphName, Literal, Quad, vocab::rdf};
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let of = |id: &str| data.join("repositories").join(id);
    let stores = [data.clone(), of("follows"), of("own")];
    for store in &stores {
        std::fs::create_dir_all(store)?;
        let engine = Engine::open(store, EngineConfig::default())?;
        let mut tx = engine.transaction();
        for (subject, value) in [
            ("a", untagged("x", rdf::LANG_STRING)),
            ("b", Literal::new_simple_literal("x")),
        ] {
            let quad = Quad::new(iri(subject), iri("p"), value, GraphName::DefaultGraph);
            assert!(assert_by_id(&mut tx, &quad));
        }
        tx.commit()?;
    }
    std::fs::write(
        of("own").join("repository.json"),
        r#"{"reasoning": "rdfs"}"#,
    )?;
    let rules = dir.path().join("server.pie");
    let text = format!(
        "Rules\n{{\nId: premise\n  s <urn:p> \"x\"^^<{LANG_STRING}>\n  ---\n  s <urn:is> s\n\n\
         Id: constraint\n  s <urn:p> o [Constraint o != \"x\"^^<{LANG_STRING}>]\n  ---\n  \
         s <urn:not> s\n}}\n"
    );
    std::fs::write(&rules, text)?;
    let config = configure(dir.path(), &data)?;
    let text = std::fs::read_to_string(&config)?;
    let ours = "[reasoner]\nmode = \"owl2-rl\"\n";
    assert!(text.contains(ours), "{text}");
    let theirs = format!(
        "[reasoner]\nmode = \"custom\"\nrules = \"{}\"\n",
        rules.display().to_string().replace('\\', "/")
    );
    std::fs::write(&config, text.replace(ours, &theirs))?;
    let expected = ["NRESEWL6", "NRESEWL6", "NRESEWL7"];
    let formats = || stores.iter().map(|store| log_format(store));

    let who = "SELECT ?s WHERE { ?s <urn:is> ?s FILTER NOT EXISTS { ?s <urn:not> ?s } }";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .current_dir(dir.path())
        .env("NO_COLOR", "1")
        .env("NRESE_STORE_MODE", "on-disk")
        .env("NRESE_DATA_DIR", &data)
        .env("NRESE_REASONING_MODE", "custom")
        .env("NRESE_REASONING_RULES", &rules)
        .args(["query", "--format", "tsv", who])
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8(output.stdout)?, "?s\n<urn:a>\n");
    assert_eq!(log_format(&data)?, "NRESEWL6");

    for start in 0..2 {
        let server = Server::start(&config).await?;
        for id in ["nrese", "follows"] {
            let answer = server.query(id, who).await?.concat();
            assert!(
                answer.contains("urn:a") && !answer.contains("urn:b"),
                "{id}, start {start}: {answer}"
            );
        }
        let output = server.output();
        let stay: Vec<&str> = (output.lines())
            .filter(|line| line.contains("1 values of the store in") && line.contains("stay"))
            .collect();
        assert_eq!(stay.len(), 2, "start {start}: {output}");
        assert!(stay.iter().any(|line| line.contains("follows")), "{stay:?}");
        drop(server);
        let formats = formats().collect::<Result<Vec<_>, _>>()?;
        assert_eq!(formats, expected, "start {start}");
    }
    Ok(())
}
