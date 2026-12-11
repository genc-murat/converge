//! §7.8 built-in `code-compile` / `code-test` validators, `Validator` trait,
//! and the §4.6 validation score.
//!
//! `code-compile` is compilation evidence, not execution evidence: a `Code` candidate is
//! compiled with `cargo check` (edition 2024) and the exit code decides — 0 is `Passed`,
//! anything else `Failed`, an unfinished attempt (timeout, crash, missing tool) `Error`.
//! A failed compile keeps the first compiler error in `details`, so the record says *why*.
//! `code-test` runs `cargo test --offline` (inline `#[test]` or external tests from
//! `task.expected_output`) to produce execution evidence. A non-`Code` task is never
//! compiled or tested, so its check is `Skipped`.
//!
//! Child processes run on `tokio::process`: a timeout drops the wait, kills the child and,
//! for the container sandbox, removes the container — no blocking thread is held meanwhile.
//! [`compile_and_test`] serves both built-ins from one build when the test build already
//! proves the candidate compiles.
//!
//! [`assess`] is the other half: `V = P/(P+F+E)` over the final candidate's checks, with
//! `Skipped` outside the denominator and `Error` counted as a failure (§4.6).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use converge_models::{
    Candidate, CheckStatus, ConvergeError, Task, TaskType, ValidationCheck, ValidationState,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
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

/// The longest compiler or test excerpt a check keeps in `details`.
const MAX_DETAIL_BYTES: usize = 2_000;

/// How much of each output stream is kept; the rest is drained and dropped so a chatty
/// candidate cannot grow the host process without bound.
const MAX_CAPTURE_BYTES: usize = 1024 * 1024;

/// §7.8: the built-in `code-compile` check.
#[derive(Debug, Clone, Copy)]
pub struct CodeCompile {
    pub sandbox: SandboxMode,
    pub timeout: Duration,
}

/// One fenced Markdown block: its info string (language tag) and its body.
struct Fence<'a> {
    lang: &'a str,
    body: &'a str,
}

/// Every closed, line-delimited fenced block in `content`, in order.
fn fenced_blocks(content: &str) -> Vec<Fence<'_>> {
    let mut blocks = Vec::new();
    let mut open: Option<(&str, usize)> = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let trimmed = line.trim();
        let Some(info) = trimmed.strip_prefix("```") else {
            continue;
        };
        match open.take() {
            None => open = Some((info.trim(), offset)),
            Some((lang, body_start)) => blocks.push(Fence {
                lang,
                body: &content[body_start..start],
            }),
        }
    }
    blocks
}

/// The legacy reading, kept for replies whose fence does not start a line: the first
/// substring-delimited block, if it closes.
fn first_inline_fence(content: &str) -> Option<&str> {
    let open = content.find("```")?;
    let after_open = &content[open + 3..];
    let newline = after_open.find('\n')?;
    let body = &after_open[newline + 1..];
    let close = body.find("```")?;
    Some(body[..close].trim())
}

/// Extracts the code from a Markdown answer.
///
/// Among closed fenced blocks, `rust`/`rs`-tagged ones are preferred, then untagged ones,
/// then any; of those the longest wins, so a short usage example before (or after) the real
/// implementation is not what gets compiled. A reply whose only fence never closes (a
/// truncated answer) yields that fence's body. Without any fence, `content` is returned
/// verbatim.
#[must_use]
pub fn extract_code(content: &str) -> &str {
    let blocks = fenced_blocks(content);
    let is_rust = |fence: &&Fence<'_>| {
        let lang = fence.lang.split([' ', ',']).next().unwrap_or("");
        lang.eq_ignore_ascii_case("rust") || lang.eq_ignore_ascii_case("rs")
    };
    let rust: Vec<&Fence<'_>> = blocks.iter().filter(is_rust).collect();
    let untagged: Vec<&Fence<'_>> = blocks
        .iter()
        .filter(|fence| fence.lang.is_empty())
        .collect();
    let pool: Vec<&Fence<'_>> = if !rust.is_empty() {
        rust
    } else if !untagged.is_empty() {
        untagged
    } else {
        blocks.iter().collect()
    };
    // `max_by_key` keeps the last maximum; reversing first keeps the earliest of equals.
    if let Some(best) = pool
        .iter()
        .rev()
        .max_by_key(|fence| fence.body.trim().len())
    {
        return best.body.trim();
    }
    if let Some(inline) = first_inline_fence(content) {
        return inline;
    }
    unclosed_fence_body(content).unwrap_or(content)
}

/// The body after an opening fence line that never closes.
fn unclosed_fence_body(content: &str) -> Option<&str> {
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        offset += line.len();
        if line.trim_start().starts_with("```") {
            let body = content[offset..].trim();
            return (!body.is_empty()).then_some(body);
        }
    }
    None
}

impl CodeCompile {
    pub const NAME: &'static str = "code-compile";

    /// §7.8: the check for one candidate. The task type decides whether anything compiles;
    /// the sandbox only decides where.
    pub async fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        if task.task_type != TaskType::Code {
            return check(
                Self::NAME,
                CheckStatus::Skipped,
                "only Code tasks are compiled",
            );
        }
        self.compile(extract_code(&candidate.content)).await
    }

    /// The candidate becomes a one-file crate in a temporary directory, so the compile
    /// cannot see the workspace or touch the project.
    async fn compile(&self, code: &str) -> ValidationCheck {
        let Some(directory) = write_candidate_crate("converge-check", code) else {
            return check(
                Self::NAME,
                CheckStatus::Error,
                "failed to materialize candidate crate",
            );
        };

        let (command, container) = match self.sandbox {
            SandboxMode::None => {
                let mut command = host_cargo_command(&directory);
                command.args(["check", "--offline", "--color", "never"]);
                (command, None)
            }
            SandboxMode::Container => {
                let (command, name) = container_command(&directory);
                (command, Some(name))
            }
        };
        let outcome = run_with_timeout(command, self.timeout, container.as_deref()).await;
        let _ = fs::remove_dir_all(&directory);
        match outcome {
            Outcome::Exited { success: true, .. } => {
                check(Self::NAME, CheckStatus::Passed, "cargo check exited 0")
            }
            Outcome::Exited {
                success: false,
                output,
            } => check(
                Self::NAME,
                CheckStatus::Failed,
                &with_excerpt("cargo check exited non-zero", compiler_excerpt(&output)),
            ),
            Outcome::Unfinished(reason) => check(
                Self::NAME,
                CheckStatus::Error,
                &format!("cargo check did not finish: {reason}"),
            ),
        }
    }
}

