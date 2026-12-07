//! `datasets/phase0.jsonl` loader — the eight rules of DESIGN §15.1.12.
//!
//! `converge benchmark` and `converge benchmark matrix` share this loader. A
//! violation fails before any arm runs (exit 2) and no partial run is written.
//! The loader never decides measurement validity: too few tasks is a successful
//! load (rule 8), the gate turns that into `insufficient_evidence`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// §4.9 `max_data_chars`: a longer prompt cannot be sent to a model.
const MAX_PROMPT_CHARS: usize = 120_000;

/// The two families of §15.1.3; G1–G5 run per family (§15.1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    Code,
    Generation,
}

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Code => "code",
            Self::Generation => "generation",
        })
    }
}

/// Task types the dataset may carry: a subset of §7.1 `TaskType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetTaskType {
    Code,
    Generation,
    Classification,
}

/// One dataset row. Unknown fields are rejected (rule 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase0Task {
    pub task_id: String,
    pub family: Family,
    pub task_type: DatasetTaskType,
    pub prompt: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub expected_output: Option<String>,
    #[serde(default)]
    pub code: Option<CodeBlock>,
}

/// Where execution verification lives for `family = "code"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeBlock {
    pub target: String,
    pub files: Vec<CodeFile>,
    pub tests: Vec<CodeFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeFile {
    pub path: String,
    pub content: String,
}

/// The tasks a command will actually run, in file order (rules 4 and 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub tasks: Vec<Phase0Task>,
    pub per_family: BTreeMap<Family, usize>,
}

/// A dataset violation. `line` is 1-based; 0 marks a file- or flag-level error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatasetError {
    pub line: u64,
    pub message: String,
}

impl fmt::Display for DatasetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            f.write_str(&self.message)
        } else {
            write!(f, "line {}: {}", self.line, self.message)
        }
    }
}

impl std::error::Error for DatasetError {}

fn error(line: u64, message: impl Into<String>) -> DatasetError {
    DatasetError {
        line,
        message: message.into(),
    }
}

/// Read and validate the dataset file. Non-UTF-8 input is a load error (rule 1).
pub fn load(
    path: &Path,
    families: &[Family],
    limit: Option<usize>,
) -> Result<Selection, DatasetError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| error(0, format!("cannot read {} as UTF-8: {err}", path.display())))?;
    validate(&text, families, limit)
}

/// Validate an in-memory dataset and apply the family filter and task limit.
pub fn validate(
    jsonl: &str,
    families: &[Family],
    limit: Option<usize>,
) -> Result<Selection, DatasetError> {
    let selected: BTreeSet<Family> = families.iter().copied().collect();
    if selected.is_empty() {
        return Err(error(
            0,
            "no family selected; pass --families code,generation",
        ));
    }

    let mut rows: Vec<Phase0Task> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();

    for (index, raw) in jsonl.lines().enumerate() {
        let line = index as u64 + 1;
        if raw.trim().is_empty() {
            return Err(error(line, "empty lines are not allowed (rule 1)"));
        }
        if raw.trim_start().starts_with("//") || raw.trim_start().starts_with('#') {
            return Err(error(line, "comments are not allowed (rule 1)"));
        }

        let task: Phase0Task = serde_json::from_str(raw)
            .map_err(|err| error(line, format!("invalid task row: {err}")))?;
        check_task(&task, line)?;

        if !seen_ids.insert(task.task_id.clone()) {
            return Err(error(
                line,
                format!("duplicate task_id '{}' (rule 2)", task.task_id),
            ));
        }
        rows.push(task);
    }

    // Rule 4/5: keep file order, take the first N rows per selected family.
    let mut counts: BTreeMap<Family, usize> = selected.iter().map(|family| (*family, 0)).collect();
    let mut tasks = Vec::new();
    for task in rows {
        let Some(count) = counts.get_mut(&task.family) else {
            continue;
        };
        if limit.is_some_and(|n| *count >= n) {
            continue;
        }
        *count += 1;
        tasks.push(task);
    }

    // Rule 4: never truncate silently.
    if let Some(n) = limit {
        for (family, count) in &counts {
            if *count < n {
                return Err(error(
                    0,
                    format!(
                        "--tasks {n} requested but family '{family}' has only {count} task(s); \
                         no silent truncation (rule 4)"
                    ),
                ));
            }
        }
    }

    Ok(Selection {
        tasks,
        per_family: counts,
    })
}

