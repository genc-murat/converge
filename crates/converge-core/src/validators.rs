//! §7.8 built-in `code-compile` / `code-test` validators, `Validator` trait,
//! and the §4.6 validation score.
//!
//! `code-compile` is compilation evidence, not execution evidence: a `Code` candidate is
//! compiled with `cargo check` (edition 2024) and only the exit code is read — 0 is
//! `Passed`, anything else `Failed`, an unfinished attempt (timeout, crash, missing tool)
//! `Error`. `code-test` runs `cargo test --offline` (inline `#[test]` or external tests
//! from `task.expected_output`) to produce execution evidence. A non-`Code` task is never
//! compiled or tested, so its check is `Skipped`.
//!
//! [`assess`] is the other half: `V = P/(P+F+E)` over the final candidate's checks, with
//! `Skipped` outside the denominator and `Error` counted as a failure (§4.6).

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use converge_models::{Candidate, CheckStatus, Task, TaskType, ValidationCheck, ValidationState};
use uuid::Uuid;

use crate::config::SandboxMode;

/// §7.8: pluggable candidate validator surface. Built-in validators (`code-compile`,
/// `code-test`) and user-registered validators (`Converge::register_validator`) share this
/// trait.
#[async_trait]
pub trait Validator: Send + Sync {
    fn name(&self) -> &str;
    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck;
}

/// §7.8/§12.2: the fixed MVP sandbox image, pinned by digest so a retagged image cannot change
/// what the validator runs. The reference lives in code, never in config; `bench/phase0`'s
/// `code` scorer carries the same pin and moves with it.
const SANDBOX_IMAGE: &str =
    "rust:1.85-slim@sha256:9f841bbe9e7d8e37ceb96ed907265a3a0df7f44e3737d0b100e7907a679acb36";

/// §12.2: the unprivileged fallback when the mount's owner cannot be read.
const NOBODY: &str = "65534:65534";

/// How often a running compile is asked whether it is done.
const POLL: Duration = Duration::from_millis(20);

/// §7.8: the built-in `code-compile` check. The engine's `Validator` surface (§7.8) wraps
/// this; the check itself is synchronous because it waits on a child process.
#[derive(Debug, Clone, Copy)]
pub struct CodeCompile {
    pub sandbox: SandboxMode,
    pub timeout: Duration,
}

/// Extracts the first Markdown fenced code block when present; otherwise returns `content` verbatim.
pub fn extract_code(content: &str) -> &str {
    let Some(open) = content.find("```") else {
        return content;
    };
    let after_open = &content[open + 3..];
    let Some(newline) = after_open.find('\n') else {
        return content;
    };
    let body = &after_open[newline + 1..];
    let Some(close) = body.find("```") else {
        return content;
    };
    body[..close].trim()
}

impl CodeCompile {
    pub const NAME: &'static str = "code-compile";

    /// §7.8: the check for one candidate. The task type decides whether anything compiles;
    /// the sandbox only decides where.
    pub fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        if task.task_type != TaskType::Code {
            return check(
                Self::NAME,
                CheckStatus::Skipped,
                "only Code tasks are compiled",
            );
        }
        let status = self.compile(extract_code(&candidate.content));
        let details = match status {
            CheckStatus::Passed => "cargo check exited 0",
            CheckStatus::Failed => "cargo check exited non-zero",
            _ => "cargo check did not finish",
        };
        check(Self::NAME, status, details)
    }

    /// The candidate becomes a one-file crate in a temporary directory, so the compile
    /// cannot see the workspace or touch the project.
    fn compile(&self, code: &str) -> CheckStatus {
        let Some(directory) = write_candidate_crate("converge-check", code) else {
            return CheckStatus::Error;
        };

        let (mut command, container) = match self.sandbox {
            SandboxMode::None => {
                let mut command = Command::new("cargo");
                command
                    .arg("check")
                    .arg("--offline")
                    .current_dir(&directory);
                (command, None)
            }
            SandboxMode::Container => {
                let (command, name) = container_command(&directory);
                (command, Some(name))
            }
        };
        let status = wait_with_timeout(
            command.stdout(Stdio::null()).stderr(Stdio::null()),
            self.timeout,
            container.as_deref(),
        );
        let _ = fs::remove_dir_all(&directory);
        status
    }
}

#[async_trait]
impl Validator for CodeCompile {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        let validator = *self;
        let checked = candidate.clone();
        let judged = task.clone();
        match tokio::task::spawn_blocking(move || validator.check(&checked, &judged)).await {
            Ok(check) => check,
            Err(err) => check(
                Self::NAME,
                CheckStatus::Error,
                &format!("validator task failed: {err}"),
            ),
        }
    }
}

