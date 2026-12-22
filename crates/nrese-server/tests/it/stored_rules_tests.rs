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
/// taken); a server whose stored repository and whose configured rules file hold them starts,
/// serves both repositories, and warns once of each, naming the rule and the literal on one
/// line. Another setting's change gives no further warning.
#[tokio::test]
async fn a_server_starts_with_the_rules_it_has_and_takes_no_new_ones()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let config = configure(dir.path(), &data)?;
    let repository = "/api/v1/repositories/named";
    {
        let server = Server::start(&config).await?;
        let put = |datatype: &str| {
            let rules = serde_json::json!({
                "name": "named.pie", "format": "pie", "text": ruleset(datatype)
            });
            serde_json::json!({ "reasoning": "custom", "rules": rules }).to_string()
        };
        let refused = server
            .send(reqwest::Method::PUT, repository, &put(LANG_STRING))
            .await
            .expect_err("a new ruleset with the literal")
            .to_string();
        assert!(
            refused.contains("400") && refused.contains("flagged") && refused.contains(LANG_STRING),
            "{refused}"
        );
        server
            .send(reqwest::Method::PUT, repository, &put(TOKEN))
            .await?;
    }
    // As an earlier version left them: the settings file and the configured rules file.
    let settings = data.join("repositories/named/repository.json");
    let text = std::fs::read_to_string(&settings)?;
    assert!(text.contains(TOKEN), "{text}");
    std::fs::write(&settings, text.replace(TOKEN, LANG_STRING))?;
    let rules = dir.path().join("server.pie");
    std::fs::write(&rules, ruleset(LANG_STRING))?;
    let text = std::fs::read_to_string(&config)?;
    let ours = "[reasoner]\nmode = \"owl2-rl\"\n";
    assert!(text.contains(ours), "{text}");
    let theirs = format!(
        "[reasoner]\nmode = \"custom\"\nrules = \"{}\"\n",
        rules.display().to_string().replace('\\', "/")
    );
    std::fs::write(&config, text.replace(ours, &theirs))?;

    let server = Server::start(&config).await?;
    server
        .send(
            reqwest::Method::PATCH,
            repository,
            r#"{"title": "A title"}"#,
        )
        .await?;
    for id in ["nrese", "named"] {
        server.query(id, "SELECT ?s WHERE { ?s ?p ?o }").await?;
    }
    let output = server.output();
    let warnings: Vec<&str> = (output.lines())
        .filter(|line| line.contains("WARN") && line.contains(LANG_STRING))
        .collect();
    for rule in ["server.pie#flagged", "named.pie#flagged"] {
        let of_rule = |line: &&&str| line.contains(rule) && line.contains(r#""x\ny""#);
        assert_eq!(
            warnings.iter().filter(of_rule).count(),
            1,
            "{rule}:\n{output}"
        );
    }
    assert_eq!(warnings.len(), 2, "{output}");
    Ok(())
}
