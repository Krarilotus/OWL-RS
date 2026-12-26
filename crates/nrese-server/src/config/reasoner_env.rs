use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use nrese_reasoner::{ReasonerConfig, ReasoningMode, RuleFormat, UserRules};

use super::settings;
use super::source::ConfigSource;

pub(super) fn parse_reasoner_config(source: &dyn ConfigSource) -> Result<ReasonerConfig> {
    let mode = parse_reasoning_mode(settings::REASONING_MODE.raw(source).as_deref())?;
    let rules = match settings::REASONING_RULES.read_optional_trimmed(source) {
        Some(path) => Some(Arc::new(load_rules(Path::new(&path))?)),
        None => None,
    };
    ReasonerConfig::for_mode(mode)
        .with_rules(rules)
        .with_context(|| {
            format!(
                "{} and {}",
                settings::REASONING_MODE.env,
                settings::REASONING_RULES.env
            )
        })
}

/// The user's rules from `path`, checked now: a mistake stops the startup, with the
/// rule it is in. A file an earlier version accepted is taken as it was, with a warning.
fn load_rules(path: &Path) -> Result<UserRules> {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
    let format = match extension.as_deref() {
        Some("n3") => RuleFormat::N3,
        Some("pie") => RuleFormat::Pie,
        _ => bail!(
            "{}: {} is neither a Notation3 file (.n3) nor a GraphDB ruleset (.pie), the \
             rule formats NRESE reads",
            settings::REASONING_RULES.env,
            path.display()
        ),
    };
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "{}: reading {}",
            settings::REASONING_RULES.env,
            path.display()
        )
    })?;
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let (rules, refusal) = UserRules::stored(&name, &text, format)
        .with_context(|| format!("{}: in {}", settings::REASONING_RULES.env, path.display()))?;
    if let Some(refusal) = refusal {
        tracing::warn!(file = %path.display(), "the configured rules keep their meaning, but would be refused as new ones: {refusal}");
    }
    Ok(rules)
}

/// Unknown values are a startup error: silently falling back to `disabled` would turn a
/// typo into "no consistency checking at all".
fn parse_reasoning_mode(input: Option<&str>) -> Result<ReasoningMode> {
    let value = input
        .unwrap_or(settings::REASONING_MODE.default_str())
        .trim()
        .to_ascii_lowercase();
    let normalized = value.replace('_', "-");
    if let Some(mode) = ReasoningMode::from_name(&normalized) {
        return Ok(mode);
    }
    match normalized.as_str() {
        "none" | "off" => Ok(ReasoningMode::Disabled),
        "owl2rl" => Ok(ReasoningMode::Owl2Rl),
        "owl2ql" => Ok(ReasoningMode::Owl2Ql),
        "owl2dl" => Ok(ReasoningMode::Owl2Dl),
        "rulesmvp" | "rules-mvp" => bail!(
            "{}: the rules-mvp reasoner was removed; use 'owl2-rl' (OWL 2 RL, with consistency \
             checks) or 'rdfs'",
            settings::REASONING_MODE.env
        ),
        _ => Err(settings::REASONING_MODE.unsupported_choice(&value)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::source::KeyValueSource;
    use super::{parse_reasoner_config, parse_reasoning_mode, settings};

    #[test]
    fn user_rules_load_with_the_mode_they_need() {
        let dir = tempfile::tempdir().expect("temp dir");
        let rules = dir.path().join("family.n3");
        std::fs::write(
            &rules,
            "@prefix : <http://e/> . { ?x :parent ?y . ?y :parent ?z } => { ?x :grandparent ?z } .",
        )
        .expect("rules file");
        let config = |mode: &str, path: &std::path::Path| {
            let mut source = KeyValueSource::default();
            source.insert(settings::REASONING_MODE.env, mode);
            source.insert(
                settings::REASONING_RULES.env,
                path.to_string_lossy().into_owned(),
            );
            parse_reasoner_config(&source)
        };
        let custom = config("custom", &rules).expect("custom");
        assert_eq!(
            custom.materialised_program().expect("a program").name(),
            "custom:family.n3"
        );
        let added = config("owl2-rl", &rules).expect("owl2-rl with rules");
        assert_eq!(
            added.materialised_program().expect("a program").name(),
            "owl2-rl+custom:family.n3"
        );
        assert!(config("disabled", &rules).is_err());
        let wrong = dir.path().join("family.rules");
        std::fs::write(&wrong, "").expect("file");
        assert!(config("custom", &wrong).is_err());
        let broken = dir.path().join("broken.n3");
        std::fs::write(
            &broken,
            "{ ?x <http://e/p> ?y } => { ?x <http://e/q> [] } .",
        )
        .expect("file");
        let error = format!("{:#}", config("custom", &broken).unwrap_err());
        assert!(error.contains("broken.n3"), "{error}");
        let mut source = KeyValueSource::default();
        source.insert(settings::REASONING_MODE.env, "custom");
        assert!(parse_reasoner_config(&source).is_err());
    }

    #[test]
    fn reasoning_mode_rejects_unknown_values_instead_of_disabling() {
        assert!(parse_reasoning_mode(Some("owl-dl-target")).is_err());
        assert!(parse_reasoning_mode(Some("rules-mvp")).is_err());
        assert_eq!(
            parse_reasoning_mode(None).expect("default"),
            nrese_reasoner::ReasoningMode::Disabled
        );
        assert_eq!(
            parse_reasoning_mode(Some("OWL2-RL")).expect("owl2-rl"),
            nrese_reasoner::ReasoningMode::Owl2Rl
        );
        assert_eq!(
            parse_reasoning_mode(Some("rdfs")).expect("rdfs"),
            nrese_reasoner::ReasoningMode::Rdfs
        );
        for mode in nrese_reasoner::ReasoningMode::REASONING {
            assert_eq!(parse_reasoning_mode(Some(mode.as_str())).unwrap(), mode);
        }
        assert_eq!(
            parse_reasoning_mode(Some("OWL_HORST")).unwrap(),
            nrese_reasoner::ReasoningMode::OwlHorst
        );
        assert_eq!(
            parse_reasoning_mode(Some("owl2-dl")).unwrap(),
            nrese_reasoner::ReasoningMode::Owl2Dl
        );
    }
}