/// §7.8 / §20.1 (v0.2): built-in `code-test` validator. Compiles and executes `#[test]`
/// suites (inline in the candidate or injected from `task.expected_output`) using
/// `cargo test --offline`.
#[derive(Debug, Clone, Copy)]
pub struct CodeTest {
    pub sandbox: SandboxMode,
    pub timeout: Duration,
}

impl CodeTest {
    pub const NAME: &'static str = "code-test";

    /// Executes `cargo test --offline` for `Code` tasks; non-`Code` tasks are `Skipped`.
    pub fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        if task.task_type != TaskType::Code {
            return check(
                Self::NAME,
                CheckStatus::Skipped,
                "only Code tasks are tested",
            );
        }
        let code = extract_code(&candidate.content);
        let Some(directory) = write_candidate_crate("converge-test", code) else {
            return check(
                Self::NAME,
                CheckStatus::Error,
                "failed to materialize candidate crate",
            );
        };
        if let Some(expected) = task.expected_output.as_deref() {
            let test_src = extract_code(expected).trim();
            if test_src.contains("#[test]") {
                let injected = if test_src.contains("candidate::") {
                    fs::create_dir_all(directory.join("tests")).and_then(|()| {
                        fs::write(directory.join("tests/converge_suite.rs"), test_src)
                    })
                } else {
                    let appended = format!(
                        "{code}\n\n#[cfg(test)]\nmod __converge_external_tests {{\n    use super::*;\n{test_src}\n}}\n"
                    );
                    fs::write(directory.join("src/lib.rs"), appended)
                };
                if injected.is_err() {
                    let _ = fs::remove_dir_all(&directory);
                    return check(
                        Self::NAME,
                        CheckStatus::Error,
                        "failed to write external test suite",
                    );
                }
            }
        }

        let log_path =
            std::env::temp_dir().join(format!("converge-test-log-{}.log", Uuid::new_v4()));
        let Ok(stdout_log) = File::create(&log_path) else {
            let _ = fs::remove_dir_all(&directory);
            return check(
                Self::NAME,
                CheckStatus::Error,
                "failed to create cargo-test.log",
            );
        };
        let Ok(stderr_log) = stdout_log.try_clone() else {
            let _ = fs::remove_file(&log_path);
            let _ = fs::remove_dir_all(&directory);
            return check(
                Self::NAME,
                CheckStatus::Error,
                "failed to clone cargo-test.log handle",
            );
        };

        let (mut command, container) = match self.sandbox {
            SandboxMode::None => {
                let mut command = Command::new("cargo");
                command.arg("test").arg("--offline").current_dir(&directory);
                (command, None)
            }
            SandboxMode::Container => {
                let (command, name) = container_test_command(&directory);
                (command, Some(name))
            }
        };
        let status = wait_with_timeout(
            command
                .stdout(Stdio::from(stdout_log))
                .stderr(Stdio::from(stderr_log)),
            self.timeout,
            container.as_deref(),
        );
        let log_content = fs::read_to_string(&log_path).ok();
        let _ = fs::remove_file(&log_path);
        let _ = fs::remove_dir_all(&directory);

        let ran_count = log_content.as_deref().and_then(executed_test_count);
        if status == CheckStatus::Passed && ran_count.unwrap_or(0) == 0 {
            return check(
                Self::NAME,
                CheckStatus::Skipped,
                "cargo test ran 0 tests; no execution evidence",
            );
        }

        let summary = log_content.as_deref().and_then(last_test_result_line);
        let details = summary.unwrap_or_else(|| match status {
            CheckStatus::Passed => "cargo test exited 0".to_string(),
            CheckStatus::Failed => "cargo test exited non-zero".to_string(),
            _ => "cargo test did not finish".to_string(),
        });
        check(Self::NAME, status, &details)
    }
}

#[async_trait]
impl Validator for CodeTest {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        let validator = *self;
        let checked = candidate.clone();
        let judged = task.clone();
        match tokio::task::spawn_blocking(move || validator.check(&checked, &judged)).await {
            Ok(check) => check,
            Err(err) => check(
                Self::NAME,
                CheckStatus::Error,
                &format!("validator task failed: {err}"),
            ),
        }
    }
}

fn write_candidate_crate(prefix: &str, code: &str) -> Option<PathBuf> {
    let directory = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
    let manifest = "[package]\nname = \"candidate\"\nversion = \"0.0.0\"\nedition = \"2024\"\n";
    if fs::create_dir_all(directory.join("src")).is_err()
        || fs::write(directory.join("Cargo.toml"), manifest).is_err()
        || fs::write(directory.join("src/lib.rs"), code).is_err()
    {
        let _ = fs::remove_dir_all(&directory);
        return None;
    }
    Some(directory)
}

