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

#[test]
fn init_generates_valid_configs_and_refuses_overwrite_without_force() {
    let dir = TempDir::new("converge-cli-init");
    for preset in ["local", "mixed", "cloud"] {
        let out_path = dir.path().join(format!("{preset}.toml"));
        let init_out = Command::new(bin())
            .args([
                "init",
                "--preset",
                preset,
                "--output",
                out_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(
            init_out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&init_out.stderr)
        );
        let init_stdout = String::from_utf8_lossy(&init_out.stdout);
        assert!(
            init_stdout.contains(&format!(
                "--config {} doctor --skip-network",
                out_path.display()
            )),
            "{init_stdout}"
        );
        let val_out = Command::new(bin())
            .args(["validate", out_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(
            val_out.status.code(),
            Some(0),
            "preset {preset} failed validate: {}",
            String::from_utf8_lossy(&val_out.stderr)
        );
    }

    let existing = dir.path().join("local.toml");
    let refuse = Command::new(bin())
        .args([
            "init",
            "--preset",
            "cloud",
            "--output",
            existing.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(refuse.status.code(), Some(2));

    let force = Command::new(bin())
        .args([
            "init",
            "--preset",
            "cloud",
            "--output",
            existing.to_str().unwrap(),
            "--force",
        ])
        .output()
        .unwrap();
    assert_eq!(force.status.code(), Some(0));
    assert!(
        fs::read_to_string(&existing)
            .unwrap()
            .contains("gpt-4o-mini")
    );

    let dir_fail = Command::new(bin())
        .args(["init", "--output", dir.path().to_str().unwrap(), "--force"])
        .output()
        .unwrap();
    assert_eq!(dir_fail.status.code(), Some(2));
}

#[test]
fn models_lists_portfolio_as_table_and_json_without_api_keys() {
    let dir = TempDir::new("converge-cli-models");
    let cfg = dir.path().join("converge.toml");
    let body = format!(
        "{}\napi_key_env = \"CONVERGE_DEFINITELY_UNSET_MODELS_KEY\"\n\n[[models]]\nid = \"disabled_m\"\nprovider = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:8009/v1\"\nmodel = \"tiny\"\nfamily = \"tiny\"\ncontext_window = 256\nenabled = false\n",
        mixed_valid_config("", "")
    );
    fs::write(&cfg, body).unwrap();

    let json_out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["models", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        json_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let report: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let models = report["models"].as_array().unwrap();
    assert_eq!(models.len(), 4);
    assert_eq!(models[2]["api_key_set"], false);
    assert_eq!(models[3]["enabled"], false);

    let enabled_out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["models", "--enabled-only", "--json"])
        .output()
        .unwrap();
    assert_eq!(enabled_out.status.code(), Some(0));
    let enabled_report: Value = serde_json::from_slice(&enabled_out.stdout).unwrap();
    assert_eq!(enabled_report["models"].as_array().unwrap().len(), 3);
}

#[test]
fn models_check_exits_nonzero_when_api_key_missing_and_renders_aligned_table() {
    let dir = TempDir::new("converge-cli-models-check");
    let cfg = dir.path().join("mixed.toml");
    let init = Command::new(bin())
        .args([
            "init",
            "--preset",
            "mixed",
            "--output",
            cfg.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(init.status.code(), Some(0));

    let table_out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["models"])
        .output()
        .unwrap();
    assert_eq!(table_out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&table_out.stdout);
    let lines: Vec<&str> = stdout.lines().skip(1).collect();
    let endpoint_col = lines[0].find("ENDPOINT").unwrap();
    assert!(
        lines[1..]
            .iter()
            .all(|row| row.len() > endpoint_col && row[endpoint_col..].starts_with("http"))
    );

    let check_out = Command::new(bin())
        .args(["--config"])
        .arg(&cfg)
        .args(["models", "--check", "--json"])
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert_eq!(
        check_out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&check_out.stdout)
    );
    let report: Value = serde_json::from_slice(&check_out.stdout).unwrap();
    assert!(
        report["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["health"].as_str().is_some_and(|h| h.contains("missing")))
    );
}

#[test]
fn runs_events_prints_recorded_events_with_filters_and_json() {
    let dir = TempDir::new("converge-cli-runs-events");
    let db_path = dir.path().join("converge.db");
    let cfg_path = dir.path().join("converge.toml");
    fs::write(
        &cfg_path,
        mixed_valid_config(&format!("database = \"{}\"", db_path.display()), ""),
    )
    .unwrap();

    let run_id = Uuid::new_v4();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let pool = converge_core::storage::open(&db_path).await.unwrap();
        let task = converge_core::models::Task::new("Inspect event timeline");
        converge_core::storage::insert_task(&pool, &task)
            .await
            .unwrap();
        converge_core::storage::insert_run(
            &pool,
            &converge_core::storage::NewRun {
                run_id,
                task: &task,
                profile_snapshot: "{}",
                config_snapshot: "{}",
                prompt_template_version: "1",
                prompt_template_snapshot: "{}",
                rubric_snapshot: "{}",
                seed: 42,
                temperature: 0.2,
                config_hash: "test-hash",
                started_at: task.created_at,
            },
        )
        .await
        .unwrap();
        for (round, kind, payload) in [
            (None, "run_started", r#"{"models":3}"#),
            (
                Some(1),
                "context_overflow",
                r#"{"model":"phi","phase":"generation"}"#,
            ),
            (Some(2), "generation_completed", r#"{"candidates":3}"#),
        ] {
            converge_core::storage::append_event(
                &pool,
                &converge_core::storage::RunEvent {
                    run_id,
                    round,
                    kind,
                    payload,
                    created_at: task.created_at,
                },
            )
            .await
            .unwrap();
        }
        pool.close().await;
    });

    let run_id_str = run_id.to_string();
    let all_json = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args(["runs", "events", &run_id_str, "--json"])
        .output()
        .unwrap();
    assert_eq!(
        all_json.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&all_json.stderr)
    );
    let parsed: Value = serde_json::from_slice(&all_json.stdout).unwrap();
    assert_eq!(parsed["events"].as_array().unwrap().len(), 3);

    let filtered = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args([
            "runs",
            "events",
            &run_id_str,
            "--kind",
            "context_overflow",
            "--round",
            "1",
        ])
        .output()
        .unwrap();
    assert_eq!(filtered.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&filtered.stdout);
    assert!(stdout.contains("context_overflow"), "{stdout}");
    assert!(!stdout.contains("run_started"), "{stdout}");

    let missing = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args(["runs", "events", &Uuid::nil().to_string()])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));

    let no_match = Command::new(bin())
        .args(["--config"])
        .arg(&cfg_path)
        .args(["runs", "events", &run_id_str, "--kind", "nonexistent"])
        .output()
        .unwrap();
    assert_eq!(no_match.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&no_match.stdout).trim(),
        "no matching events"
    );
}