#[async_trait]
impl Validator for CodeCompile {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        self.check(candidate, task).await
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

/// What a `cargo test` attempt says about the build, beyond its own check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestOutcome {
    /// Nothing was built: not a `Code` task, or the crate could not be written.
    NotRun,
    /// The build succeeded and every test (possibly none) passed.
    Passed,
    /// The build succeeded and at least one test failed.
    TestsFailed,
    /// The build itself failed (or no test harness ever reported).
    BuildFailed,
    /// Timeout, crash or a missing tool.
    Unfinished,
}

struct TestRun {
    check: ValidationCheck,
    outcome: TestOutcome,
}

impl CodeTest {
    pub const NAME: &'static str = "code-test";

    /// Executes `cargo test --offline` for `Code` tasks; non-`Code` tasks are `Skipped`.
    pub async fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        self.run(candidate, task).await.check
    }

    async fn run(&self, candidate: &Candidate, task: &Task) -> TestRun {
        let not_run = |status, details: &str| TestRun {
            check: check(Self::NAME, status, details),
            outcome: TestOutcome::NotRun,
        };
        if task.task_type != TaskType::Code {
            return not_run(CheckStatus::Skipped, "only Code tasks are tested");
        }
        let code = extract_code(&candidate.content);
        let Some(directory) = write_candidate_crate("converge-test", code) else {
            return not_run(CheckStatus::Error, "failed to materialize candidate crate");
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
                    return not_run(CheckStatus::Error, "failed to write external test suite");
                }
            }
        }

        let (command, container) = match self.sandbox {
            SandboxMode::None => {
                let mut command = host_cargo_command(&directory);
                command.args(["test", "--offline", "--color", "never"]);
                (command, None)
            }
            SandboxMode::Container => {
                let (command, name) = container_test_command(&directory);
                (command, Some(name))
            }
        };
        let outcome = run_with_timeout(command, self.timeout, container.as_deref()).await;
        let _ = fs::remove_dir_all(&directory);

        let (success, output) = match outcome {
            Outcome::Exited { success, output } => (success, output),
            Outcome::Unfinished(reason) => {
                return TestRun {
                    check: check(
                        Self::NAME,
                        CheckStatus::Error,
                        &format!("cargo test did not finish: {reason}"),
                    ),
                    outcome: TestOutcome::Unfinished,
                };
            }
        };

        let summary = last_test_result_line(&output);
        if success {
            if executed_test_count(&output).unwrap_or(0) == 0 {
                return TestRun {
                    check: check(
                        Self::NAME,
                        CheckStatus::Skipped,
                        "cargo test ran 0 tests; no execution evidence",
                    ),
                    outcome: TestOutcome::Passed,
                };
            }
            return TestRun {
                check: check(
                    Self::NAME,
                    CheckStatus::Passed,
                    &summary.unwrap_or_else(|| "cargo test exited 0".to_string()),
                ),
                outcome: TestOutcome::Passed,
            };
        }

        if output.contains("test result: FAILED")
            || output.contains("Running unittests")
            || output.contains("Running tests/")
        {
            let headline = summary.unwrap_or_else(|| "cargo test exited non-zero".to_string());
            TestRun {
                check: check(
                    Self::NAME,
                    CheckStatus::Failed,
                    &with_excerpt(&headline, panic_excerpt(&output)),
                ),
                outcome: TestOutcome::TestsFailed,
            }
        } else {
            TestRun {
                check: check(
                    Self::NAME,
                    CheckStatus::Failed,
                    &with_excerpt("cargo test could not build", compiler_excerpt(&output)),
                ),
                outcome: TestOutcome::BuildFailed,
            }
        }
    }
}

#[async_trait]
impl Validator for CodeTest {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        self.check(candidate, task).await
    }
}

/// §7.8: both built-in checks for one candidate, `(code-compile, code-test)`, from as few
/// builds as the evidence allows. `cargo test` runs first; when it got as far as running
/// the harness (every test passed, or some failed) the candidate demonstrably compiled, so
/// `code-compile` is `Passed` without a second build. Only when the test build failed — where
/// the fault may sit in the test code rather than the candidate — or never finished does the
/// separate `cargo check` run to give the compile check its own answer.
pub async fn compile_and_test(
    compile: CodeCompile,
    test: CodeTest,
    candidate: &Candidate,
    task: &Task,
) -> (ValidationCheck, ValidationCheck) {
    let run = test.run(candidate, task).await;
    let compiled = match run.outcome {
        TestOutcome::Passed | TestOutcome::TestsFailed => check(
            CodeCompile::NAME,
            CheckStatus::Passed,
            "implied by code-test: the candidate built under cargo test",
        ),
        TestOutcome::NotRun | TestOutcome::BuildFailed | TestOutcome::Unfinished => {
            compile.check(candidate, task).await
        }
    };
    (compiled, run.check)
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
    let lines: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|line| line.contains("test result:"))
        .collect();
    lines
        .iter()
        .rev()
        .find(|line| !line.contains("0 passed; 0 failed"))
        .or_else(|| lines.last())
        .map(|line| (*line).to_string())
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

/// The compiler output from the first real error on, clipped to [`MAX_DETAIL_BYTES`].
/// Cargo's closing `could not compile` / `aborting` lines carry no information and are not
/// a starting point.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn compiler_excerpt(output: &str) -> Option<String> {
    let clean = strip_ansi(output);
    let mut offset = 0;
    for line in clean.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let is_error = trimmed.starts_with("error[") || trimmed.starts_with("error:");
        let is_noise = trimmed.starts_with("error: could not compile")
            || trimmed.starts_with("error: aborting")
            || trimmed.starts_with("error: process didn't exit successfully");
        if is_error && !is_noise {
            return Some(clip(clean[offset..].trim(), MAX_DETAIL_BYTES));
        }
        offset += line.len();
    }
    None
}

/// The `panicked at` lines of failed tests with the message line that follows each.
fn panic_excerpt(output: &str) -> Option<String> {
    let clean = strip_ansi(output);
    let lines: Vec<&str> = clean.lines().collect();
    let mut picked = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.contains("panicked at") {
            picked.push(line.trim());
            if let Some(next) = lines.get(index + 1) {
                if !next.trim().is_empty() {
                    picked.push(next.trim());
                }
            }
        }
    }
    (!picked.is_empty()).then(|| clip(&picked.join("\n"), MAX_DETAIL_BYTES))
}

fn with_excerpt(headline: &str, excerpt: Option<String>) -> String {
    match excerpt {
        Some(excerpt) => format!("{headline}\n{excerpt}"),
        None => headline.to_string(),
    }
}

/// `text` cut to at most `max` bytes on a character boundary, marked when cut.
fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// How a validator's child process ended.
enum Outcome {
    /// The process exited; `output` is its captured stdout followed by its stderr.
    Exited { success: bool, output: String },
    /// It never finished: could not start, or the timeout killed it.
    Unfinished(String),
}

