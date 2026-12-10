//! `converge models`: inspect configured portfolio models, API key env readiness,
//! `context_window` margins, and optional live `/models` endpoint health.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use clap::Args;
use converge_core::Config;
use converge_core::models::{ConvergeError, ExitCode as ConvergeExit, ModelConfig, ProviderType};
use converge_providers::{HttpTimeouts, ModelProvider, PortfolioProvider};
use serde::Serialize;

#[derive(Debug, Args)]
pub struct ModelsArgs {
    /// Emit model inventory as JSON instead of an aligned table.
    #[arg(long)]
    pub json: bool,
    /// Show only models with `enabled = true`.
    #[arg(long)]
    pub enabled_only: bool,
    /// Probe enabled model endpoints with `/models` health checks.
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelView {
    pub id: String,
    pub enabled: bool,
    pub provider: String,
    pub family: String,
    pub model: String,
    pub endpoint: String,
    pub context_window: u32,
    pub max_concurrency: usize,
    pub api_key_env: Option<String>,
    pub api_key_set: Option<bool>,
    pub exceeds_context_window: bool,
    pub cost_per_1k_input_tokens: f64,
    pub cost_per_1k_output_tokens: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelsReport {
    pub config_path: String,
    pub max_output_tokens: u32,
    pub models: Vec<ModelView>,
}

fn provider_label(provider: ProviderType) -> &'static str {
    match provider {
        ProviderType::OpenAiCompatible => "openai-compatible",
        ProviderType::Anthropic => "anthropic",
        ProviderType::Gemini => "gemini",
        ProviderType::OllamaNative => "ollama",
        ProviderType::HuggingFace => "huggingface",
    }
}

fn env_is_set(var: &str) -> bool {
    std::env::var(var)
        .map(|val| !val.trim().is_empty())
        .unwrap_or(false)
}

#[must_use]
pub fn build_views(config: &Config, enabled_only: bool) -> Vec<ModelView> {
    config
        .models
        .iter()
        .filter(|model| !enabled_only || model.enabled)
        .map(|model| {
            let api_key_set = model.api_key_env.as_deref().map(env_is_set);
            ModelView {
                id: model.id.clone(),
                enabled: model.enabled,
                provider: provider_label(model.provider).to_string(),
                family: model.family.clone(),
                model: model.model_name.clone(),
                endpoint: model.endpoint.clone(),
                context_window: model.context_window,
                max_concurrency: model.max_concurrency,
                api_key_env: model.api_key_env.clone(),
                api_key_set,
                exceeds_context_window: model.enabled
                    && model.context_window < config.budget.max_output_tokens,
                cost_per_1k_input_tokens: model.cost_per_1k_input_tokens,
                cost_per_1k_output_tokens: model.cost_per_1k_output_tokens,
                health: None,
            }
        })
        .collect()
}

async fn probe_model(model: &ModelConfig, connect_timeout_seconds: u64) -> (String, bool) {
    if !model.enabled {
        return ("disabled".to_string(), true);
    }
    if let Some(var) = model.api_key_env.as_deref() {
        if !env_is_set(var) {
            return (format!("skipped: missing {var}"), true);
        }
    }
    let timeouts = HttpTimeouts {
        connect: Duration::from_secs(connect_timeout_seconds),
        request: Some(Duration::from_secs(10)),
    };
    let provider =
        match PortfolioProvider::from_models_with_timeouts(std::slice::from_ref(model), timeouts) {
            Ok(provider) => provider,
            Err(err) => return (format!("error: {err}"), false),
        };
    match provider.health_check().await {
        Ok(health) if health.healthy => {
            (format!("ok ({} ms)", health.latency_ms.unwrap_or(0)), true)
        }
        Ok(health) => (
            format!(
                "unhealthy: {}",
                health.message.unwrap_or_else(|| "no detail".to_string())
            ),
            false,
        ),
        Err(err) => (format!("error: {err}"), false),
    }
}

pub async fn run(config_path: &Path, args: ModelsArgs) -> Result<ExitCode, ConvergeError> {
    let config = Config::from_file(config_path)?;
    let mut views = build_views(&config, args.enabled_only);
    let mut all_healthy = true;
    if args.check {
        for view in &mut views {
            if let Some(model) = config.models.iter().find(|m| m.id == view.id) {
                let (status, ok) = probe_model(model, config.budget.connect_timeout_seconds).await;
                if !ok {
                    all_healthy = false;
                }
                view.health = Some(status);
            }
        }
    }

    let report = ModelsReport {
        config_path: config_path.display().to_string(),
        max_output_tokens: config.budget.max_output_tokens,
        models: views,
    };
    render(&report, args.json, args.check)?;
    if all_healthy {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(ConvergeExit::General.as_i32() as u8))
    }
}