fn check_task(task: &Phase0Task, line: u64) -> Result<(), DatasetError> {
    if !valid_task_id(&task.task_id) {
        return Err(error(
            line,
            format!(
                "task_id '{}' must match ^[a-z0-9][a-z0-9-]{{0,63}}$",
                task.task_id
            ),
        ));
    }
    if task.prompt.trim().is_empty() {
        return Err(error(line, "prompt must not be empty"));
    }
    if task.prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(error(
            line,
            format!("prompt exceeds {MAX_PROMPT_CHARS} characters (§4.9 max_data_chars)"),
        ));
    }

    match task.family {
        Family::Code => {
            if task.task_type != DatasetTaskType::Code {
                return Err(error(
                    line,
                    "family = \"code\" requires task_type = \"code\" (rule 2)",
                ));
            }
            let Some(code) = &task.code else {
                return Err(error(
                    line,
                    "family = \"code\" requires a `code` block (rule 2)",
                ));
            };
            check_code(code, line)
        }
        Family::Generation => {
            if task.code.is_some() {
                return Err(error(
                    line,
                    "a `code` block is forbidden on a generation row (rule 2)",
                ));
            }
            match task.expected_output.as_deref() {
                Some(text) if !text.trim().is_empty() => Ok(()),
                _ => Err(error(
                    line,
                    "family = \"generation\" requires a non-empty `expected_output`, \
                     the blind judge's bar (§15.1.13, rule 3)",
                )),
            }
        }
    }
}

fn check_code(code: &CodeBlock, line: u64) -> Result<(), DatasetError> {
    if !code.files.iter().any(|file| file.path == code.target) {
        return Err(error(
            line,
            format!(
                "code.target '{}' is not one of code.files (rule 3)",
                code.target
            ),
        ));
    }
    if !code.files.iter().any(|file| file.path == "Cargo.toml")
        || !code.files.iter().any(|file| file.path == "src/lib.rs")
    {
        return Err(error(
            line,
            "code.files must contain at least Cargo.toml and src/lib.rs",
        ));
    }
    if code.tests.is_empty() {
        return Err(error(line, "code.tests must not be empty (rule 3)"));
    }
    if !code
        .tests
        .iter()
        .any(|test| test.content.contains("#[test]"))
    {
        return Err(error(
            line,
            "code.tests must contain at least one #[test] function (rule 3)",
        ));
    }

    let mut paths: BTreeSet<&str> = BTreeSet::new();
    for file in code.files.iter().chain(code.tests.iter()) {
        if unsafe_path(&file.path) {
            return Err(error(
                line,
                format!(
                    "code path '{}' must be relative, non-empty and free of '..' (rule 3)",
                    file.path
                ),
            ));
        }
        if !paths.insert(file.path.as_str()) {
            return Err(error(
                line,
                format!("duplicate code path '{}' (rule 3)", file.path),
            ));
        }
    }

    for test in &code.tests {
        if !test.path.starts_with("tests/") {
            return Err(error(
                line,
                format!("test path '{}' must live under tests/ (rule 3)", test.path),
            ));
        }
    }

    Ok(())
}