/// Reads at most [`MAX_CAPTURE_BYTES`] of a stream and drains the rest.
async fn read_capped<R: AsyncRead + Unpin>(stream: Option<R>) -> Vec<u8> {
    let Some(mut stream) = stream else {
        return Vec::new();
    };
    let mut kept = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = MAX_CAPTURE_BYTES.saturating_sub(kept.len());
                kept.extend_from_slice(&buffer[..read.min(room)]);
            }
        }
    }
    kept
}

/// §7.8: `timeout_seconds` bounds the child process; a timeout kills it — and the
/// container, which outlives the client that started it — and reports it unfinished.
async fn run_with_timeout(command: Command, timeout: Duration, container: Option<&str>) -> Outcome {
    run_with_timeout_and_input(command, None, timeout, container).await
}

async fn run_with_timeout_and_input(
    mut command: Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    container: Option<&str>,
) -> Outcome {
    if stdin_bytes.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return Outcome::Unfinished(format!("could not start: {err}")),
    };
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let finished = tokio::time::timeout(timeout, async {
        tokio::join!(
            async {
                if let (Some(bytes), Some(mut pipe)) = (stdin_bytes, stdin.take()) {
                    let _ = pipe.write_all(bytes).await;
                }
            },
            read_capped(stdout),
            read_capped(stderr),
            child.wait()
        )
    })
    .await;
    match finished {
        Ok(((), stdout, stderr, Ok(status))) => {
            let mut output = String::from_utf8_lossy(&stdout).into_owned();
            output.push_str(&String::from_utf8_lossy(&stderr));
            Outcome::Exited {
                success: status.success(),
                output,
            }
        }
        Ok(((), _, _, Err(err))) => Outcome::Unfinished(format!("wait failed: {err}")),
        Err(_) => {
            let _ = child.kill().await;
            if let Some(name) = container {
                let _ = Command::new("docker")
                    .args(["rm", "--force", name])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
            Outcome::Unfinished(format!("timed out after {}s", timeout.as_secs()))
        }
    }
}

/// Built-in `command` validator: runs an external executable (`[validators].command`)
/// directly (never via shell) with the candidate materialized to `CONVERGE_CANDIDATE_FILE`
/// and piped to `stdin`. Under `SandboxMode::Container`, executes inside a hardened
/// network-less Docker container (`[validators].command_image` or [`SANDBOX_IMAGE`]).
/// Exit 0 → `Passed`, non-zero → `Failed`, spawn/timeout → `Error`.
#[derive(Debug, Clone)]
pub struct CommandValidator {
    pub command: Vec<String>,
    pub timeout: Duration,
    pub sandbox: SandboxMode,
    pub image: Option<String>,
}

impl CommandValidator {
    pub const NAME: &'static str = "command";

    #[must_use]
    pub fn new(command: Vec<String>, timeout: Duration) -> Self {
        Self {
            command,
            timeout,
            sandbox: SandboxMode::None,
            image: None,
        }
    }

    #[must_use]
    pub fn with_sandbox(mut self, sandbox: SandboxMode) -> Self {
        self.sandbox = sandbox;
        self
    }

    #[must_use]
    pub fn with_image(mut self, image: Option<String>) -> Self {
        self.image = image;
        self
    }

    pub async fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        let Some((program, args)) = self.command.split_first() else {
            return check(
                Self::NAME,
                CheckStatus::Error,
                "command validator requires non-empty [validators].command",
            );
        };
        if program.trim().is_empty() {
            return check(
                Self::NAME,
                CheckStatus::Error,
                "command validator requires non-empty [validators].command[0]",
            );
        }
        let payload = if task.task_type == TaskType::Code {
            extract_code(&candidate.content)
        } else {
            candidate.content.as_str()
        };
        let task_type_name = match task.task_type {
            TaskType::Code => "code",
            TaskType::Generation => "generation",
            TaskType::Analysis => "analysis",
            TaskType::Classification => "classification",
            TaskType::Reasoning => "reasoning",
            TaskType::General => "general",
        };

        let outcome = match self.sandbox {
            SandboxMode::None => {
                let file_path =
                    std::env::temp_dir().join(format!("converge-cmd-{}.txt", Uuid::new_v4()));
                if let Err(err) = fs::write(&file_path, payload) {
                    return check(
                        Self::NAME,
                        CheckStatus::Error,
                        &format!("failed to materialize candidate file: {err}"),
                    );
                }
                let mut cmd = Command::new(program);
                cmd.args(args)
                    .env("CONVERGE_CANDIDATE_FILE", &file_path)
                    .env("CONVERGE_TASK_TYPE", task_type_name);
                let out =
                    run_with_timeout_and_input(cmd, Some(payload.as_bytes()), self.timeout, None)
                        .await;
                let _ = fs::remove_file(&file_path);
                out
            }
            SandboxMode::Container => {
                let directory =
                    std::env::temp_dir().join(format!("converge-cmd-{}", Uuid::new_v4()));
                if fs::create_dir_all(&directory).is_err()
                    || fs::write(directory.join("candidate.txt"), payload).is_err()
                {
                    let _ = fs::remove_dir_all(&directory);
                    return check(
                        Self::NAME,
                        CheckStatus::Error,
                        "failed to materialize candidate sandbox directory",
                    );
                }
                let image = self
                    .image
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(SANDBOX_IMAGE);
                if let Err(err) = validate_command_image(image) {
                    let _ = fs::remove_dir_all(&directory);
                    return check(Self::NAME, CheckStatus::Error, &err);
                }
                let (cmd, container_name) =
                    container_user_command(&directory, image, program, args, task_type_name);
                let out = run_with_timeout_and_input(
                    cmd,
                    Some(payload.as_bytes()),
                    self.timeout,
                    Some(container_name.as_str()),
                )
                .await;
                let _ = fs::remove_dir_all(&directory);
                out
            }
        };

        match outcome {
            Outcome::Exited { success: true, .. } => {
                check(Self::NAME, CheckStatus::Passed, "command exited 0")
            }
            Outcome::Exited {
                success: false,
                output,
            } => {
                let trimmed = output.trim();
                let excerpt = (!trimmed.is_empty()).then(|| clip(trimmed, MAX_DETAIL_BYTES));
                check(
                    Self::NAME,
                    CheckStatus::Failed,
                    &with_excerpt("command exited non-zero", excerpt),
                )
            }
            Outcome::Unfinished(reason) => check(
                Self::NAME,
                CheckStatus::Error,
                &format!("command did not finish: {reason}"),
            ),
        }
    }
}

#[async_trait]
impl Validator for CommandValidator {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        self.check(candidate, task).await
    }
}

