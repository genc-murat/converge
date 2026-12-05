//! Container `code` scorer (§15.1.12 "Skor"; task `PR-03`).
//!
//! The answer is written to the task's `target`, the task's own `tests` are added,
//! and the crate is compiled and run with `cargo test --offline` in the §7.8 image
//! (read-only root, no network). `score` is the fraction of `#[test]` functions
//! that pass; a compile error and a timeout are both `0`.
//!
//! Only this path produces a measurement; `--code-scorer mock` keeps the
//! `--provider mock` flow free of Docker (§15.1.11/4).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::dataset::{CodeBlock, Phase0Task};
use crate::summary::TaskScorer;

/// §7.8: the fixed sandbox image, pinned by digest to the workspace toolchain. The validator
/// carries the same pin (`converge-core`'s `SANDBOX_IMAGE`) and moves with it.
const IMAGE: &str =
    "rust:1.85-slim@sha256:9f841bbe9e7d8e37ceb96ed907265a3a0df7f44e3737d0b100e7907a679acb36";
/// A task that has not finished within this budget scores 0 (§15.1.12).
const TIMEOUT: Duration = Duration::from_secs(120);
/// Distinguishes concurrent compilations in the same process.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// `code` scorer backed by the §7.8 container.
#[derive(Debug, Default)]
pub struct ContainerScorer {
    /// `(task_id, answer) → score`: the arms share many identical answers, so
    /// one answer is compiled once per run.
    cache: Mutex<BTreeMap<(String, String), f64>>,
}

impl ContainerScorer {
    /// Refuses to start without a reachable daemon: every answer would score 0
    /// and the measurement would silently become the empty one.
    pub fn new() -> Result<Self, String> {
        let probe = Command::new("docker")
            .args(["version", "--format", "{{.Server.Version}}"])
            .output();
        match probe {
            Ok(output) if output.status.success() => Ok(Self::default()),
            Ok(output) => Err(format!(
                "docker daemon is not reachable for the code scorer (§7.8): {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(err) => Err(format!(
                "cannot run `docker` for the code scorer (§7.8): {err}"
            )),
        }
    }
}

impl TaskScorer for ContainerScorer {
    fn score(&self, task: &Phase0Task, answer: &str) -> f64 {
        let key = (task.task_id.clone(), answer.to_string());
        // Held across the run so a duplicate answer waits for the first compile
        // instead of starting a second one.
        let Ok(mut cache) = self.cache.lock() else {
            return measure(task, answer);
        };
        if let Some(score) = cache.get(&key) {
            return *score;
        }
        let score = measure(task, answer);
        cache.insert(key, score);
        score
    }
}

/// One container run: the share of passing tests, or `0` on any failure.
fn measure(task: &Phase0Task, answer: &str) -> f64 {
    // Rule 2 makes `code` mandatory for this family; a missing block is `0`.
    let Some(code) = task.code.as_ref() else {
        return 0.0;
    };
    let dir = workspace();
    let result = run_container(code, answer, &dir);
    if let Err(err) = fs::remove_dir_all(&dir) {
        eprintln!("note: could not remove {}: {err}", dir.display());
    }
    match result {
        Ok(output) => test_score(&output),
        Err(err) => {
            eprintln!("error: task {}: {err}; score 0 (§15.1.12)", task.task_id);
            0.0
        }
    }
}

/// `docker run` the task crate with cargo's output in a log inside it, so the
/// cleanup above removes both.
fn run_container(code: &CodeBlock, answer: &str, dir: &Path) -> io::Result<String> {
    materialize(code, answer, dir)?;
    let log_path = dir.join("cargo-test.log");
    let log = File::create(&log_path)?;
    let mount = format!("{}:/task:ro", dir.display());
    let mut child = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--read-only",
            // §7.8: rustc writes its intermediates to `TMPDIR`, which is `/tmp` unless the
            // image says otherwise; with only `/work` writable every answer would fail to
            // compile and score 0.
            "--tmpfs",
            "/tmp:exec,mode=1777",
            "--tmpfs",
            "/work:exec,mode=1777",
            "--user",
            "65534:65534",
            "-e",
            "HOME=/work",
            "-e",
            "CARGO_HOME=/work/.cargo",
            "-e",
            "CARGO_TARGET_DIR=/work/target",
            "-v",
            &mount,
            "-w",
            "/work",
            IMAGE,
            "sh",
            "-c",
            "cp -r /task/. . && cargo test --offline --color never",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;

    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                // This kills the client; `--rm` still removes the container when
                // it finishes on its own.
                child.kill()?;
                child.wait()?;
                eprintln!(
                    "note: {} timed out after {TIMEOUT:?}; score 0 (§15.1.12)",
                    code.target
                );
                return Ok(String::new());
            }
            Err(err) => return Err(err),
        }
    }
    fs::read_to_string(log_path)
}

