use std::time::Duration;

/// Defaults for `ai.*`, shared with `config::settings`.
pub const DEFAULT_ENABLED: bool = false;
pub const DEFAULT_MODEL: &str = "gemini-2.5-flash";
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
pub const DEFAULT_MAX_SUGGESTIONS: usize = 4;
pub const DEFAULT_GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com";
pub const DEFAULT_OPENROUTER_API_BASE: &str = "https://openrouter.ai/api/v1";

/// The system prompt of suggestion requests unless `ai.system_prompt` sets one.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You generate concise SPARQL query ideas for an RDF and OWL knowledge graph. Return strict JSON only. Prefer safe read queries. Use prefixes only when you can justify them from the prompt or context. If uncertain, use full IRIs.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConfig {
    pub enabled: bool,
    pub provider: AiProviderConfig,
    pub model: String,
    pub request_timeout: Duration,
    pub max_suggestions: usize,
    pub system_prompt: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_ENABLED,
            provider: AiProviderConfig::Disabled,
            model: DEFAULT_MODEL.to_owned(),
            request_timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            max_suggestions: DEFAULT_MAX_SUGGESTIONS,
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiProviderConfig {
    Disabled,
    Gemini(GeminiConfig),
    OpenRouter(OpenRouterConfig),
}

impl AiProviderConfig {
    pub fn provider_name(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Gemini(_) => "gemini",
            Self::OpenRouter(_) => "openrouter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiConfig {
    pub api_key: String,
    pub api_base: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRouterConfig {
    pub api_key: String,
    pub api_base: String,
    pub site_url: Option<String>,
    pub app_name: Option<String>,
}