fn last_test_result_line(log: &str) -> Option<String> {
    log.lines()
        .rev()
        .map(str::trim)
        .find(|line| line.contains("test result:"))
        .map(str::to_string)
}

fn executed_test_count(log: &str) -> Option<u64> {
    let mut saw = false;
    let mut total = 0_u64;
    for line in log.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("test result:") {
            continue;
        }
        saw = true;
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        for pair in tokens.windows(2) {
            if pair[1].starts_with("passed") || pair[1].starts_with("failed") {
                if let Ok(n) = pair[0].parse::<u64>() {
                    total = total.saturating_add(n);
                }
            }
        }
    }
    saw.then_some(total)
}

/// §7.8: `timeout_seconds` bounds the child process; a timeout kills it — and the
/// container, which outlives the client that started it — and reports `Error`.
fn wait_with_timeout(
    command: &mut Command,
    timeout: Duration,
    container: Option<&str>,
) -> CheckStatus {
    let Ok(mut child) = command.spawn() else {
        return CheckStatus::Error;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return CheckStatus::Passed,
            Ok(Some(_)) => return CheckStatus::Failed,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL),
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    if let Some(name) = container {
        let _ = Command::new("docker")
            .args(["rm", "--force", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    CheckStatus::Error
}

/// Hardened `docker run` for `code-test`: mounts `/tmp` with `exec` so compiled test
/// binaries can run inside the read-only container.
fn container_test_command(directory: &Path) -> (Command, String) {
    let name = format!("converge-test-{}", Uuid::new_v4());
    let mut command = Command::new("docker");
    command.args(["run", "--rm", "--name", &name, "--network", "none"]);
    command.args(["--read-only", "--tmpfs", "/tmp:exec,mode=1777"]);
    command.args(["--user", &owner(directory)]);
    command.args(["--cpus", "1", "--memory", "512m", "--pids-limit", "128"]);
    command.args(["-e", "HOME=/work", "-e", "CARGO_HOME=/work/.cargo"]);
    command.args(["-v"]);
    command.arg(format!("{}:/work", directory.display()));
    command.args(["-w", "/work", SANDBOX_IMAGE, "cargo", "test", "--offline"]);
    (command, name)
}

/// §12.2: the hardened `docker run` for one candidate — the pinned image, no network,
/// read-only root, a writable temporary directory as the only mount, the caller's own uid so
/// the container never runs as root, and CPU, memory and process limits. The container gets a
/// name so a timeout can remove it (§7.8).
fn container_command(directory: &Path) -> (Command, String) {
    let name = format!("converge-check-{}", Uuid::new_v4());
    let mut command = Command::new("docker");
    command.args(["run", "--rm", "--name", &name, "--network", "none"]);
    command.args(["--read-only", "--tmpfs", "/tmp"]);
    command.args(["--user", &owner(directory)]);
    command.args(["--cpus", "1", "--memory", "256m", "--pids-limit", "128"]);
    // §7.8: cargo writes only inside the mount, which is the one writable place it owns. The
    // image sets a read-only `CARGO_HOME`, so it has to be moved; the target directory already
    // follows the working directory and needs no variable of its own.
    command.args(["-e", "HOME=/work", "-e", "CARGO_HOME=/work/.cargo"]);
    command.args(["-v"]);
    command.arg(format!("{}:/work", directory.display()));
    command.args(["-w", "/work", SANDBOX_IMAGE, "cargo", "check", "--offline"]);
    (command, name)
}

/// The user the build runs as: the mount's owner, so it needs no rights beyond writing there.
#[cfg(unix)]
fn owner(directory: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(directory).map_or_else(
        |_| NOBODY.to_string(),
        |metadata| format!("{}:{}", metadata.uid(), metadata.gid()),
    )
}

/// Without POSIX ownership metadata there is no caller identity to hand the daemon; the
/// image's `nobody` keeps the container off root all the same.
#[cfg(not(unix))]
fn owner(_directory: &Path) -> String {
    NOBODY.to_string()
}

fn check(validator_name: &str, status: CheckStatus, details: &str) -> ValidationCheck {
    ValidationCheck {
        name: validator_name.to_string(),
        status,
        details: details.to_string(),
    }
}

/// §4.6: the final candidate's validation state and score.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Assessment {
    pub state: ValidationState,
    pub v: f64,
}

/// §4.6: `V = P/(P+F+E)`; `Skipped` never enters the denominator and `Error` counts as a
/// failure, so a partly failing candidate keeps a visible score. With no validator enabled
/// (`configured = false`) the state is `not_configured`, and with nothing decided it is
/// `Skipped` — both carry the neutral `V = 0.5`.
pub fn assess(checks: &[ValidationCheck], configured: bool) -> Assessment {
    if !configured {
        return Assessment {
            state: ValidationState::NotConfigured,
            v: 0.5,
        };
    }
    let count = |status: CheckStatus| checks.iter().filter(|check| check.status == status).count();
    let passed = count(CheckStatus::Passed);
    let failed = count(CheckStatus::Failed) + count(CheckStatus::Error);
    if passed + failed == 0 {
        return Assessment {
            state: ValidationState::Skipped,
            v: 0.5,
        };
    }
    Assessment {
        state: if failed > 0 {
            ValidationState::Failed
        } else {
            ValidationState::Passed
        },
        v: passed as f64 / (passed + failed) as f64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use converge_models::{CandidateKind, FinishReason, TaskType, TokenUsage};

    fn candidate(content: &str) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            round: 1,
            model_id: "qwen".to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: content.to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
            },
            latency_ms: 120,
            created_at: Utc::now(),
        }
    }

    fn task(task_type: TaskType) -> Task {
        Task {
            task_type,
            ..Task::new("compile this")
        }
    }

    fn compiler() -> CodeCompile {
        CodeCompile {
            sandbox: SandboxMode::None,
            timeout: Duration::from_secs(60),
        }
    }

    /// §12.2: the container run is hardened — pinned image, no network, read-only root, the
    /// caller's own user, resource limits and the temporary directory as the only mount.
    #[test]
    fn the_container_run_is_hardened() {
        let directory = std::env::temp_dir();
        let (command, name) = container_command(&directory);
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let pair = |first: &str, second: &str| {
            args.windows(2)
                .any(|pair| pair[0] == first && pair[1] == second)
        };

        assert!(pair("--network", "none"));
        assert!(args.iter().any(|argument| argument == "--read-only"));
        assert!(pair("--name", &name));
        assert!(pair("--cpus", "1"));
        assert!(pair("--memory", "256m"));
        assert!(pair("--pids-limit", "128"));
        assert!(
            args.iter().any(|argument| argument == SANDBOX_IMAGE),
            "the pinned image is what runs"
        );
        assert!(
            SANDBOX_IMAGE.contains("@sha256:"),
            "a tag alone can be moved; the digest cannot"
        );
        assert!(
            args.iter()
                .any(|argument| argument == &format!("{}:/work", directory.display())),
            "the temporary directory is the one writable mount"
        );
        let user = owner(&directory);
        assert!(pair("--user", &user), "the container never runs as root");
        assert!(user.contains(':'), "{user} is uid:gid");
    }

    /// §7.8: the compile is the evidence — a snippet that builds passes, one that does not
    /// fails, and a task type that is not `Code` is never compiled. Runs the toolchain's own
    /// `cargo`, the same one running the tests.
    #[test]
    fn code_compile_reads_the_exit_code_and_skips_other_task_types() {
        let ok = compiler().check(
            &candidate("pub fn add(left: u8, right: u8) -> u8 { left + right }"),
            &task(TaskType::Code),
        );
        assert_eq!(ok.status, CheckStatus::Passed);
        assert_eq!(ok.name, "code-compile");

        let fenced = compiler().check(
            &candidate("```rust\npub fn add(left: u8, right: u8) -> u8 { left + right }\n```"),
            &task(TaskType::Code),
        );
        assert_eq!(fenced.status, CheckStatus::Passed);

        let broken = compiler().check(&candidate("pub fn add( {"), &task(TaskType::Code));
        assert_eq!(broken.status, CheckStatus::Failed);

        let skipped = compiler().check(&candidate("pub fn add() {}"), &task(TaskType::Generation));
        assert_eq!(skipped.status, CheckStatus::Skipped);
    }

    /// §14.1 test 29: every check skipped is no evidence at all — the neutral score, and
    /// nothing for the band to read.
    #[test]
    fn test29_all_skipped_is_neutral_and_not_a_failure() {
        let skipped = [check(
            CodeCompile::NAME,
            CheckStatus::Skipped,
            "not applicable",
        )];
        let assessment = assess(&skipped, true);
        assert_eq!(assessment.state, ValidationState::Skipped);
        assert_eq!(assessment.v, 0.5);

        let unconfigured = assess(&skipped, false);
        assert_eq!(unconfigured.state, ValidationState::NotConfigured);
        assert_eq!(unconfigured.v, 0.5);
    }

    /// §4.6: `Skipped` stays out of the denominator, `Error` counts as a failure, and a
    /// partly failing candidate keeps its ratio instead of collapsing to zero.
    #[test]
    fn the_score_is_the_passed_share_of_the_decided_checks() {
        let clean = [
            check(CodeCompile::NAME, CheckStatus::Passed, "ok"),
            check(CodeCompile::NAME, CheckStatus::Skipped, "n/a"),
        ];
        assert_eq!(
            assess(&clean, true),
            Assessment {
                state: ValidationState::Passed,
                v: 1.0
            }
        );

        let partial = [
            check(CodeCompile::NAME, CheckStatus::Passed, "ok"),
            check(CodeCompile::NAME, CheckStatus::Passed, "ok"),
            check(CodeCompile::NAME, CheckStatus::Failed, "no"),
        ];
        let assessment = assess(&partial, true);
        assert_eq!(assessment.state, ValidationState::Failed);
        assert!((assessment.v - 2.0 / 3.0).abs() < 1e-12);

        let errored = [
            check(CodeCompile::NAME, CheckStatus::Passed, "ok"),
            check(CodeCompile::NAME, CheckStatus::Error, "timeout"),
        ];
        let assessment = assess(&errored, true);
        assert_eq!(assessment.state, ValidationState::Failed);
        assert_eq!(assessment.v, 0.5);
    }

    #[test]
    fn code_test_container_run_is_hardened() {
        let directory = std::env::temp_dir();
        let (command, name) = container_test_command(&directory);
        let args: Vec<String> = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        let pair = |first: &str, second: &str| {
            args.windows(2)
                .any(|pair| pair[0] == first && pair[1] == second)
        };

        assert!(pair("--network", "none"));
        assert!(args.iter().any(|argument| argument == "--read-only"));
        assert!(pair("--tmpfs", "/tmp:exec,mode=1777"));
        assert!(pair("--name", &name));
        assert!(args.iter().any(|argument| argument == SANDBOX_IMAGE));
        let user = owner(&directory);
        assert!(pair("--user", &user));
        assert!(args.windows(3).any(|w| w == ["cargo", "test", "--offline"]));
    }

    #[test]
    fn code_test_runs_inline_and_external_tests_and_skips_non_code() {
        let runner = CodeTest {
            sandbox: SandboxMode::None,
            timeout: Duration::from_secs(60),
        };
        let pass_inline = runner.check(
            &candidate(
                "pub fn add(a: u8, b: u8) -> u8 { a + b }\n\
                 #[cfg(test)] mod tests { use super::*; #[test] fn t() { assert_eq!(add(2, 3), 5); } }",
            ),
            &task(TaskType::Code),
        );
        assert_eq!(pass_inline.status, CheckStatus::Passed);
        assert_eq!(pass_inline.name, "code-test");
        assert!(pass_inline.details.contains("test result:"));

        let fail_inline = runner.check(
            &candidate(
                "pub fn add(a: u8, b: u8) -> u8 { a - b }\n\
                 #[cfg(test)] mod tests { use super::*; #[test] fn t() { assert_eq!(add(2, 3), 5); } }",
            ),
            &task(TaskType::Code),
        );
        assert_eq!(fail_inline.status, CheckStatus::Failed);

        let mut ext_task = task(TaskType::Code);
        ext_task.expected_output =
            Some("```rust\n#[test]\nfn ext_add() { assert_eq!(add(2, 3), 5); }\n```".to_string());
        let pass_ext = runner.check(
            &candidate("```rust\npub fn add(a: u8, b: u8) -> u8 { a + b }\n```"),
            &ext_task,
        );
        assert_eq!(pass_ext.status, CheckStatus::Passed);

        let fail_ext = runner.check(
            &candidate("pub fn add(a: u8, b: u8) -> u8 { a * b }"),
            &ext_task,
        );
        assert_eq!(fail_ext.status, CheckStatus::Failed);

        let broken = runner.check(&candidate("pub fn add( {"), &task(TaskType::Code));
        assert_eq!(broken.status, CheckStatus::Failed);

        let no_tests = runner.check(
            &candidate("pub fn add(a: u8, b: u8) -> u8 { a + b }"),
            &task(TaskType::Code),
        );
        assert_eq!(no_tests.status, CheckStatus::Skipped);
        assert!(no_tests.details.contains("0 tests"));

        let skipped = runner.check(&candidate("hello"), &task(TaskType::Generation));
        assert_eq!(skipped.status, CheckStatus::Skipped);
    }
}
