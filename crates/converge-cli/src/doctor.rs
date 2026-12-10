//! `converge doctor`: pre-flight diagnostic checks for config, API keys, endpoints,
//! Docker/host validator sandbox, `command` executable, and SQLite database path.

use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use clap::Args;
use converge_core::config::SandboxMode;
use converge_core::models::{ConvergeError, ExitCode as ConvergeExit};
use converge_core::{Config, seeding};
use converge_providers::{HttpTimeouts, ModelProvider, PortfolioProvider};
use serde::Serialize;
use tokio::process::Command;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Emit diagnostic report as JSON instead of a human-readable checklist.
    #[arg(long)]
    pub json: bool,
    /// Skip live endpoint `/models` probes (verify config, API key env vars, sandbox, command, db).
    #[arg(long)]
    pub skip_network: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorStatus {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    pub name: &'static str,
    pub status: DoctorStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub config_path: String,
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
}

pub async fn run(config_path: &Path, args: DoctorArgs) -> Result<ExitCode, ConvergeError> {
    let mut checks = Vec::new();

    let config = match Config::from_file(config_path) {
        Ok(cfg) => {
            checks.push(DoctorCheck {
                name: "config",
                status: DoctorStatus::Ok,
                detail: format!(
                    "{} ({} models, {} enabled)",
                    config_path.display(),
                    cfg.models.len(),
                    cfg.enabled_models().count()
                ),
            });
            cfg
        }
        Err(err) => {
            checks.push(DoctorCheck {
                name: "config",
                status: DoctorStatus::Fail,
                detail: err.to_string(),
            });
            let report = DoctorReport {
                config_path: config_path.display().to_string(),
                ok: false,
                checks,
            };
            render(&report, args.json)?;
            return Ok(ExitCode::from(ConvergeExit::ConfigInvalid.as_i32() as u8));
        }
    };

    let (key_check, keys_ok) = check_api_keys(&config);
    checks.push(key_check);

    let endpoint_check = check_endpoints(&config, args.skip_network, keys_ok).await;
    checks.push(endpoint_check);

    checks.push(check_sandbox(&config).await);
    checks.push(check_validators(&config));
    checks.push(check_context_windows(&config));
    checks.push(check_command_validator(&config));
    checks.push(check_profile_file(&config));
    checks.push(check_database(&config));

    let has_fail = checks.iter().any(|c| c.status == DoctorStatus::Fail);
    let only_endpoints_failed = has_fail
        && checks
            .iter()
            .filter(|c| c.status == DoctorStatus::Fail)
            .all(|c| c.name == "endpoints");

    let report = DoctorReport {
        config_path: config_path.display().to_string(),
        ok: !has_fail,
        checks,
    };
    render(&report, args.json)?;

    if !has_fail {
        Ok(ExitCode::SUCCESS)
    } else if only_endpoints_failed {
        Ok(ExitCode::from(ConvergeExit::General.as_i32() as u8))
    } else {
        Ok(ExitCode::from(ConvergeExit::ConfigInvalid.as_i32() as u8))
    }
}

fn check_api_keys(config: &Config) -> (DoctorCheck, bool) {
    let mut required = 0usize;
    let mut missing = Vec::new();
    for model in config.enabled_models() {
        if let Some(var) = model.api_key_env.as_deref() {
            required += 1;
            let present = std::env::var(var)
                .map(|val| !val.trim().is_empty())
                .unwrap_or(false);
            if !present {
                missing.push(format!("{} ({var})", model.id));
            }
        }
    }
    if required == 0 {
        return (
            DoctorCheck {
                name: "api_keys",
                status: DoctorStatus::Ok,
                detail: "no api_key_env required by enabled models".to_string(),
            },
            true,
        );
    }
    if missing.is_empty() {
        (
            DoctorCheck {
                name: "api_keys",
                status: DoctorStatus::Ok,
                detail: format!("{required} environment variable(s) set"),
            },
            true,
        )
    } else {
        (
            DoctorCheck {
                name: "api_keys",
                status: DoctorStatus::Fail,
                detail: format!("missing or empty: {}", missing.join(", ")),
            },
            false,
        )
    }
}

