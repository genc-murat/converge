//! Model configuration, provider health and capabilities (DESIGN §7.3, §7.8).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderType {
    #[serde(rename = "openai-compatible", alias = "open_ai_compatible")]
    OpenAiCompatible,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "gemini", alias = "google-gemini")]
    Gemini,
    #[serde(rename = "ollama", alias = "ollama_native")]
    OllamaNative,
    #[serde(rename = "huggingface")]
    HuggingFace,
}

/// A single model in the portfolio. `id` is the portfolio identity, `model_name`
/// is the upstream name (§8.1 naming rule: `id → model_name → request.model`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub provider: ProviderType,
    pub endpoint: String,
    #[serde(rename = "model", alias = "model_name")]
    pub model_name: String,
    pub family: String,
    pub context_window: u32,
    pub enabled: bool,
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
    #[serde(default = "default_concurrency")]
    pub max_concurrency: usize,
    #[serde(default)]
    pub cost_per_1k_input_tokens: f64,
    #[serde(default)]
    pub cost_per_1k_output_tokens: f64,
    #[serde(default)]
    pub api_key_env: Option<String>,
}

fn default_concurrency() -> usize {
    2
}

impl ModelConfig {
    /// Falls back to `id` when `name` is empty (§7.3).
    #[must_use]
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub healthy: bool,
    pub latency_ms: Option<u64>,
    pub message: Option<String>,
}

/// Capabilities default to `false` and are marked explicitly per provider (§7.8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub streaming: bool,
    pub structured_output: bool,
    pub cancellation: bool,
    pub seed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_default_to_unsupported() {
        let caps = ProviderCapabilities::default();
        assert!(!caps.streaming);
        assert!(!caps.structured_output);
        assert!(!caps.cancellation);
        assert!(!caps.seed);
    }

    #[test]
    fn model_config_reads_toml_keys_and_defaults() {
        let parsed: ModelConfig = toml::from_str(
            r#"
id = "qwen"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8000/v1"
model = "Qwen2.5-3B"
family = "qwen"
context_window = 32768
enabled = true
"#,
        )
        .unwrap();

        assert_eq!(parsed.name, "");
        assert_eq!(parsed.display_name(), "qwen");
        assert_eq!(parsed.model_name, "Qwen2.5-3B");
        assert_eq!(parsed.max_concurrency, 2);
        assert_eq!(parsed.capabilities, ProviderCapabilities::default());
        assert!(parsed.api_key_env.is_none());
        assert_eq!(parsed.provider, ProviderType::OpenAiCompatible);
    }

    #[test]
    fn unknown_field_is_rejected() {
        let err = toml::from_str::<ModelConfig>(
            r#"
id = "qwen"
provider = "ollama"
endpoint = "http://127.0.0.1:11434"
model = "qwen2.5:3b"
family = "qwen"
context_window = 32768
enabled = true
surprise = 1
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("surprise"), "{err}");
    }

    #[test]
    fn native_anthropic_and_gemini_providers_parse() {
        let anthropic: ModelConfig = toml::from_str(
            r#"
id = "claude"
provider = "anthropic"
endpoint = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-5"
family = "anthropic"
context_window = 200000
enabled = true
"#,
        )
        .unwrap();
        assert_eq!(anthropic.provider, ProviderType::Anthropic);

        for raw in ["gemini", "google-gemini"] {
            let parsed: ModelConfig = toml::from_str(&format!(
                r#"
id = "gem"
provider = "{raw}"
endpoint = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-flash"
family = "gemini"
context_window = 1000000
enabled = true
"#
            ))
            .unwrap();
            assert_eq!(parsed.provider, ProviderType::Gemini);
        }
    }
}