fn valid_task_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Absolute paths, empty segments and `..` are rejected.
fn unsafe_path(path: &str) -> bool {
    path.is_empty()
        || path.starts_with('/')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const BOTH: [Family; 2] = [Family::Code, Family::Generation];

    fn code_row(id: &str) -> Value {
        json!({
            "task_id": id,
            "family": "code",
            "task_type": "code",
            "prompt": "Implement `fn add(a: i32, b: i32) -> i32`.",
            "constraints": ["no dependencies"],
            "code": {
                "target": "src/lib.rs",
                "files": [
                    {"path": "Cargo.toml", "content": "[package]\nname = \"task\"\n"},
                    {"path": "src/lib.rs", "content": "pub fn add() {}\n"}
                ],
                "tests": [
                    {"path": "tests/spec.rs", "content": "#[test]\nfn adds() {}\n"}
                ]
            }
        })
    }

    fn generation_row(id: &str) -> Value {
        json!({
            "task_id": id,
            "family": "generation",
            "task_type": "generation",
            "prompt": "Summarize the text in three bullets.",
            "constraints": [],
            "expected_output": "- one\n- two\n- three"
        })
    }

    fn jsonl(rows: &[Value]) -> String {
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn one(row: Value) -> String {
        jsonl(&[row])
    }

    fn expect_error(dataset: &str) -> DatasetError {
        validate(dataset, &BOTH, None).expect_err("dataset should be rejected")
    }

    #[test]
    fn loads_valid_rows_in_file_order() {
        let dataset = jsonl(&[code_row("code-0001"), generation_row("gen-0001")]);
        let selection = validate(&dataset, &BOTH, None).unwrap();

        assert_eq!(selection.tasks.len(), 2);
        assert_eq!(selection.tasks[0].task_id, "code-0001");
        assert_eq!(selection.tasks[1].task_id, "gen-0001");
        assert_eq!(selection.per_family[&Family::Code], 1);
        assert_eq!(selection.per_family[&Family::Generation], 1);
    }

    #[test]
    fn rule1_rejects_empty_line() {
        let dataset = format!(
            "{}\n\n{}",
            one(code_row("code-0001")),
            one(code_row("code-0002"))
        );
        assert_eq!(expect_error(&dataset).line, 2);
    }

    #[test]
    fn rule1_rejects_comments_and_unknown_fields() {
        assert_eq!(expect_error("// a comment").line, 1);

        let mut row = code_row("code-0001");
        row["gold"] = json!("unexpected");
        let err = expect_error(&one(row));
        assert!(err.message.contains("unknown field"), "{}", err.message);
    }

    #[test]
    fn rule2_rejects_duplicate_ids_and_bad_enums() {
        let dataset = jsonl(&[code_row("code-0001"), code_row("code-0001")]);
        assert!(expect_error(&dataset).message.contains("duplicate task_id"));

        let mut row = generation_row("gen-0001");
        row["task_type"] = json!("analysis");
        assert!(expect_error(&one(row)).message.contains("invalid task row"));

        let mut row = generation_row("gen-0001");
        row["family"] = json!("panel");
        assert!(expect_error(&one(row)).message.contains("invalid task row"));
    }

    #[test]
    fn rule2_requires_code_block_for_code_family_and_forbids_it_for_generation() {
        let mut row = code_row("code-0001");
        row.as_object_mut().unwrap().remove("code");
        assert!(
            expect_error(&one(row))
                .message
                .contains("requires a `code` block")
        );

        let mut row = code_row("code-0001");
        row["task_type"] = json!("generation");
        assert!(
            expect_error(&one(row))
                .message
                .contains("requires task_type")
        );

        let mut row = generation_row("gen-0001");
        row["code"] = code_row("other")["code"].clone();
        assert!(expect_error(&one(row)).message.contains("forbidden"));
    }

    #[test]
    fn rule3_requires_a_reference_answer_for_generation() {
        let mut row = generation_row("gen-0001");
        row["expected_output"] = json!("");
        assert!(expect_error(&one(row)).message.contains("expected_output"));

        let mut row = generation_row("gen-0001");
        row.as_object_mut().unwrap().remove("expected_output");
        assert!(expect_error(&one(row)).message.contains("expected_output"));
    }

    #[test]
    fn rule3_checks_the_code_block() {
        let mut row = code_row("code-0001");
        row["code"]["target"] = json!("src/other.rs");
        assert!(
            expect_error(&one(row))
                .message
                .contains("not one of code.files")
        );

        let mut row = code_row("code-0001");
        row["code"]["tests"] = json!([]);
        assert!(
            expect_error(&one(row))
                .message
                .contains("must not be empty")
        );

        let mut row = code_row("code-0001");
        row["code"]["tests"][0]["content"] = json!("fn adds() {}\n");
        assert!(expect_error(&one(row)).message.contains("#[test]"));

        let mut row = code_row("code-0001");
        row["code"]["tests"][0]["path"] = json!("spec.rs");
        assert!(expect_error(&one(row)).message.contains("under tests/"));

        let mut row = code_row("code-0001");
        row["code"]["tests"][0]["path"] = json!("tests/../spec.rs");
        assert!(expect_error(&one(row)).message.contains("free of '..'"));

        let mut row = code_row("code-0001");
        let files = row["code"]["files"].clone();
        row["code"]["tests"][0]["path"] = json!("Cargo.toml");
        assert!(
            expect_error(&one(row))
                .message
                .contains("duplicate code path")
        );
        let _ = files;
    }

    #[test]
    fn rule3_requires_cargo_toml_and_src_lib() {
        let mut row = code_row("code-0001");
        row["code"]["files"] = json!([{"path": "src/lib.rs", "content": ""}]);
        assert!(expect_error(&one(row)).message.contains("Cargo.toml"));
    }

    #[test]
    fn rejects_invalid_task_ids() {
        for id in ["", "Code-1", "-code", "a".repeat(65).as_str()] {
            let err = expect_error(&one(code_row(id)));
            assert!(
                err.message.contains("task_id"),
                "id {id:?}: {}",
                err.message
            );
        }
        let long = "a".repeat(64);
        assert!(validate(&one(code_row(&long)), &BOTH, None).is_ok());
    }

    #[test]
    fn rule4_selects_the_first_n_tasks_per_family() {
        let dataset = jsonl(&[
            code_row("code-0001"),
            generation_row("gen-0001"),
            code_row("code-0002"),
            generation_row("gen-0002"),
        ]);
        let selection = validate(&dataset, &BOTH, Some(1)).unwrap();

        let ids: Vec<&str> = selection
            .tasks
            .iter()
            .map(|task| task.task_id.as_str())
            .collect();
        assert_eq!(ids, ["code-0001", "gen-0001"]);
        assert_eq!(selection.per_family[&Family::Code], 1);
        assert_eq!(selection.per_family[&Family::Generation], 1);
    }

    #[test]
    fn rule4_refuses_to_truncate_silently() {
        let dataset = jsonl(&[code_row("code-0001"), generation_row("gen-0001")]);
        let err = validate(&dataset, &BOTH, Some(3)).expect_err("must fail");
        assert!(
            err.message.contains("no silent truncation"),
            "{}",
            err.message
        );
    }

    #[test]
    fn rule4_filters_families() {
        let dataset = jsonl(&[code_row("code-0001"), generation_row("gen-0001")]);
        let selection = validate(&dataset, &[Family::Generation], None).unwrap();

        assert_eq!(selection.tasks.len(), 1);
        assert_eq!(selection.tasks[0].family, Family::Generation);
        assert!(!selection.per_family.contains_key(&Family::Code));
    }

    #[test]
    fn rule8_accepts_a_dataset_below_min_tasks() {
        let selection = validate(&one(code_row("code-0001")), &BOTH, None).unwrap();
        assert_eq!(selection.per_family[&Family::Code], 1);
        assert_eq!(selection.per_family[&Family::Generation], 0);
    }
}