async fn check_endpoints(config: &Config, skip_network: bool, keys_ok: bool) -> DoctorCheck {
    if skip_network {
        return DoctorCheck {
            name: "endpoints",
            status: DoctorStatus::Warn,
            detail: "skipped via --skip-network".to_string(),
        };
    }
    if !keys_ok {
        return DoctorCheck {
            name: "endpoints",
            status: DoctorStatus::Warn,
            detail: "skipped because required api_key_env variable(s) are unset".to_string(),
        };
    }
    let timeouts = HttpTimeouts {
        connect: Duration::from_secs(config.budget.connect_timeout_seconds),
        request: Some(Duration::from_secs(10)),
    };
    let provider = match PortfolioProvider::from_models_with_timeouts(&config.models, timeouts) {
        Ok(provider) => provider,
        Err(err) => {
            return DoctorCheck {
                name: "endpoints",
                status: DoctorStatus::Fail,
                detail: err.to_string(),
            };
        }
    };
    match provider.health_check().await {
        Ok(health) if health.healthy => DoctorCheck {
            name: "endpoints",
            status: DoctorStatus::Ok,
            detail: format!(
                "{} ({} ms)",
                health.message.unwrap_or_else(|| "healthy".to_string()),
                health.latency_ms.unwrap_or(0)
            ),
        },
        Ok(health) => DoctorCheck {
            name: "endpoints",
            status: DoctorStatus::Fail,
            detail: health
                .message
                .unwrap_or_else(|| "unhealthy endpoint".to_string()),
        },
        Err(err) => DoctorCheck {
            name: "endpoints",
            status: DoctorStatus::Fail,
            detail: err.to_string(),
        },
    }
}

async fn check_sandbox(config: &Config) -> DoctorCheck {
    let uses_process = config
        .validators
        .enabled
        .iter()
        .any(|name| matches!(name.as_str(), "code-compile" | "code-test" | "command"));
    if !uses_process {
        return DoctorCheck {
            name: "sandbox",
            status: DoctorStatus::Ok,
            detail: "no process-based validators enabled".to_string(),
        };
    }
    if config.validators.sandbox == SandboxMode::None {
        return DoctorCheck {
            name: "sandbox",
            status: DoctorStatus::Warn,
            detail: "sandbox = none; validators execute directly on host".to_string(),
        };
    }
    let mut cmd = Command::new("docker");
    cmd.args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            DoctorCheck {
                name: "sandbox",
                status: DoctorStatus::Ok,
                detail: if version.is_empty() {
                    "docker daemon reachable".to_string()
                } else {
                    format!("docker daemon v{version}")
                },
            }
        }
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            DoctorCheck {
                name: "sandbox",
                status: DoctorStatus::Fail,
                detail: if stderr.is_empty() {
                    format!("docker info exited {}", output.status)
                } else {
                    format!("docker info failed: {stderr}")
                },
            }
        }
        Ok(Err(err)) => DoctorCheck {
            name: "sandbox",
            status: DoctorStatus::Fail,
            detail: format!("docker executable unavailable: {err}"),
        },
        Err(_) => DoctorCheck {
            name: "sandbox",
            status: DoctorStatus::Fail,
            detail: "docker info timed out after 5s".to_string(),
        },
    }
}

fn check_command_validator(config: &Config) -> DoctorCheck {
    if !config
        .validators
        .enabled
        .iter()
        .any(|name| name == "command")
    {
        return DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Ok,
            detail: "command validator not enabled".to_string(),
        };
    }
    let Some((program, _)) = config.validators.command.split_first() else {
        return DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Fail,
            detail: "`command` enabled but [validators].command is empty".to_string(),
        };
    };
    if program.trim().is_empty() {
        return DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Fail,
            detail: "[validators].command[0] is empty".to_string(),
        };
    }
    if config.validators.sandbox == SandboxMode::Container {
        return DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Ok,
            detail: format!(
                "configured (`{}` in container image `{}`)",
                program,
                config
                    .validators
                    .command_image
                    .as_deref()
                    .unwrap_or("default rust sandbox")
            ),
        };
    }
    if executable_exists(program) {
        DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Ok,
            detail: format!("host executable `{program}` found"),
        }
    } else {
        DoctorCheck {
            name: "command_validator",
            status: DoctorStatus::Fail,
            detail: format!("host executable `{program}` not found on PATH"),
        }
    }
}