/// `score = passed / total` over the tests cargo ran (§15.1.12). A reply with no
/// test line at all — a compile error, a timeout — is `0`; `ignored` counts as
/// neither passed nor run.
pub fn test_score(output: &str) -> f64 {
    let (mut passed, mut total) = (0u32, 0u32);
    for line in output.lines() {
        let Some(rest) = line.trim_start().strip_prefix("test ") else {
            continue;
        };
        // `test result: ok. …` has no verdict suffix and is skipped here.
        let Some((_, verdict)) = rest.rsplit_once("... ") else {
            continue;
        };
        match verdict.trim() {
            "ok" => {
                passed += 1;
                total += 1;
            }
            "FAILED" => total += 1,
            _ => {}
        }
    }
    if total == 0 {
        0.0
    } else {
        f64::from(passed) / f64::from(total)
    }
}

/// Extracts the first Markdown fenced code block when present; otherwise returns `answer` verbatim.
pub fn extract_code(answer: &str) -> &str {
    let Some(open) = answer.find("```") else {
        return answer;
    };
    let after_open = &answer[open + 3..];
    let Some(newline) = after_open.find('\n') else {
        return answer;
    };
    let body = &after_open[newline + 1..];
    let Some(close) = body.find("```") else {
        return answer;
    };
    body[..close].trim()
}

/// The task's crate, then the answer over `target`, then the task's tests.
fn materialize(code: &CodeBlock, answer: &str, dir: &Path) -> io::Result<()> {
    for file in &code.files {
        write(dir, &file.path, &file.content)?;
    }
    write(dir, &code.target, extract_code(answer))?;
    for test in &code.tests {
        write(dir, &test.path, &test.content)?;
    }
    Ok(())
}

fn write(dir: &Path, path: &str, content: &str) -> io::Result<()> {
    let path = dir.join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)
}

fn workspace() -> PathBuf {
    let next = NEXT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("converge-code-{}-{next}", std::process::id()));
    // A recycled pid can meet what a crashed run left behind; start empty.
    let _ = fs::remove_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::CodeFile;

    fn block() -> CodeBlock {
        CodeBlock {
            target: "src/lib.rs".to_string(),
            files: vec![
                CodeFile {
                    path: "Cargo.toml".to_string(),
                    content:
                        "[package]\nname = \"task\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                            .to_string(),
                },
                CodeFile {
                    path: "src/lib.rs".to_string(),
                    content: "pub fn add(a: i32, b: i32) -> i32 {\n    todo!()\n}\n".to_string(),
                },
            ],
            tests: vec![CodeFile {
                path: "tests/spec.rs".to_string(),
                content: "#[test]\nfn adds() { assert_eq!(task::add(2, 3), 5); }\n".to_string(),
            }],
        }
    }

    /// §15.1.12: `score = passed / total`; compiles errors carry no test line.
    #[test]
    fn the_score_is_the_share_of_passing_tests() {
        let mixed = "\nrunning 2 tests\ntest adds ... ok\ntest sums ... FAILED\n\n\
             test result: FAILED. 1 passed; 1 failed; 0 ignored; finished in 0.00s\n";
        assert_eq!(test_score(mixed), 0.5);

        let all = "test adds ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        assert_eq!(test_score(all), 1.0);

        let ignored = "test adds ... ignored\ntest result: ok. 0 passed; 0 failed; 1 ignored\n";
        assert_eq!(test_score(ignored), 0.0);

        assert_eq!(
            test_score("error[E0425]: cannot find function `add`\n"),
            0.0
        );
        assert_eq!(test_score(""), 0.0);
    }

    /// The answer replaces `target`; the tests are added beside the crate files.
    #[test]
    fn the_answer_lands_in_the_target_and_the_tests_are_added() {
        let dir = workspace();
        let answer = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        materialize(&block(), answer, &dir).unwrap();

        assert_eq!(fs::read_to_string(dir.join("src/lib.rs")).unwrap(), answer);
        assert!(dir.join("Cargo.toml").exists());
        assert!(dir.join("tests/spec.rs").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extract_code_strips_markdown_fences_when_present() {
        let raw = "pub fn add(a: i32, b: i32) -> i32 { a + b }";
        assert_eq!(extract_code(raw), raw);

        let fenced = "```rust\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```";
        assert_eq!(
            extract_code(fenced),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}"
        );

        let with_prose = "Here is the code:\n```\npub fn x() {}\n```\nDone.";
        assert_eq!(extract_code(with_prose), "pub fn x() {}");
    }
}