/// Built-in `json-schema` validator: validates JSON candidate output (raw or fenced)
/// against a fixed schema or a JSON Schema object in `task.expected_output`.
#[derive(Debug, Clone, Default)]
pub struct JsonSchemaValidator {
    pub schema: Option<Value>,
}

impl JsonSchemaValidator {
    pub const NAME: &'static str = "json-schema";

    #[must_use]
    pub fn new() -> Self {
        Self { schema: None }
    }

    #[must_use]
    pub fn with_schema(schema: Value) -> Self {
        Self {
            schema: Some(schema),
        }
    }

    #[must_use]
    pub fn check(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        let owned_schema;
        let schema = if let Some(schema) = &self.schema {
            schema
        } else {
            let Some(parsed) = task_schema(task) else {
                return check(
                    Self::NAME,
                    CheckStatus::Skipped,
                    "task.expected_output has no JSON Schema keywords",
                );
            };
            owned_schema = parsed;
            &owned_schema
        };
        if let Err(err) = check_schema_shape(schema, "$") {
            return check(Self::NAME, CheckStatus::Error, &err.to_string());
        }

        let candidate_json: Value = match parse_candidate_json(&candidate.content) {
            Ok(value) => value,
            Err(err) => {
                return check(
                    Self::NAME,
                    CheckStatus::Failed,
                    &format!("invalid JSON: {err}"),
                );
            }
        };

        let mut errors = Vec::new();
        validate_json_value(&candidate_json, schema, "$", &mut errors);
        if errors.is_empty() {
            check(Self::NAME, CheckStatus::Passed, "matches JSON schema")
        } else {
            let shown = errors.into_iter().take(5).collect::<Vec<_>>().join("; ");
            check(
                Self::NAME,
                CheckStatus::Failed,
                &clip(
                    &format!("schema validation failed: {shown}"),
                    MAX_DETAIL_BYTES,
                ),
            )
        }
    }
}

#[async_trait]
impl Validator for JsonSchemaValidator {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn validate(&self, candidate: &Candidate, task: &Task) -> ValidationCheck {
        self.check(candidate, task)
    }
}

/// Whether `text` holds a JSON Schema object rather than a reference answer: the
/// `expected_output` of a task may be either, and only the latter is ground truth for
/// the online profile update (§3.1, C2).
#[must_use]
pub fn is_json_schema(text: &str) -> bool {
    serde_json::from_str::<Value>(extract_json_slice(text))
        .ok()
        .is_some_and(|value| has_schema_keywords(&value))
}

fn has_schema_keywords(value: &Value) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.keys().any(|key| {
            schema_keyword(key).is_some_and(|kind| !matches!(kind, SchemaKeyword::Annotation))
                || matches!(
                    key.as_str(),
                    "const"
                        | "$ref"
                        | "$defs"
                        | "definitions"
                        | "pattern"
                        | "patternProperties"
                        | "format"
                        | "multipleOf"
                        | "prefixItems"
                        | "contains"
                        | "if"
                        | "then"
                        | "else"
                        | "dependentRequired"
                        | "dependentSchemas"
                        | "propertyNames"
                        | "unevaluatedProperties"
                        | "unevaluatedItems"
                        | "$dynamicRef"
                        | "dependencies"
                        | "additionalItems"
                        | "maxContains"
                        | "minContains"
                        | "contentSchema"
                        | "contentEncoding"
                        | "contentMediaType"
                )
        })
    })
}

fn task_schema(task: &Task) -> Option<Value> {
    let raw = task.expected_output.as_deref()?;
    let parsed = serde_json::from_str(extract_json_slice(raw)).ok()?;
    has_schema_keywords(&parsed).then_some(parsed)
}

pub(crate) fn check_task_schema(task: &Task) -> Result<(), ConvergeError> {
    if let Some(schema) = task_schema(task) {
        check_schema_shape(&schema, "$")?;
    }
    Ok(())
}

/// Checks that an explicitly supplied schema uses the keywords supported by Converge.
pub fn validate_json_schema(schema: &Value) -> Result<(), ConvergeError> {
    if !schema.is_object() {
        return Err(ConvergeError::Config(
            "schema must be a JSON object".to_owned(),
        ));
    }
    check_schema_shape(schema, "$")?;
    if !has_schema_keywords(schema) {
        return Err(ConvergeError::Config(
            "schema has no JSON Schema keywords".to_owned(),
        ));
    }
    Ok(())
}

enum SchemaKeyword {
    Annotation,
    Dialect,
    Type,
    Strings,
    Number,
    Count,
    Boolean,
    Values,
    Properties,
    Schema,
    Schemas,
}

fn schema_keyword(key: &str) -> Option<SchemaKeyword> {
    use SchemaKeyword::*;
    Some(match key {
        "$schema" => Dialect,
        "$id" | "$comment" | "title" | "description" | "default" | "examples" | "readOnly"
        | "writeOnly" | "deprecated" | "const" => Annotation,
        "type" => Type,
        "required" => Strings,
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => Number,
        "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties" | "maxProperties" => {
            Count
        }
        "uniqueItems" => Boolean,
        "enum" => Values,
        "properties" => Properties,
        "items" | "additionalProperties" | "not" => Schema,
        "allOf" | "anyOf" | "oneOf" => Schemas,
        _ => return None,
    })
}

fn check_schema_shape(schema: &Value, path: &str) -> Result<(), ConvergeError> {
    if schema.is_boolean() {
        return Ok(());
    }
    let object = schema.as_object().ok_or_else(|| {
        ConvergeError::Config(format!("{path}: expected a schema object or boolean"))
    })?;
    for (key, value) in object {
        use SchemaKeyword::*;
        let child = format!("{path}.{key}");
        let valid_type = |value: &Value| {
            matches!(
                value.as_str(),
                Some("object" | "array" | "string" | "boolean" | "null" | "number" | "integer")
            )
        };
        let valid = match schema_keyword(key) {
            None => {
                return Err(ConvergeError::Config(format!(
                    "{child}: unsupported JSON Schema keyword"
                )));
            }
            Some(Annotation) => true,
            Some(Dialect) => value.as_str().is_some_and(|uri| {
                matches!(
                    uri.trim_end_matches('#'),
                    "https://json-schema.org/draft/2020-12/schema"
                        | "https://json-schema.org/draft/2019-09/schema"
                        | "http://json-schema.org/draft-07/schema"
                        | "https://json-schema.org/draft-07/schema"
                )
            }),
            Some(Type) => {
                valid_type(value)
                    || value
                        .as_array()
                        .is_some_and(|types| !types.is_empty() && types.iter().all(valid_type))
            }
            Some(Strings) => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            Some(Number) => value.is_number(),
            Some(Count) => value.as_u64().is_some(),
            Some(Boolean) => value.is_boolean(),
            Some(Values) => value.as_array().is_some_and(|items| !items.is_empty()),
            Some(Properties) => {
                if let Some(properties) = value.as_object() {
                    for (name, sub) in properties {
                        check_schema_shape(sub, &format!("{child}.{name}"))?;
                    }
                    true
                } else {
                    false
                }
            }
            Some(Schema) => {
                check_schema_shape(value, &child)?;
                true
            }
            Some(Schemas) => {
                if let Some(items) = value.as_array().filter(|items| !items.is_empty()) {
                    for (index, sub) in items.iter().enumerate() {
                        check_schema_shape(sub, &format!("{child}[{index}]"))?;
                    }
                    true
                } else {
                    false
                }
            }
        };
        if !valid {
            return Err(ConvergeError::Config(format!(
                "{child}: invalid JSON Schema keyword value"
            )));
        }
    }
    Ok(())
}

