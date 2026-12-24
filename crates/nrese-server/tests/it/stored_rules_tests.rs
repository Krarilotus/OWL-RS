//! A server that upgrades with rules an earlier version accepted: a GraphDB ruleset that names
//! `"x"^^rdf:langString`, which no program set anew may (RDF 1.2 Concepts §3.3).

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