fn check_validators(config: &Config) -> DoctorCheck {
    const BUILTINS: &[&str] = &["code-compile", "code-test", "command", "json-schema"];
    if config.validators.enabled.is_empty() {
        return DoctorCheck {
            name: "validators",
            status: DoctorStatus::Ok,
            detail: "no validators enabled".to_string(),
        };
    }
    let unknown: Vec<&str> = config
        .validators
        .enabled
        .iter()
        .map(String::as_str)
        .filter(|name| !BUILTINS.contains(name))
        .collect();
    if unknown.is_empty() {
        DoctorCheck {
            name: "validators",
            status: DoctorStatus::Ok,
            detail: format!("enabled: {}", config.validators.enabled.join(", ")),
        }
    } else {
        DoctorCheck {
            name: "validators",
            status: DoctorStatus::Warn,
            detail: format!(
                "unknown validator(s): {} (only built-ins are active in CLI)",
                unknown.join(", ")
            ),
        }
    }
}

fn check_context_windows(config: &Config) -> DoctorCheck {
    let min_viable =
        u64::from(converge_core::MIN_OUTPUT_TOKENS) + converge_core::CONTEXT_SAFETY_MARGIN;
    let enabled: Vec<_> = config.enabled_models().collect();
    let mut warnings = Vec::new();
    for model in &enabled {
        if model.context_window < config.budget.max_output_tokens {
            let mut item = format!(
                "{} (context_window={}, max_output_tokens={})",
                model.id, model.context_window, config.budget.max_output_tokens
            );
            if u64::from(model.context_window) <= min_viable {
                item.push_str(" [cannot fit MIN_OUTPUT_TOKENS + safety margin]");
            }
            warnings.push(item);
        }
    }
    if warnings.is_empty() {
        DoctorCheck {
            name: "context_windows",
            status: DoctorStatus::Ok,
            detail: format!(
                "all {} enabled model(s) satisfy context_window >= max_output_tokens ({})",
                enabled.len(),
                config.budget.max_output_tokens
            ),
        }
    } else {
        DoctorCheck {
            name: "context_windows",
            status: DoctorStatus::Warn,
            detail: format!(
                "max_output_tokens exceeds context_window (requests will be clamped or skipped per §3.6): {}",
                warnings.join(", ")
            ),
        }
    }
}

fn check_profile_file(config: &Config) -> DoctorCheck {
    let Some(path) = config.general.profile_file.as_deref() else {
        return DoctorCheck {
            name: "profile_file",
            status: DoctorStatus::Ok,
            detail: "no profile_file configured (cold start)".to_string(),
        };
    };
    if !path.is_file() {
        return DoctorCheck {
            name: "profile_file",
            status: DoctorStatus::Fail,
            detail: format!(
                "profile_file `{}` does not exist or is not a file",
                path.display()
            ),
        };
    }
    match seeding::load_profiles(path) {
        Ok(profiles) => DoctorCheck {
            name: "profile_file",
            status: DoctorStatus::Ok,
            detail: format!("{} ({} profiles)", path.display(), profiles.len()),
        },
        Err(err) => DoctorCheck {
            name: "profile_file",
            status: DoctorStatus::Fail,
            detail: format!("{}: {err}", path.display()),
        },
    }
}

