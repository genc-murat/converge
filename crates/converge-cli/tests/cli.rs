//! Integration tests for `converge` CLI subcommands and exit codes (§9).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use uuid::Uuid;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_converge")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mixed_valid_config(db_line: &str, validators_block: &str) -> String {
    format!(
        r#"[general]
default_strategy = "adaptive"
default_consensus = "hybrid"
{db_line}
seed = 42
temperature = 0.2

[security]
allow_public_endpoints = true

{validators_block}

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
context_window = 200000
enabled = true

[[models]]
id = "gem"
provider = "gemini"
endpoint = "http://127.0.0.1:8002/v1beta"
model = "gemini-2.5-flash"
family = "gemini"
context_window = 1000000
enabled = true
"#
    )
}

#[test]
fn validate_accepts_valid_and_rejects_invalid_config() {
    let dir = TempDir::new("converge-cli-validate");
    let valid_path = dir.path().join("valid.toml");
    fs::write(&valid_path, mixed_valid_config("", "")).unwrap();

    let ok = Command::new(bin())
        .arg("validate")
        .arg(&valid_path)
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.contains("3 models, 3 enabled"), "{stdout}");

    let invalid_path = dir.path().join("invalid.toml");
    fs::write(&invalid_path, "[general]\nseed = 1\n").unwrap();
    let bad = Command::new(bin())
        .arg("validate")
        .arg(&invalid_path)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn doctor_skip_network_passes_on_valid_config_and_reports_json() {
    let dir = TempDir::new("converge-cli-doctor-ok");
    let cfg_path = dir.path().join("converge.toml");
    fs::write(
        &cfg_path,
        mixed_valid_config(
            "",
            r#"[validators]
enabled = ["json-schema"]
timeout_seconds = 10
sandbox = "none""#,
        ),
    )
    .unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args(["doctor", "--skip-network", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], true);
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "config" && c["status"] == "ok")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "endpoints" && c["status"] == "warn")
    );
}

#[test]
fn doctor_fails_when_api_key_env_or_host_command_missing() {
    let dir = TempDir::new("converge-cli-doctor-fail");
    let cfg_path = dir.path().join("missing-env.toml");
    let body = format!(
        "{}\napi_key_env = \"CONVERGE_TEST_DEFINITELY_MISSING_KEY\"\n",
        mixed_valid_config(
            "",
            r#"[validators]
enabled = ["command"]
timeout_seconds = 10
sandbox = "none"
command = ["definitely_missing_converge_validator_bin"]"#
        )
    );
    fs::write(&cfg_path, body).unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args(["doctor", "--skip-network", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], false);
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "api_keys" && c["status"] == "fail")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "command_validator" && c["status"] == "fail")
    );
}

#[test]
fn runs_list_handles_empty_db_and_disabled_persistence() {
    let dir = TempDir::new("converge-cli-runs");
    let db_path = dir.path().join("converge.db");
    let with_db = dir.path().join("with-db.toml");
    fs::write(
        &with_db,
        mixed_valid_config(&format!("database = \"{}\"", db_path.display()), ""),
    )
    .unwrap();

    let ok = Command::new(bin())
        .args(["--config"])
        .arg(&with_db)
        .args(["runs", "list"])
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stdout).contains("no runs recorded"));

    let no_db = dir.path().join("no-db.toml");
    fs::write(&no_db, mixed_valid_config("", "")).unwrap();
    let err = Command::new(bin())
        .args(["--config"])
        .arg(&no_db)
        .args(["runs", "list"])
        .output()
        .unwrap();
    assert_eq!(err.status.code(), Some(1));
}

#[test]
fn run_rejects_non_object_schema_file() {
    let dir = TempDir::new("converge-cli-schema");
    let cfg = dir.path().join("converge.toml");
    fs::write(&cfg, mixed_valid_config("", "")).unwrap();
    let bad_schema = dir.path().join("bad-schema.json");
    fs::write(&bad_schema, "\"not an object\"").unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args([
            "run",
            "--task",
            "return json",
            "--schema",
            bad_schema.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn doctor_fails_on_directory_database_or_missing_profile_and_warns_on_unknown_validator() {
    let dir = TempDir::new("converge-cli-doctor-checks");
    let db_dir = dir.path().join("db-as-dir");
    fs::create_dir_all(&db_dir).unwrap();
    let cfg = dir.path().join("converge.toml");
    let missing_profiles = dir.path().join("missing-profiles.json");
    let body = mixed_valid_config(
        &format!(
            "database = \"{}\"\nprofile_file = \"{}\"",
            db_dir.display(),
            missing_profiles.display()
        ),
        "[validators]\nenabled = [\"custom-unregistered\"]\ntimeout_seconds = 10\nsandbox = \"none\"",
    );
    fs::write(&cfg, body).unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["doctor", "--skip-network", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["ok"], false);
    let checks = report["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "database" && c["status"] == "fail")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "profile_file" && c["status"] == "fail")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "validators" && c["status"] == "warn")
    );
}

#[test]
fn dataset_compare_rejects_strategy_flag() {
    let dir = TempDir::new("converge-cli-compare-conflict");
    let cfg = dir.path().join("converge.toml");
    fs::write(&cfg, mixed_valid_config("", "")).unwrap();
    let ds = dir.path().join("tasks.jsonl");
    fs::write(&ds, "{\"task_id\":\"t1\",\"prompt\":\"hi\"}\n").unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args([
            "dataset",
            "--dataset",
            ds.to_str().unwrap(),
            "--output",
            dir.path().to_str().unwrap(),
            "--compare",
            "--strategy",
            "adaptive",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn replay_does_not_require_api_keys() {
    let dir = TempDir::new("converge-cli-replay-keyless");
    let db_path = dir.path().join("converge.db");
    let cfg = dir.path().join("converge.toml");
    let body = format!(
        "{}\napi_key_env = \"CONVERGE_DEFINITELY_UNSET_REPLAY_KEY\"\n",
        mixed_valid_config(&format!("database = \"{}\"", db_path.display()), "")
    );
    fs::write(&cfg, body).unwrap();

    let out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["replay", &Uuid::nil().to_string()])
        .output()
        .unwrap();
    // Exit 1 = Storage ("run not found"), proving replay opened SQLite directly without
    // constructing providers or reading api_key_env (which would fail with Exit 2 ConfigInvalid).
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}