fn render(report: &ModelsReport, as_json: bool, show_health: bool) -> Result<(), ConvergeError> {
    if as_json {
        let json = serde_json::to_string_pretty(report)
            .map_err(|err| ConvergeError::Storage(format!("cannot format models report: {err}")))?;
        println!("{json}");
        return Ok(());
    }
    println!(
        "models: {} ({} shown, max_output_tokens={})",
        report.config_path,
        report.models.len(),
        report.max_output_tokens
    );
    if show_health {
        println!(
            "  {:<12} {:<8} {:<17} {:<10} {:<18} {:<18} {:<24} {:<18} ENDPOINT",
            "ID", "STATUS", "PROVIDER", "FAMILY", "CONTEXT", "KEY", "MODEL", "HEALTH"
        );
    } else {
        println!(
            "  {:<12} {:<8} {:<17} {:<10} {:<18} {:<18} {:<24} ENDPOINT",
            "ID", "STATUS", "PROVIDER", "FAMILY", "CONTEXT", "KEY", "MODEL"
        );
    }
    for model in &report.models {
        let status = if model.enabled { "enabled" } else { "disabled" };
        let context = if model.exceeds_context_window {
            format!("{} [clamped]", model.context_window)
        } else {
            model.context_window.to_string()
        };
        let key = match (&model.api_key_env, model.api_key_set) {
            (Some(var), Some(true)) => format!("{var} (set)"),
            (Some(var), _) => format!("{var} (missing)"),
            (None, _) => "-".to_string(),
        };
        if show_health {
            let health = model.health.as_deref().unwrap_or("-");
            println!(
                "  {:<12} {:<8} {:<17} {:<10} {:<18} {:<18} {:<24} {:<18} {}",
                model.id,
                status,
                model.provider,
                model.family,
                context,
                key,
                model.model,
                health,
                model.endpoint
            );
        } else {
            println!(
                "  {:<12} {:<8} {:<17} {:<10} {:<18} {:<18} {:<24} {}",
                model.id,
                status,
                model.provider,
                model.family,
                context,
                key,
                model.model,
                model.endpoint
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config(phi_window: u32) -> Config {
        let toml = format!(
            r#"[general]
default_strategy = "adaptive"
default_consensus = "hybrid"
seed = 42
temperature = 0.2

[security]
allow_public_endpoints = true

[[models]]
id = "qwen"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8000/v1"
model = "qwen2.5:7b"
family = "qwen"
context_window = 32768
enabled = true

[[models]]
id = "claude"
provider = "anthropic"
endpoint = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-5"
family = "anthropic"
context_window = 200000
enabled = true
api_key_env = "CONVERGE_TEST_MODELS_MISSING_KEY"

[[models]]
id = "phi"
provider = "gemini"
endpoint = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-flash"
family = "gemini"
context_window = {phi_window}
enabled = true

[[models]]
id = "off"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8003/v1"
model = "disabled-model"
family = "off"
context_window = 128
enabled = false
"#
        );
        Config::parse(&toml).expect("valid config")
    }

    #[test]
    fn build_views_filters_enabled_and_flags_clamped_context_windows() {
        let cfg = sample_config(512);
        let all = build_views(&cfg, false);
        assert_eq!(all.len(), 4);
        assert!(!all[0].exceeds_context_window);
        assert_eq!(
            all[1].api_key_env.as_deref(),
            Some("CONVERGE_TEST_MODELS_MISSING_KEY")
        );
        assert_eq!(all[1].api_key_set, Some(false));
        assert!(all[2].exceeds_context_window);
        assert!(
            !all[3].exceeds_context_window,
            "disabled models are not flagged"
        );

        let enabled = build_views(&cfg, true);
        assert_eq!(enabled.len(), 3);
        assert!(enabled.iter().all(|m| m.enabled));
    }
}