fn extract_json_slice(content: &str) -> &str {
    let blocks = fenced_blocks(content);
    let json_blocks: Vec<&Fence<'_>> = blocks
        .iter()
        .filter(|fence| {
            fence
                .lang
                .split([' ', ','])
                .next()
                .unwrap_or("")
                .eq_ignore_ascii_case("json")
        })
        .collect();
    if let Some(best) = json_blocks
        .iter()
        .rev()
        .max_by_key(|fence| fence.body.trim().len())
    {
        return best.body.trim();
    }
    let untagged: Vec<&Fence<'_>> = blocks
        .iter()
        .filter(|fence| fence.lang.is_empty())
        .collect();
    if let Some(best) = untagged
        .iter()
        .rev()
        .max_by_key(|fence| fence.body.trim().len())
    {
        return best.body.trim();
    }
    content.trim()
}

fn parse_candidate_json(content: &str) -> Result<Value, serde_json::Error> {
    let trimmed = content.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return Ok(value);
    }
    let extracted = extract_json_slice(content);
    serde_json::from_str::<Value>(extracted)
}

fn json_type_matches(value: &Value, expected: &str) -> bool {
    match expected {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value
                    .as_f64()
                    .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
        }
        _ => true,
    }
}

fn validate_json_value(value: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    if schema.as_bool() == Some(false) {
        errors.push(format!("{path}: rejected by a false schema"));
    }
    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(expected_type) = obj.get("type") {
        let matched = match expected_type {
            Value::String(kind) => json_type_matches(value, kind),
            Value::Array(kinds) => kinds
                .iter()
                .filter_map(Value::as_str)
                .any(|kind| json_type_matches(value, kind)),
            _ => true,
        };
        if !matched {
            errors.push(format!("{path}: expected type {expected_type}"));
            return;
        }
    }

    if let Some(constant) = obj.get("const") {
        if value != constant {
            errors.push(format!("{path}: expected constant {constant}"));
        }
    }

    if let Some(Value::Array(variants)) = obj.get("enum") {
        if !variants.iter().any(|variant| variant == value) {
            errors.push(format!("{path}: value is not one of enum variants"));
        }
    }

    if let Some(s) = value.as_str() {
        let len = s.chars().count() as u64;
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
            if len < min {
                errors.push(format!("{path}: string length {len} < minLength {min}"));
            }
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
            if len > max {
                errors.push(format!("{path}: string length {len} > maxLength {max}"));
            }
        }
    }

    if let Some(num) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
            if num < min {
                errors.push(format!("{path}: {num} < minimum {min}"));
            }
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
            if num > max {
                errors.push(format!("{path}: {num} > maximum {max}"));
            }
        }
        if let Some(min) = obj.get("exclusiveMinimum").and_then(Value::as_f64) {
            if num <= min {
                errors.push(format!("{path}: {num} <= exclusiveMinimum {min}"));
            }
        }
        if let Some(max) = obj.get("exclusiveMaximum").and_then(Value::as_f64) {
            if num >= max {
                errors.push(format!("{path}: {num} >= exclusiveMaximum {max}"));
            }
        }
    }

    if let Some(map) = value.as_object() {
        if let Some(Value::Array(required)) = obj.get("required") {
            for key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(key) {
                    errors.push(format!("{path}: missing required property `{key}`"));
                }
            }
        }
        let prop_count = map.len() as u64;
        if let Some(min) = obj.get("minProperties").and_then(Value::as_u64) {
            if prop_count < min {
                errors.push(format!(
                    "{path}: {prop_count} properties < minProperties {min}"
                ));
            }
        }
        if let Some(max) = obj.get("maxProperties").and_then(Value::as_u64) {
            if prop_count > max {
                errors.push(format!(
                    "{path}: {prop_count} properties > maxProperties {max}"
                ));
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        let additional = obj.get("additionalProperties");
        for (key, val) in map {
            let child_path = format!("{path}.{key}");
            if let Some(sub) = props.and_then(|p| p.get(key)) {
                validate_json_value(val, sub, &child_path, errors);
            } else if let Some(extra) = additional {
                match extra {
                    Value::Bool(false) => {
                        errors.push(format!("{child_path}: additional property is not allowed"));
                    }
                    Value::Object(_) => validate_json_value(val, extra, &child_path, errors),
                    _ => {}
                }
            }
        }
    }

    if let Some(items) = value.as_array() {
        let len = items.len() as u64;
        if let Some(min) = obj.get("minItems").and_then(Value::as_u64) {
            if len < min {
                errors.push(format!("{path}: {len} items < minItems {min}"));
            }
        }
        if let Some(max) = obj.get("maxItems").and_then(Value::as_u64) {
            if len > max {
                errors.push(format!("{path}: {len} items > maxItems {max}"));
            }
        }
        if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            let mut seen = BTreeSet::new();
            for (idx, item) in items.iter().enumerate() {
                if let Ok(key) = serde_json::to_string(item) {
                    if !seen.insert(key) {
                        errors.push(format!(
                            "{path}[{idx}]: duplicate item violates uniqueItems"
                        ));
                    }
                }
            }
        }
        if let Some(item_schema) = obj.get("items") {
            for (idx, item) in items.iter().enumerate() {
                validate_json_value(item, item_schema, &format!("{path}[{idx}]"), errors);
            }
        }
    }

    if let Some(Value::Array(all_of)) = obj.get("allOf") {
        for sub in all_of {
            validate_json_value(value, sub, path, errors);
        }
    }
    if let Some(Value::Array(any_of)) = obj.get("anyOf") {
        let ok = any_of.iter().any(|sub| {
            let mut probe = Vec::new();
            validate_json_value(value, sub, path, &mut probe);
            probe.is_empty()
        });
        if !ok {
            errors.push(format!("{path}: did not match anyOf"));
        }
    }
    if let Some(Value::Array(one_of)) = obj.get("oneOf") {
        let matches = one_of
            .iter()
            .filter(|sub| {
                let mut probe = Vec::new();
                validate_json_value(value, sub, path, &mut probe);
                probe.is_empty()
            })
            .count();
        if matches != 1 {
            errors.push(format!(
                "{path}: matched {matches} branches of oneOf, expected 1"
            ));
        }
    }
    if let Some(not_schema) = obj.get("not") {
        let mut probe = Vec::new();
        validate_json_value(value, not_schema, path, &mut probe);
        if probe.is_empty() {
            errors.push(format!("{path}: matched forbidden `not` schema"));
        }
    }
}