fn check_database(config: &Config) -> DoctorCheck {
    let Some(path) = config.general.database.as_deref() else {
        return DoctorCheck {
            name: "database",
            status: DoctorStatus::Ok,
            detail: "persistence off (in-memory)".to_string(),
        };
    };
    if path.is_dir() {
        return DoctorCheck {
            name: "database",
            status: DoctorStatus::Fail,
            detail: format!(
                "{}: database path points to an existing directory",
                path.display()
            ),
        };
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent.exists() {
        if parent.is_dir() {
            DoctorCheck {
                name: "database",
                status: DoctorStatus::Ok,
                detail: format!("{} (parent directory exists)", path.display()),
            }
        } else {
            DoctorCheck {
                name: "database",
                status: DoctorStatus::Fail,
                detail: format!(
                    "{}: parent `{}` is not a directory",
                    path.display(),
                    parent.display()
                ),
            }
        }
    } else {
        DoctorCheck {
            name: "database",
            status: DoctorStatus::Ok,
            detail: format!(
                "{} (parent `{}` will be created on first run)",
                path.display(),
                parent.display()
            ),
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn executable_exts() -> Vec<String> {
    #[cfg(windows)]
    {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        raw.split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .map(ToString::to_string)
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn executable_with_exts(candidate: &Path, exts: &[String]) -> bool {
    if is_executable_file(candidate) {
        return true;
    }
    if candidate.extension().is_some() || exts.is_empty() {
        return false;
    }
    exts.iter().filter(|ext| !ext.is_empty()).any(|ext| {
        let mut with_ext = candidate.as_os_str().to_os_string();
        with_ext.push(ext);
        is_executable_file(Path::new(&with_ext))
    })
}

fn executable_exists(program: &str) -> bool {
    let exts = executable_exts();
    let candidate = Path::new(program);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return executable_with_exts(candidate, &exts);
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| executable_with_exts(&dir.join(program), &exts))
}

fn render(report: &DoctorReport, as_json: bool) -> Result<(), ConvergeError> {
    if as_json {
        let json = serde_json::to_string_pretty(report)
            .map_err(|err| ConvergeError::Storage(format!("cannot format doctor report: {err}")))?;
        println!("{json}");
        return Ok(());
    }
    println!("converge doctor: {}", report.config_path);
    for check in &report.checks {
        let tag = match check.status {
            DoctorStatus::Ok => "OK  ",
            DoctorStatus::Warn => "WARN",
            DoctorStatus::Fail => "FAIL",
        };
        println!("  [{tag}] {:<18} {}", check.name, check.detail);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(phi_window: u32, disabled_window: u32, max_output_tokens: u32) -> Config {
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
model = "qwen2.5:3b"
family = "qwen"
context_window = 32768
enabled = true

[[models]]
id = "claude"
provider = "anthropic"
endpoint = "http://127.0.0.1:8001/v1"
model = "claude-sonnet-4-5"
family = "anthropic"
context_window = 32768
enabled = true

[[models]]
id = "phi"
provider = "gemini"
endpoint = "http://127.0.0.1:8002/v1beta"
model = "gemini-2.5-flash"
family = "gemini"
context_window = {phi_window}
enabled = true

[[models]]
id = "disabled-tiny"
provider = "openai-compatible"
endpoint = "http://127.0.0.1:8003/v1"
model = "tiny"
family = "tiny"
context_window = {disabled_window}
enabled = false
"#
        );
        let mut cfg = Config::parse(&toml).expect("valid config");
        cfg.budget.max_output_tokens = max_output_tokens;
        cfg
    }

    #[test]
    fn check_context_windows_ok_when_enabled_models_fit_and_ignores_disabled() {
        let cfg = test_config(8192, 128, 4096);
        let check = check_context_windows(&cfg);
        assert_eq!(check.name, "context_windows");
        assert_eq!(check.status, DoctorStatus::Ok);
        assert!(
            check.detail.contains("3 enabled model(s)"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn check_context_windows_warns_when_enabled_model_is_smaller_than_max_output() {
        let cfg = test_config(300, 32768, 4096);
        let check = check_context_windows(&cfg);
        assert_eq!(check.name, "context_windows");
        assert_eq!(check.status, DoctorStatus::Warn);
        assert!(
            check
                .detail
                .contains("phi (context_window=300, max_output_tokens=4096)"),
            "{}",
            check.detail
        );
        assert!(
            check.detail.contains("MIN_OUTPUT_TOKENS"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn executable_with_exts_matches_pathext_candidates() {
        let dir =
            std::env::temp_dir().join(format!("converge-doctor-ext-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool_path = dir.join("tool.exe");
        std::fs::write(&tool_path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tool_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&tool_path, perms).unwrap();
        }
        let candidate = dir.join("tool");
        assert!(!executable_with_exts(&candidate, &[]));
        assert!(executable_with_exts(
            &candidate,
            &[".cmd".to_string(), ".exe".to_string()]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
