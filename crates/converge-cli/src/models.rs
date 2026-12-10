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
            return (format!("missing {var}"), false);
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
        let mut tasks = tokio::task::JoinSet::new();
        for (idx, view) in views.iter_mut().enumerate() {
            if let Some(model) = config.models.iter().find(|m| m.id == view.id).cloned() {
                if !model.enabled {
                    view.health = Some("disabled".to_string());
                    continue;
                }
                let connect_timeout = config.budget.connect_timeout_seconds;
                tasks.spawn(async move {
                    let (status, ok) = probe_model(&model, connect_timeout).await;
                    (idx, status, ok)
                });
            }
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((idx, status, ok)) => {
                    if !ok {
                        all_healthy = false;
                    }
                    views[idx].health = Some(status);
                }
                Err(err) => {
                    all_healthy = false;
                    tracing::warn!("model probe task panicked: {err}");
                }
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

#[must_use]
pub fn format_table(report: &ModelsReport, show_health: bool) -> String {
    struct RowCells<'a> {
        id: &'a str,
        status: &'static str,
        provider: &'a str,
        family: &'a str,
        context: String,
        key: String,
        model: &'a str,
        health: &'a str,
        endpoint: &'a str,
    }

    let rows: Vec<RowCells<'_>> = report
        .models
        .iter()
        .map(|model| {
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
            RowCells {
                id: &model.id,
                status,
                provider: &model.provider,
                family: &model.family,
                context,
                key,
                model: &model.model,
                health: model.health.as_deref().unwrap_or("-"),
                endpoint: &model.endpoint,
            }
        })
        .collect();

    let max_w = |header: &str, f: fn(&RowCells<'_>) -> usize| -> usize {
        rows.iter().map(f).fold(header.len(), usize::max)
    };
    let id_w = max_w("ID", |r| r.id.len());
    let status_w = max_w("STATUS", |r| r.status.len());
    let prov_w = max_w("PROVIDER", |r| r.provider.len());
    let fam_w = max_w("FAMILY", |r| r.family.len());
    let ctx_w = max_w("CONTEXT", |r| r.context.len());
    let key_w = max_w("KEY", |r| r.key.len());
    let model_w = max_w("MODEL", |r| r.model.len());
    let health_w = max_w("HEALTH", |r| r.health.len());

    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(format!(
        "models: {} ({} shown, max_output_tokens={})",
        report.config_path,
        report.models.len(),
        report.max_output_tokens
    ));
    if show_health {
        lines.push(format!(
            "  {:<id_w$}  {:<status_w$}  {:<prov_w$}  {:<fam_w$}  {:<ctx_w$}  {:<key_w$}  {:<model_w$}  {:<health_w$}  ENDPOINT",
            "ID", "STATUS", "PROVIDER", "FAMILY", "CONTEXT", "KEY", "MODEL", "HEALTH"
        ));
    } else {
        lines.push(format!(
            "  {:<id_w$}  {:<status_w$}  {:<prov_w$}  {:<fam_w$}  {:<ctx_w$}  {:<key_w$}  {:<model_w$}  ENDPOINT",
            "ID", "STATUS", "PROVIDER", "FAMILY", "CONTEXT", "KEY", "MODEL"
        ));
    }
    for row in &rows {
        if show_health {
            lines.push(format!(
                "  {:<id_w$}  {:<status_w$}  {:<prov_w$}  {:<fam_w$}  {:<ctx_w$}  {:<key_w$}  {:<model_w$}  {:<health_w$}  {}",
                row.id,
                row.status,
                row.provider,
                row.family,
                row.context,
                row.key,
                row.model,
                row.health,
                row.endpoint
            ));
        } else {
            lines.push(format!(
                "  {:<id_w$}  {:<status_w$}  {:<prov_w$}  {:<fam_w$}  {:<ctx_w$}  {:<key_w$}  {:<model_w$}  {}",
                row.id,
                row.status,
                row.provider,
                row.family,
                row.context,
                row.key,
                row.model,
                row.endpoint
            ));
        }
    }
    lines.join("\n")
}

fn render(report: &ModelsReport, as_json: bool, show_health: bool) -> Result<(), ConvergeError> {
    if as_json {
        let json = serde_json::to_string_pretty(report)
            .map_err(|err| ConvergeError::Storage(format!("cannot format models report: {err}")))?;
        println!("{json}");
        return Ok(());
    }
    println!("{}", format_table(report, show_health));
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

    #[test]
    fn format_table_dynamically_aligns_columns_with_long_keys() {
        let cfg = sample_config(512);
        let report = ModelsReport {
            config_path: "converge.toml".to_string(),
            max_output_tokens: cfg.budget.max_output_tokens,
            models: build_views(&cfg, false),
        };
        let table = format_table(&report, false);
        let lines: Vec<&str> = table.lines().skip(1).collect();
        assert_eq!(lines.len(), 5);
        // Header and all rows align their ENDPOINT column cleanly at the exact same offset.
        let endpoint_col = lines[0].find("ENDPOINT").expect("ENDPOINT header");
        for row in &lines[1..] {
            assert!(
                row.len() > endpoint_col && &row[endpoint_col - 2..endpoint_col] == "  ",
                "misaligned row at col {endpoint_col}: {row}"
            );
            assert!(
                row[endpoint_col..].starts_with("http"),
                "expected endpoint at col {endpoint_col}: {row}"
            );
        }
    }

    #[tokio::test]
    async fn probe_model_marks_missing_key_unhealthy_and_skips_disabled() {
        let cfg = sample_config(512);
        let (msg_missing, ok_missing) = probe_model(&cfg.models[1], 2).await;
        assert!(!ok_missing);
        assert!(msg_missing.contains("missing CONVERGE_TEST_MODELS_MISSING_KEY"));

        let (msg_disabled, ok_disabled) = probe_model(&cfg.models[3], 2).await;
        assert!(ok_disabled);
        assert_eq!(msg_disabled, "disabled");
    }
}
