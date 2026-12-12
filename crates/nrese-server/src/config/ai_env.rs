use std::time::Duration;

use anyhow::Result;

use crate::ai::{AiConfig, AiProviderConfig, GeminiConfig, OpenRouterConfig};

use super::settings;
use super::source::ConfigSource;

#[derive(Clone, Copy)]
enum ProviderKind {
    Disabled,
    Gemini,
    OpenRouter,
}

pub(super) fn parse_ai_config(source: &dyn ConfigSource) -> Result<AiConfig> {
    let enabled = settings::AI_ENABLED.read_bool(source)?;
    let model = settings::AI_MODEL.read_text(source);
    let request_timeout = Duration::from_millis(settings::AI_TIMEOUT_MS.read_u64(source)?);
    let max_suggestions = settings::AI_MAX_SUGGESTIONS.read_usize(source)?;
    let system_prompt = settings::AI_SYSTEM_PROMPT.read_text(source);

    let provider = match settings::AI_PROVIDER.read_choice(
        source,
        &[
            ProviderKind::Disabled,
            ProviderKind::Gemini,
            ProviderKind::OpenRouter,
        ],
    )? {
        ProviderKind::Disabled => AiProviderConfig::Disabled,
        ProviderKind::Gemini => {
            let api_key = settings::AI_GOOGLE_API_KEY
                .raw(source)
                .ok_or_else(|| anyhow::anyhow!("missing Gemini API key"))?;
            let api_base = settings::AI_GOOGLE_API_BASE.read_text(source);
            AiProviderConfig::Gemini(GeminiConfig { api_key, api_base })
        }
        ProviderKind::OpenRouter => {
            let api_key = settings::AI_OPENROUTER_API_KEY
                .raw(source)
                .ok_or_else(|| anyhow::anyhow!("missing OpenRouter API key"))?;
            let api_base = settings::AI_OPENROUTER_API_BASE.read_text(source);
            AiProviderConfig::OpenRouter(OpenRouterConfig {
                api_key,
                api_base,
                site_url: settings::AI_OPENROUTER_SITE_URL.raw(source),
                app_name: settings::AI_OPENROUTER_APP_NAME.raw(source),
            })
        }
    };

    Ok(AiConfig {
        enabled,
        provider: if enabled {
            provider
        } else {
            AiProviderConfig::Disabled
        },
        model,
        request_timeout,
        max_suggestions,
        system_prompt,
    })
}

#[cfg(test)]
mod tests {
    use crate::config::source::KeyValueSource;

    use super::*;

    #[test]
    fn parses_disabled_ai_config_by_default() {
        let source = KeyValueSource::default();

        let config = parse_ai_config(&source).expect("ai config");

        assert!(!config.enabled);
        assert!(matches!(config.provider, AiProviderConfig::Disabled));
    }

    #[test]
    fn parses_gemini_config_with_google_api_key_fallback() {
        let mut source = KeyValueSource::default();
        source.insert(settings::AI_ENABLED.env, "true");
        source.insert(settings::AI_PROVIDER.env, "gemini");
        source.insert("GOOGLE_API_KEY", "local-key");

        let config = parse_ai_config(&source).expect("ai config");

        match config.provider {
            AiProviderConfig::Gemini(provider) => assert_eq!(provider.api_key, "local-key"),
            other => panic!("expected gemini provider, got {other:?}"),
        }
    }
}