/// Rejects empty container image names, flag-like values starting with `-`, or
/// whitespace/control characters that could inject arguments or break `docker run`.
pub(crate) fn validate_command_image(image: &str) -> Result<(), String> {
    let trimmed = image.trim();
    if trimmed.is_empty() {
        return Err("command_image must not be empty".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!("command_image `{trimmed}` must not start with `-`"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "command_image `{trimmed}` must not contain whitespace or control characters"
        ));
    }
    Ok(())
}

/// Hardened `docker run` for the `command` validator: mounts the candidate directory
/// read-only at `/work`, exposes `/work/candidate.txt` via `CONVERGE_CANDIDATE_FILE`,
/// keeps `-i` open for `stdin` piping, and enforces network/CPU/memory/PID isolation.
fn container_user_command(
    directory: &Path,
    image: &str,
    program: &str,
    args: &[String],
    task_type: &str,
) -> (Command, String) {
    let name = format!("converge-cmd-{}", Uuid::new_v4());
    let mut command = Command::new("docker");
    command.args(["run", "--rm", "-i", "--name", &name, "--network", "none"]);
    command.args(["--read-only", "--tmpfs", "/tmp:exec,mode=1777"]);
    command.args([
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges:true",
    ]);
    command.args(["--user", &owner(directory)]);
    command.args(["--cpus", "1", "--memory", "256m", "--pids-limit", "128"]);
    command.args(["-e", "CONVERGE_CANDIDATE_FILE=/work/candidate.txt"]);
    command.args(["-e", &format!("CONVERGE_TASK_TYPE={task_type}")]);
    command.args(["-v"]);
    command.arg(format!("{}:/work:ro", directory.display()));
    command.args(["-w", "/work", image, program]);
    command.args(args);
    (command, name)
}

fn host_cargo_command(directory: &Path) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(directory)
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_TARGET_DIR");
    command
}

/// Hardened `docker run` for `code-test`: mounts `/tmp` with `exec` so compiled test
/// binaries can run inside the read-only container.
fn container_test_command(directory: &Path) -> (Command, String) {
    let name = format!("converge-test-{}", Uuid::new_v4());
    let mut command = Command::new("docker");
    command.args(["run", "--rm", "--name", &name, "--network", "none"]);
    command.args(["--read-only", "--tmpfs", "/tmp:exec,mode=1777"]);
    command.args([
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges:true",
    ]);
    command.args(["--user", &owner(directory)]);
    command.args(["--cpus", "1", "--memory", "512m", "--pids-limit", "128"]);
    command.args(["-e", "HOME=/work", "-e", "CARGO_HOME=/work/.cargo"]);
    command.args(["-v"]);
    command.arg(format!("{}:/work", directory.display()));
    command.args([
        "-w",
        "/work",
        SANDBOX_IMAGE,
        "cargo",
        "test",
        "--offline",
        "--color",
        "never",
    ]);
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
    command.args([
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges:true",
    ]);
    command.args(["--user", &owner(directory)]);
    command.args(["--cpus", "1", "--memory", "256m", "--pids-limit", "128"]);
    // §7.8: cargo writes only inside the mount, which is the one writable place it owns. The
    // image sets a read-only `CARGO_HOME`, so it has to be moved; the target directory already
    // follows the working directory and needs no variable of its own.
    command.args(["-e", "HOME=/work", "-e", "CARGO_HOME=/work/.cargo"]);
    command.args(["-v"]);
    command.arg(format!("{}:/work", directory.display()));
    command.args([
        "-w",
        "/work",
        SANDBOX_IMAGE,
        "cargo",
        "check",
        "--offline",
        "--color",
        "never",
    ]);
    (command, name)
}

