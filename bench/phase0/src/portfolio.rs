//! Real portfolio file for `--provider openai-compatible` (DESIGN §7.3, §15.1.13).
//!
//! The mock flow builds its own portfolio; a measurement reads the endpoints and
//! the judge from a file, because none of it may be inferred:
//!
//! ```toml
//! # Arm A ranks by these (§15.1.2); every enabled model needs one.
//! [generation_quality]
//! qwen = 0.90
//! gemma = 0.85
//!
//! # One model outside the portfolio (§15.1.13); `id` is what
//! # phase0.gate.toml names as blind_judge_model.
//! [judge]
//! id = "judge-32b"
//! provider = "openai-compatible"
//! endpoint = "http://127.0.0.1:8001/v1"
//! model = "Qwen2.5-32B"
//! family = "qwen"
//! context_window = 32768
//! enabled = true
//!
//! # Exactly the `ModelConfig` keys (§7.3, `deny_unknown_fields`).
//! [[models]]
//! id = "qwen"
//! provider = "openai-compatible"
//! endpoint = "http://127.0.0.1:8000/v1"
//! model = "Qwen2.5-3B"
//! family = "qwen"
//! context_window = 32768
//! enabled = true
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use converge_models::ModelConfig;
use serde::Deserialize;

use crate::arms::{Portfolio, PortfolioModel};

/// The portfolio plus the judge that labels it.
#[derive(Debug)]
pub struct RealPortfolio {
    pub portfolio: Portfolio,
    pub judge: ModelConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortfolioFile {
    models: Vec<ModelConfig>,
    #[serde(default)]
    generation_quality: BTreeMap<String, f64>,
    /// Required by serde: a real run has no stand-in judge (§15.1.13).
    judge: ModelConfig,
}

impl RealPortfolio {
    /// Reads `path`; a violation stops the run before any request is sent (§15.1.12).
    pub fn load(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let parsed: PortfolioFile =
            toml::from_str(&text).map_err(|err| format!("{}: {err}", path.display()))?;
        Self::validate(path, parsed)
    }

    fn validate(path: &Path, parsed: PortfolioFile) -> Result<Self, String> {
        let name = path.display();
        let mut models = Vec::new();
        for config in parsed.models.into_iter().filter(|model| model.enabled) {
            // Arm A's single model is the highest quality; guessing it would
            // change what the arm measures (§15.1.2).
            let Some(quality) = parsed.generation_quality.get(&config.id) else {
                return Err(format!(
                    "{name}: no generation_quality for model '{}'; arm A ranks by it (§15.1.2)",
                    config.id
                ));
            };
            if !(0.0..=1.0).contains(quality) {
                return Err(format!(
                    "{name}: generation_quality for '{}' must be in [0, 1]",
                    config.id
                ));
            }
            models.push(PortfolioModel {
                config,
                generation_quality: *quality,
            });
        }
        if models.is_empty() {
            return Err(format!("{name}: no enabled [[models]] entry"));
        }

        let judge = parsed.judge;
        if !judge.enabled {
            return Err(format!("{name}: [judge] model '{}' is disabled", judge.id));
        }
        Ok(Self {
            portfolio: Portfolio::new(models),
            judge,
        })
    }

    /// Every config the provider must know: the portfolio plus the judge.
    #[must_use]
    pub fn provider_models(&self) -> Vec<ModelConfig> {
        let mut models = self.portfolio.configs();
        models.push(self.judge.clone());
        models
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(text: &str) -> Result<RealPortfolio, String> {
        let path = std::env::temp_dir().join(format!(
            "converge-portfolio-{}-{:?}.toml",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, text).unwrap();
        let loaded = RealPortfolio::load(&path);
        let _ = std::fs::remove_file(&path);
        loaded
    }

    const MODEL: &str = r#"
[[models]]
id = "qwen"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8000/v1"
model = "Qwen2.5-3B"
family = "qwen"
context_window = 32768
enabled = true
"#;

    const JUDGE: &str = r#"
[judge]
id = "judge-32b"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8001/v1"
model = "Qwen2.5-32B"
family = "qwen"
context_window = 32768
enabled = true
"#;

    #[test]
    fn a_complete_file_becomes_a_portfolio_plus_judge() {
        let text = format!("[generation_quality]\nqwen = 0.9\n{MODEL}{JUDGE}");
        let real = file(&text).unwrap();
        assert_eq!(real.portfolio.models().len(), 1);
        assert_eq!(real.portfolio.best_generation().config.id, "qwen");
        assert_eq!(real.judge.id, "judge-32b");
        assert_eq!(real.provider_models().len(), 2);
    }

    /// Arm A has no ranking without a quality, so the file is refused.
    #[test]
    fn a_missing_quality_is_a_config_error() {
        let err = file(&format!("{MODEL}{JUDGE}")).unwrap_err();
        assert!(err.contains("generation_quality"), "{err}");
    }

    #[test]
    fn the_judge_is_required_and_must_be_enabled() {
        let text = format!("[generation_quality]\nqwen = 0.9\n{MODEL}");
        assert!(file(&text).unwrap_err().contains("judge"));

        let disabled = JUDGE.replace("enabled = true", "enabled = false");
        let text = format!("[generation_quality]\nqwen = 0.9\n{MODEL}{disabled}");
        assert!(file(&text).unwrap_err().contains("disabled"));
    }

    /// An unknown key is a typo in a config, never silently ignored (§7.3).
    #[test]
    fn unknown_keys_are_rejected() {
        let text = format!("[generation_quality]\nqwen = 0.9\n{MODEL}{JUDGE}\nquality = 0.5\n");
        assert!(file(&text).is_err());
    }
}