/// The user the build runs as: the mount's owner, so it needs no rights beyond writing there.
#[cfg(unix)]
fn owner(directory: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(directory).map_or_else(
        |_| NOBODY.to_string(),
        |metadata| {
            if metadata.uid() == 0 {
                NOBODY.to_string()
            } else {
                format!("{}:{}", metadata.uid(), metadata.gid())
            }
        },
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
#[must_use]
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

    /// Only a JSON object with schema keywords is a schema; a reference answer is not.
    #[test]
    fn is_json_schema_separates_schemas_from_reference_answers() {
        assert!(is_json_schema(r#"{"type":"object"}"#));
        assert!(is_json_schema("```json\n{\"type\":\"string\"}\n```"));
        assert!(!is_json_schema(r#"{"answer":4}"#));
        assert!(!is_json_schema(r#"{"title":"A reference answer"}"#));
        assert!(!is_json_schema("1,234.50"));
    }

    #[test]
    fn schema_shape_rejects_unknown_nested_assertions_and_malformed_types() {
        let schema = serde_json::json!({"properties": {"name": {"pattern": "^A"}}});
        let error = validate_json_schema(&schema).unwrap_err();
        assert!(error.to_string().contains("$.properties.name.pattern"));
        let validator = JsonSchemaValidator::with_schema(schema);
        let check = validator.check(&candidate(r#"{"name":"B"}"#), &task(TaskType::Generation));
        assert_eq!(check.status, CheckStatus::Error);
        assert!(validate_json_schema(&serde_json::json!({"type":"str"})).is_err());

        let validator = JsonSchemaValidator::with_schema(serde_json::json!({"items": false}));
        let check = validator.check(&candidate("[1]"), &task(TaskType::Generation));
        assert_eq!(check.status, CheckStatus::Failed);
    }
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

    /// Drives one async check to completion on a fresh runtime with the IO driver that
    /// `tokio::process` needs.
    fn block<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime")
            .block_on(future)
    }

    fn compile_now(candidate: &Candidate, task: &Task) -> ValidationCheck {
        block(compiler().check(candidate, task))
    }

    fn test_now(runner: &CodeTest, candidate: &Candidate, task: &Task) -> ValidationCheck {
        block(runner.check(candidate, task))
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
            .as_std()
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
        let ok = compile_now(
            &candidate("pub fn add(left: u8, right: u8) -> u8 { left + right }"),
            &task(TaskType::Code),
        );
        assert_eq!(ok.status, CheckStatus::Passed);
        assert_eq!(ok.name, "code-compile");

        let fenced = compile_now(
            &candidate("```rust\npub fn add(left: u8, right: u8) -> u8 { left + right }\n```"),
            &task(TaskType::Code),
        );
        assert_eq!(fenced.status, CheckStatus::Passed);

        let broken = compile_now(&candidate("pub fn add( {"), &task(TaskType::Code));
        assert_eq!(broken.status, CheckStatus::Failed);

        let skipped = compile_now(&candidate("pub fn add() {}"), &task(TaskType::Generation));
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
            .as_std()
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
        let pass_inline = test_now(
            &runner,
            &candidate(
                "pub fn add(a: u8, b: u8) -> u8 { a + b }\n\
                 #[cfg(test)] mod tests { use super::*; #[test] fn t() { assert_eq!(add(2, 3), 5); } }",
            ),
            &task(TaskType::Code),
        );
        assert_eq!(pass_inline.status, CheckStatus::Passed);
        assert_eq!(pass_inline.name, "code-test");
        assert!(pass_inline.details.contains("test result:"));

        let fail_inline = test_now(
            &runner,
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
        let pass_ext = test_now(
            &runner,
            &candidate("```rust\npub fn add(a: u8, b: u8) -> u8 { a + b }\n```"),
            &ext_task,
        );
        assert_eq!(pass_ext.status, CheckStatus::Passed);

        let fail_ext = test_now(
            &runner,
            &candidate("pub fn add(a: u8, b: u8) -> u8 { a * b }"),
            &ext_task,
        );
        assert_eq!(fail_ext.status, CheckStatus::Failed);

        let broken = test_now(&runner, &candidate("pub fn add( {"), &task(TaskType::Code));
        assert_eq!(broken.status, CheckStatus::Failed);

        let no_tests = test_now(
            &runner,
            &candidate("pub fn add(a: u8, b: u8) -> u8 { a + b }"),
            &task(TaskType::Code),
        );
        assert_eq!(no_tests.status, CheckStatus::Skipped);
        assert!(no_tests.details.contains("0 tests"));

        let skipped = test_now(&runner, &candidate("hello"), &task(TaskType::Generation));
        assert_eq!(skipped.status, CheckStatus::Skipped);
    }

    /// A rust-tagged block beats an untagged one, the longest block wins among equals, a
    /// truncated (unclosed) fence still yields its body, and plain text is kept verbatim.
    #[test]
    fn extract_code_prefers_the_longest_rust_block() {
        let example_first = "Usage:\n```rust\nlet x = add(1, 2);\n```\nImplementation:\n```rust\npub fn add(a: u8, b: u8) -> u8 {\n    a + b\n}\n```\n";
        assert_eq!(
            extract_code(example_first),
            "pub fn add(a: u8, b: u8) -> u8 {\n    a + b\n}"
        );

        let tagged_wins = "```\nsome shell output that is much longer than the code\n```\n```rs\nfn f() {}\n```\n";
        assert_eq!(extract_code(tagged_wins), "fn f() {}");

        let truncated = "Here you go:\n```rust\npub fn add(a: u8, b: u8) -> u8 { a + b }\n";
        assert_eq!(
            extract_code(truncated),
            "pub fn add(a: u8, b: u8) -> u8 { a + b }"
        );

        let inline = "Here: ```rust\npub fn x() {}\n```";
        assert_eq!(extract_code(inline), "pub fn x() {}");

        let plain = "pub fn x() {}";
        assert_eq!(extract_code(plain), plain);
    }

    /// A failed compile keeps the first compiler error, not cargo's closing noise.
    #[test]
    fn compiler_excerpt_starts_at_the_first_real_error() {
        let output = "   Compiling candidate v0.0.0\nerror[E0425]: cannot find value `y` in this scope\n --> src/lib.rs:1:30\n  |\nerror: could not compile `candidate` (lib) due to 1 previous error\n";
        let excerpt = compiler_excerpt(output).unwrap();
        assert!(excerpt.starts_with("error[E0425]"), "{excerpt}");
        assert!(compiler_excerpt("error: could not compile `x`\n").is_none());

        let long = format!("error: boom\n{}", "é".repeat(MAX_DETAIL_BYTES));
        let clipped = compiler_excerpt(&long).unwrap();
        assert!(clipped.len() <= MAX_DETAIL_BYTES + '…'.len_utf8());
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn compiler_excerpt_strips_ansi_color_sequences() {
        let colored = "\x1b[1m\x1b[38;5;9merror[E0425]\x1b[0m: \x1b[1mcannot find value `missing` in this scope\x1b[0m\n \x1b[36m-->\x1b[0m src/lib.rs:1:30\n";
        let excerpt = compiler_excerpt(colored).unwrap();
        assert!(
            excerpt.starts_with("error[E0425]: cannot find value `missing`"),
            "{excerpt}"
        );
        assert!(!excerpt.contains('\x1b'), "{excerpt}");
    }

    /// The failure details name the cause: the compiler error for a broken build, the panic
    /// for a failing test.
    #[test]
    fn failed_checks_carry_the_reason() {
        let broken = compile_now(
            &candidate("pub fn add(a: u8) -> u8 { a + missing }"),
            &task(TaskType::Code),
        );
        assert_eq!(broken.status, CheckStatus::Failed);
        assert!(broken.details.contains("missing"), "{}", broken.details);

        let runner = CodeTest {
            sandbox: SandboxMode::None,
            timeout: Duration::from_secs(60),
        };
        let failing = test_now(
            &runner,
            &candidate(
                "pub fn add(a: u8, b: u8) -> u8 { a - b }\n\
                 #[cfg(test)] mod tests { use super::*; #[test] fn t() { assert_eq!(add(3, 2), 5, \"sum\"); } }",
            ),
            &task(TaskType::Code),
        );
        assert_eq!(failing.status, CheckStatus::Failed);
        assert!(
            failing.details.contains("panicked at"),
            "{}",
            failing.details
        );
    }

    /// One build serves both checks when the tests ran; a broken build still gets its own
    /// `cargo check` verdict; a non-`Code` task skips both.
    #[test]
    fn compile_and_test_reuses_the_test_build() {
        let runner = CodeTest {
            sandbox: SandboxMode::None,
            timeout: Duration::from_secs(60),
        };
        let passing = candidate(
            "pub fn add(a: u8, b: u8) -> u8 { a + b }\n\
             #[cfg(test)] mod tests { use super::*; #[test] fn t() { assert_eq!(add(2, 3), 5); } }",
        );
        let (compiled, tested) = block(compile_and_test(
            compiler(),
            runner,
            &passing,
            &task(TaskType::Code),
        ));
        assert_eq!(compiled.status, CheckStatus::Passed);
        assert!(compiled.details.contains("implied by code-test"));
        assert_eq!(tested.status, CheckStatus::Passed);

        let broken = candidate("pub fn add( {");
        let (compiled, tested) = block(compile_and_test(
            compiler(),
            runner,
            &broken,
            &task(TaskType::Code),
        ));
        assert_eq!(compiled.status, CheckStatus::Failed);
        assert!(compiled.details.starts_with("cargo check exited non-zero"));
        assert_eq!(tested.status, CheckStatus::Failed);

        let (compiled, tested) = block(compile_and_test(
            compiler(),
            runner,
            &passing,
            &task(TaskType::Generation),
        ));
        assert_eq!(compiled.status, CheckStatus::Skipped);
        assert_eq!(tested.status, CheckStatus::Skipped);
    }

    /// A run past its timeout is killed and reported unfinished.
    #[test]
    fn a_child_past_its_timeout_is_unfinished() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let started = std::time::Instant::now();
        let outcome = block(run_with_timeout(command, Duration::from_millis(100), None));
        assert!(matches!(outcome, Outcome::Unfinished(ref reason) if reason.contains("timed out")));
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn command_validator_checks_stdin_file_failure_and_empty_config() {
        let empty = CommandValidator::new(Vec::new(), Duration::from_secs(5));
        let err = block(empty.check(&candidate("hi"), &task(TaskType::Generation)));
        assert_eq!(err.status, CheckStatus::Error);

        // Passes candidate via stdin (`grep -q`) and via `CONVERGE_CANDIDATE_FILE`.
        let stdin_pass = CommandValidator::new(
            vec!["grep".into(), "-q".into(), "needle".into()],
            Duration::from_secs(5),
        );
        let ok =
            block(stdin_pass.check(&candidate("contains needle"), &task(TaskType::Generation)));
        assert_eq!(ok.status, CheckStatus::Passed);

        let file_check = CommandValidator::new(
            vec![
                "sh".into(),
                "-c".into(),
                "test -f \"$CONVERGE_CANDIDATE_FILE\" && grep -q 'fn ok' \"$CONVERGE_CANDIDATE_FILE\"".into(),
            ],
            Duration::from_secs(5),
        );
        let code_ok = block(file_check.check(
            &candidate("```rust\npub fn ok() {}\n```"),
            &task(TaskType::Code),
        ));
        assert_eq!(code_ok.status, CheckStatus::Passed);

        let failing = CommandValidator::new(
            vec![
                "sh".into(),
                "-c".into(),
                "echo 'bad output' >&2; exit 2".into(),
            ],
            Duration::from_secs(5),
        );
        let fail = block(failing.check(&candidate("anything"), &task(TaskType::Generation)));
        assert_eq!(fail.status, CheckStatus::Failed);
        assert!(fail.details.contains("bad output"), "{}", fail.details);
    }

    #[test]
    fn command_validator_container_command_sets_sandbox_and_env() {
        let dir = Path::new("/tmp/converge-cmd-unit");
        let (cmd, name) = container_user_command(
            dir,
            "python:3.12-slim",
            "python3",
            &["-m".into(), "pytest".into()],
            "generation",
        );
        assert!(name.starts_with("converge-cmd-"));
        let args: Vec<&str> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert_eq!(cmd.as_std().get_program().to_str().unwrap(), "docker");
        assert!(args.contains(&"-i"), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["--network", "none"]));
        assert!(args.contains(&"--read-only"));
        assert!(args.contains(&"CONVERGE_CANDIDATE_FILE=/work/candidate.txt"));
        assert!(args.contains(&"CONVERGE_TASK_TYPE=generation"));
        assert!(args.contains(&"/tmp/converge-cmd-unit:/work:ro"));
        assert!(
            args.windows(4)
                .any(|w| w == ["python:3.12-slim", "python3", "-m", "pytest"]),
            "{args:?}"
        );
    }

    #[test]
    fn json_schema_validator_validates_objects_fences_and_skips_non_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["name", "count"],
            "additionalProperties": false,
            "properties": {
                "name": { "type": "string", "minLength": 2 },
                "count": { "type": "integer", "minimum": 1 },
                "tags": { "type": "array", "items": { "type": "string" }, "uniqueItems": true }
            }
        });
        let mut schema_task = task(TaskType::Generation);
        schema_task.expected_output = Some(schema.to_string());

        let validator = JsonSchemaValidator::new();
        assert_eq!(
            validator
                .check(
                    &candidate(
                        r#"```json
{"name":"ok","count":3,"tags":["a","b"]}
```"#
                    ),
                    &schema_task
                )
                .status,
            CheckStatus::Passed
        );

        let bad = validator.check(
            &candidate(r#"{"name":"x","count":0,"extra":true,"tags":["a","a"]}"#),
            &schema_task,
        );
        assert_eq!(bad.status, CheckStatus::Failed);
        assert!(bad.details.contains("minLength"), "{}", bad.details);

        let not_json = validator.check(&candidate("plain prose"), &schema_task);
        assert_eq!(not_json.status, CheckStatus::Failed);
        assert!(
            not_json.details.contains("invalid JSON"),
            "{}",
            not_json.details
        );

        assert_eq!(
            validator
                .check(&candidate("ok"), &task(TaskType::Generation))
                .status,
            CheckStatus::Skipped
        );
        let mut plain_expected = task(TaskType::Generation);
        plain_expected.expected_output = Some("reference text".to_string());
        assert_eq!(
            validator.check(&candidate("ok"), &plain_expected).status,
            CheckStatus::Skipped
        );
    }

    #[test]
    fn command_validator_handles_large_stdin_without_deadlock_and_hardens_containers() {
        let payload = "x".repeat(256 * 1024);
        let validator = CommandValidator::new(vec!["cat".into()], Duration::from_secs(5));
        let outcome = block(validator.check(&candidate(&payload), &task(TaskType::Generation)));
        assert_eq!(outcome.status, CheckStatus::Passed, "{}", outcome.details);

        assert!(validate_command_image("python:3.12-slim").is_ok());
        assert!(validate_command_image("-privileged").is_err());
        assert!(validate_command_image("python:3.12 sh").is_err());
        assert!(validate_command_image("   ").is_err());

        let (cmd, _) = container_user_command(
            Path::new("/tmp/converge-sec"),
            "python:3.12-slim",
            "python3",
            &[],
            "code",
        );
        let args: Vec<&str> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--security-opt", "no-new-privileges:true"])
        );
    }
}
