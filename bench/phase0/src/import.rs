//! External Rust benchmark importer (`converge benchmark import`).
//!
//! Converts MultiPL-E (`humaneval-rs`, `mbpp-rs`) or generic Rust JSONL task rows into
//! §15.1.12-compliant `Phase0Task` (`family = "code"`) JSONL, optionally appends without
//! duplicating `task_id`s, and optionally emits starter mutant entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::Value;

use crate::dataset::{self, CodeBlock, CodeFile, DatasetTaskType, Family, Phase0Task};

const DEFAULT_CARGO_TOML: &str =
    "[package]\nname = \"task\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";

/// Input dataset format accepted by `converge benchmark import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImportFormat {
    Auto,
    #[value(name = "multipl-e")]
    MultiplE,
    Generic,
}

/// CLI arguments for `converge benchmark import`.
#[derive(Debug, Clone, Args)]
pub struct ImportArgs {
    /// Input JSONL file (or JSON array) of external code tasks.
    #[arg(long)]
    pub input: PathBuf,

    /// Output §15.1.12 JSONL file (e.g. `datasets/phase0.jsonl`).
    #[arg(long)]
    pub output: PathBuf,

    /// Input format (`auto` detects MultiPL-E vs generic rows per record).
    #[arg(long, value_enum, default_value = "auto")]
    pub format: ImportFormat,

    /// Optional prefix prepended to sanitized `task_id`s (e.g. `humaneval-`).
    #[arg(long)]
    pub id_prefix: Option<String>,

    /// Maximum number of new tasks to import.
    #[arg(long)]
    pub limit: Option<usize>,

    /// Append to `--output` if it exists, skipping any `task_id` already present.
    #[arg(long)]
    pub append: bool,

    /// Create or update a `mutants.json` manifest with starter `off`/`edge` stubs for
    /// newly imported tasks.
    #[arg(long)]
    pub emit_mutants: Option<PathBuf>,
}

/// Summary returned by [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: usize,
    pub skipped_duplicates: usize,
    pub total_rows: usize,
    pub mutants_added: usize,
}

#[derive(Debug, Deserialize)]
struct MultiplERow {
    name: String,
    prompt: String,
    tests: String,
}

#[derive(Debug, Deserialize)]
struct GenericRow {
    #[serde(alias = "id")]
    task_id: String,
    prompt: String,
    #[serde(default)]
    stub: Option<String>,
    tests: String,
    #[serde(default)]
    constraints: Vec<String>,
}

/// Imports external tasks according to `args`, validates the full output with
/// `dataset::validate`, and writes `--output` (and optional `--emit-mutants`).
pub fn run(args: &ImportArgs) -> Result<ImportReport, String> {
    let raw = fs::read_to_string(&args.input)
        .map_err(|err| format!("cannot read {}: {err}", args.input.display()))?;
    let records = parse_records(&raw)?;

    let mut existing: Vec<Phase0Task> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    if args.append && args.output.exists() {
        let existing_raw = fs::read_to_string(&args.output)
            .map_err(|err| format!("cannot read {}: {err}", args.output.display()))?;
        for (idx, line) in existing_raw.lines().enumerate() {
            let line_no = idx + 1;
            if line.trim().is_empty() {
                continue;
            }
            let row: Phase0Task = serde_json::from_str(line).map_err(|err| {
                format!(
                    "{}:{line_no}: invalid existing row: {err}",
                    args.output.display()
                )
            })?;
            seen_ids.insert(row.task_id.clone());
            existing.push(row);
        }
    }

    let mut imported_rows: Vec<Phase0Task> = Vec::new();
    let mut skipped_duplicates = 0usize;
    for (idx, value) in records.into_iter().enumerate() {
        if args.limit.is_some_and(|max| imported_rows.len() >= max) {
            break;
        }
        let row_no = idx + 1;
        let task = convert_record(&value, args.format, args.id_prefix.as_deref())
            .map_err(|err| format!("record {row_no}: {err}"))?;
        if !seen_ids.insert(task.task_id.clone()) {
            skipped_duplicates += 1;
            continue;
        }
        imported_rows.push(task);
    }

    if imported_rows.is_empty() && existing.is_empty() {
        return Err("no tasks imported from input".to_string());
    }

    let mut all_rows = existing;
    all_rows.extend(imported_rows.iter().cloned());

    let mut jsonl_lines = Vec::with_capacity(all_rows.len());
    for row in &all_rows {
        let line = serde_json::to_string(row)
            .map_err(|err| format!("failed to serialize task '{}': {err}", row.task_id))?;
        jsonl_lines.push(line);
    }
    let serialized = jsonl_lines.join("\n") + "\n";

    let mut families = Vec::new();
    if all_rows.iter().any(|row| row.family == Family::Code) {
        families.push(Family::Code);
    }
    if all_rows.iter().any(|row| row.family == Family::Generation) {
        families.push(Family::Generation);
    }
    dataset::validate(&serialized, &families, None)
        .map_err(|err| format!("generated dataset failed §15.1.12 validation: {err}"))?;

    if let Some(parent) = args.output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
    }
    fs::write(&args.output, serialized)
        .map_err(|err| format!("cannot write {}: {err}", args.output.display()))?;

    let mutants_added = match args.emit_mutants.as_deref() {
        Some(path) => update_mutants_manifest(path, &imported_rows)?,
        None => 0,
    };

    Ok(ImportReport {
        imported: imported_rows.len(),
        skipped_duplicates,
        total_rows: all_rows.len(),
        mutants_added,
    })
}

fn parse_records(raw: &str) -> Result<Vec<Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("input file is empty".to_string());
    }
    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid JSON array input: {err}"))?;
        return Ok(arr);
    }
    let mut rows = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let line_no = idx + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|err| format!("line {line_no}: invalid JSON: {err}"))?;
        rows.push(value);
    }
    Ok(rows)
}

fn convert_record(
    value: &Value,
    format: ImportFormat,
    id_prefix: Option<&str>,
) -> Result<Phase0Task, String> {
    let detected = match format {
        ImportFormat::Auto => detect_format(value)?,
        other => other,
    };
    match detected {
        ImportFormat::MultiplE => {
            let row: MultiplERow = serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid MultiPL-E row: {err}"))?;
            convert_multipl_e(row, id_prefix)
        }
        ImportFormat::Generic => {
            let row: GenericRow = serde_json::from_value(value.clone())
                .map_err(|err| format!("invalid generic row: {err}"))?;
            convert_generic(row, id_prefix)
        }
        ImportFormat::Auto => unreachable!(),
    }
}

fn detect_format(value: &Value) -> Result<ImportFormat, String> {
    let Some(obj) = value.as_object() else {
        return Err("expected a JSON object".to_string());
    };
    if obj.contains_key("name") && obj.contains_key("prompt") && obj.contains_key("tests") {
        Ok(ImportFormat::MultiplE)
    } else if (obj.contains_key("task_id") || obj.contains_key("id"))
        && obj.contains_key("prompt")
        && obj.contains_key("tests")
    {
        Ok(ImportFormat::Generic)
    } else {
        Err("could not detect input format (expected MultiPL-E {name,prompt,tests} or generic {task_id|id,prompt,tests})".to_string())
    }
}

fn convert_multipl_e(row: MultiplERow, id_prefix: Option<&str>) -> Result<Phase0Task, String> {
    let task_id = sanitize_task_id(&row.name, id_prefix)?;
    let stub = normalize_stub(&row.prompt);
    let imports = extract_top_level_uses(&stub);
    let tests = normalize_tests_with_imports(&row.tests, &imports)?;
    let prompt = format_multipl_e_prompt(&row.prompt, &stub);
    Ok(Phase0Task {
        task_id,
        family: Family::Code,
        task_type: DatasetTaskType::Code,
        prompt,
        constraints: default_constraints(),
        expected_output: None,
        code: Some(CodeBlock {
            target: "src/lib.rs".to_string(),
            files: vec![
                CodeFile {
                    path: "Cargo.toml".to_string(),
                    content: DEFAULT_CARGO_TOML.to_string(),
                },
                CodeFile {
                    path: "src/lib.rs".to_string(),
                    content: stub,
                },
            ],
            tests: vec![CodeFile {
                path: "tests/spec.rs".to_string(),
                content: tests,
            }],
        }),
    })
}

fn convert_generic(row: GenericRow, id_prefix: Option<&str>) -> Result<Phase0Task, String> {
    let task_id = sanitize_task_id(&row.task_id, id_prefix)?;
    let stub = match row.stub {
        Some(s) if !s.trim().is_empty() => normalize_stub(&s),
        _ => "pub fn placeholder() {}\n".to_string(),
    };
    let tests = normalize_tests(&row.tests)?;
    let constraints = if row.constraints.is_empty() {
        default_constraints()
    } else {
        row.constraints
    };
    Ok(Phase0Task {
        task_id,
        family: Family::Code,
        task_type: DatasetTaskType::Code,
        prompt: row.prompt.trim().to_string(),
        constraints,
        expected_output: None,
        code: Some(CodeBlock {
            target: "src/lib.rs".to_string(),
            files: vec![
                CodeFile {
                    path: "Cargo.toml".to_string(),
                    content: DEFAULT_CARGO_TOML.to_string(),
                },
                CodeFile {
                    path: "src/lib.rs".to_string(),
                    content: stub,
                },
            ],
            tests: vec![CodeFile {
                path: "tests/spec.rs".to_string(),
                content: tests,
            }],
        }),
    })
}

fn default_constraints() -> Vec<String> {
    vec![
        "std only, no external crates".to_string(),
        "do not change the public signature".to_string(),
    ]
}

/// Sanitizes an arbitrary benchmark identifier into `^[a-z0-9][a-z0-9-]{0,63}$`.
pub fn sanitize_task_id(raw: &str, prefix: Option<&str>) -> Result<String, String> {
    let combined = match prefix {
        Some(p) if !p.is_empty() => format!("{p}{raw}"),
        _ => raw.to_string(),
    };
    let mut out = String::with_capacity(combined.len());
    let mut prev_dash = false;
    for ch in combined.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 64 {
        out.truncate(64);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty()
        || !out
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return Err(format!("cannot sanitize '{raw}' into a valid task_id"));
    }
    Ok(out)
}

/// Ensures top-level items in `raw` are `pub` and unclosed opening braces end with `todo!()`.
#[must_use]
pub fn normalize_stub(raw: &str) -> String {
    const PROMOTE: [&str; 6] = ["fn ", "async fn ", "struct ", "enum ", "type ", "const "];
    let mut out_lines: Vec<String> = Vec::new();
    let mut brace_depth: i32 = 0;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let updated = if brace_depth == 0 && PROMOTE.iter().any(|kw| trimmed.starts_with(kw)) {
            let indent_len = line.len() - trimmed.len();
            format!("{}pub {trimmed}", &line[..indent_len])
        } else {
            line.to_string()
        };
        for ch in updated.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                _ => {}
            }
        }
        out_lines.push(updated);
    }

    let mut result = out_lines.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    if brace_depth > 0 {
        if !result.contains("todo!()") {
            result.push_str("    todo!()\n");
        }
        for _ in 0..brace_depth {
            result.push_str("}\n");
        }
    }
    result
}

fn extract_top_level_uses(stub: &str) -> Vec<String> {
    let mut uses = Vec::new();
    let mut brace_depth: i32 = 0;
    for line in stub.lines() {
        let trimmed = line.trim();
        if brace_depth == 0
            && (trimmed.starts_with("use ") || trimmed.starts_with("pub use "))
            && trimmed.ends_with(';')
        {
            let normalized = trimmed.strip_prefix("pub ").unwrap_or(trimmed);
            if !uses.iter().any(|u| u == normalized) {
                uses.push(normalized.to_string());
            }
        }
        for ch in trimmed.chars() {
            match ch {
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                _ => {}
            }
        }
    }
    uses
}

/// Normalizes external Rust tests for `tests/spec.rs`:
/// - strips leading standalone `}` lines from MultiPL-E's split `prompt`/`tests` format
/// - rewrites `fn main()` harnesses (used by MultiPL-E) into `#[test]\nfn spec()`
/// - prepends `#![allow(non_snake_case, unused_imports, dead_code)]` and `use task::*;`
///   when `task::` is not referenced
pub fn normalize_tests(raw: &str) -> Result<String, String> {
    normalize_tests_with_imports(raw, &[])
}

fn normalize_tests_with_imports(raw: &str, extra_uses: &[String]) -> Result<String, String> {
    let stripped = strip_leading_closing_braces(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return Err("tests field is empty".to_string());
    }
    let mut body = trimmed.to_string();
    if !body.contains("#[test]") {
        if let Some(rewritten) = rewrite_fn_main_to_test(&body) {
            body = rewritten;
        } else {
            return Err("tests must contain `#[test]` or `fn main()`".to_string());
        }
    }
    let mut header = String::from("#![allow(non_snake_case, unused_imports, dead_code)]\n");
    if !body.contains("task::") && !body.contains("use task::") {
        header.push_str("use task::*;\n");
    }
    for u in extra_uses {
        if !body.contains(u.as_str()) {
            header.push_str(u);
            header.push('\n');
        }
    }
    body = format!("{header}\n{body}");
    if !body.ends_with('\n') {
        body.push('\n');
    }
    Ok(body)
}

fn strip_leading_closing_braces(raw: &str) -> String {
    let mut lines = raw.lines().peekable();
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "}" {
            lines.next();
        } else {
            break;
        }
    }
    lines.collect::<Vec<_>>().join("\n")
}

fn rewrite_fn_main_to_test(src: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::with_capacity(src.lines().count());
    let mut replaced = false;
    for line in src.lines() {
        let trimmed = line.trim_start();
        if !replaced && (trimmed.starts_with("fn main()") || trimmed.starts_with("pub fn main()")) {
            let indent = &line[..line.len() - trimmed.len()];
            let suffix = trimmed
                .strip_prefix("pub fn main()")
                .or_else(|| trimmed.strip_prefix("fn main()"))
                .unwrap_or("");
            lines.push(format!("{indent}#[test]"));
            lines.push(format!("{indent}fn spec(){suffix}"));
            replaced = true;
        } else {
            lines.push(line.to_string());
        }
    }
    replaced.then(|| lines.join("\n"))
}

fn format_multipl_e_prompt(raw_prompt: &str, stub: &str) -> String {
    let mut docs = Vec::new();
    let mut sig = None;
    for line in raw_prompt.lines() {
        let trimmed = line.trim();
        if let Some(doc) = trimmed.strip_prefix("///") {
            docs.push(doc.trim().to_string());
        } else if let Some(doc) = trimmed.strip_prefix("//") {
            docs.push(doc.trim().to_string());
        }
    }
    for line in stub.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("pub fn ") || trimmed.starts_with("pub async fn ") {
            sig = Some(trimmed.trim_end_matches('{').trim().to_string());
            break;
        }
    }
    let header = match sig {
        Some(s) => format!("Implement `{s}`."),
        None => "Implement the Rust function described below.".to_string(),
    };
    let doc_text = docs.join("\n").trim().to_string();
    if doc_text.is_empty() {
        format!("{header}\n\n```rust\n{}\n```", stub.trim())
    } else {
        format!("{header}\n\n{doc_text}")
    }
}

fn update_mutants_manifest(path: &Path, imported: &[Phase0Task]) -> Result<usize, String> {
    let mut map: BTreeMap<String, Value> = if path.exists() {
        let raw = fs::read_to_string(path)
            .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|err| format!("invalid JSON in {}: {err}", path.display()))?
    } else {
        BTreeMap::new()
    };

    let mut added = 0usize;
    for task in imported {
        if map.contains_key(&task.task_id) {
            continue;
        }
        let stub = task
            .code
            .as_ref()
            .and_then(|code| code.files.iter().find(|f| f.path == code.target))
            .map(|f| f.content.clone())
            .unwrap_or_else(|| "pub fn placeholder() { todo!() }\n".to_string());
        map.insert(
            task.task_id.clone(),
            serde_json::json!({
                "off": stub,
                "edge": stub,
            }),
        );
        added += 1;
    }

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
        }
    }
    let json = serde_json::to_string_pretty(&map)
        .map_err(|err| format!("failed to serialize mutants manifest: {err}"))?;
    fs::write(path, format!("{json}\n"))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("converge-import-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn score_local(code: &CodeBlock, answer: &str, tag: &str) -> f64 {
        let dir = temp_dir(tag);
        for file in &code.files {
            let path = dir.join(&file.path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let content = if file.path == code.target {
                answer
            } else {
                &file.content
            };
            fs::write(path, content).unwrap();
        }
        for test in &code.tests {
            let path = dir.join(&test.path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, &test.content).unwrap();
        }
        let out = std::process::Command::new("cargo")
            .args(["test", "--offline", "--color", "never"])
            .current_dir(&dir)
            .output()
            .unwrap();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = fs::remove_dir_all(&dir);
        crate::code::test_score(&combined)
    }

    #[test]
    fn imports_multipl_e_humaneval_and_mbpp_rows_and_passes_cargo_test() {
        let dir = temp_dir("multipl-e");
        let input = dir.join("multipl_e.jsonl");
        let output = dir.join("out.jsonl");
        let mutants = dir.join("mutants.json");

        let rows = [
            serde_json::json!({
                "name": "HumanEval_0_has_close_elements",
                "prompt": "/// Return true if two numbers are closer than threshold.\nfn has_close_elements(numbers: Vec<f64>, threshold: f64) -> bool {\n",
                "tests": "fn main() {\n    assert!(!has_close_elements(vec![1.0, 2.0, 3.0], 0.5));\n    assert!(has_close_elements(vec![1.0, 2.0, 2.1], 0.2));\n}\n"
            }),
            serde_json::json!({
                "name": "mbpp_2_similar_elements",
                "prompt": "/// Return sorted common elements.\nfn similar_elements(a: Vec<i32>, b: Vec<i32>) -> Vec<i32> {\n",
                "tests": "#[test]\nfn check() {\n    assert_eq!(similar_elements(vec![1, 2], vec![2, 3]), vec![2]);\n}\n"
            }),
        ];
        fs::write(
            &input,
            rows.iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let report = run(&ImportArgs {
            input: input.clone(),
            output: output.clone(),
            format: ImportFormat::Auto,
            id_prefix: None,
            limit: None,
            append: false,
            emit_mutants: Some(mutants.clone()),
        })
        .unwrap();

        assert_eq!(report.imported, 2);
        assert_eq!(report.skipped_duplicates, 0);
        assert_eq!(report.total_rows, 2);
        assert_eq!(report.mutants_added, 2);

        let selection = dataset::load(&output, &[Family::Code], None).unwrap();
        assert_eq!(selection.tasks.len(), 2);
        assert_eq!(selection.tasks[0].task_id, "humaneval-0-has-close-elements");
        assert_eq!(selection.tasks[1].task_id, "mbpp-2-similar-elements");

        let first_code = selection.tasks[0].code.as_ref().unwrap();
        assert!(first_code.tests[0].content.contains("#[test]"));
        assert!(first_code.tests[0].content.contains("use task::*;"));
        assert!(
            first_code.files[1]
                .content
                .contains("pub fn has_close_elements")
        );
        assert!(first_code.files[1].content.contains("todo!()"));

        // Verify the materialized crate actually runs under `cargo test --offline`:
        // the stub panics (score 0.0) and a real solution passes (score 1.0).
        let stub_score = score_local(first_code, &first_code.files[1].content, "stub");
        assert_eq!(stub_score, 0.0);

        let solution = "pub fn has_close_elements(numbers: Vec<f64>, threshold: f64) -> bool {\n\
            for i in 0..numbers.len() {\n\
                for j in (i + 1)..numbers.len() {\n\
                    if (numbers[i] - numbers[j]).abs() < threshold { return true; }\n\
                }\n\
            }\n\
            false\n\
        }\n";
        let pass_score = score_local(first_code, solution, "pass");
        assert_eq!(pass_score, 1.0);

        let manifest: Value = serde_json::from_str(&fs::read_to_string(&mutants).unwrap()).unwrap();
        assert!(manifest.get("humaneval-0-has-close-elements").is_some());
        assert!(manifest.get("mbpp-2-similar-elements").is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generic_append_skips_duplicates_and_respects_limit() {
        let dir = temp_dir("append");
        let input = dir.join("generic.json");
        let output = dir.join("dataset.jsonl");

        let existing = Phase0Task {
            task_id: "ext-alpha".to_string(),
            family: Family::Code,
            task_type: DatasetTaskType::Code,
            prompt: "Implement add".to_string(),
            constraints: default_constraints(),
            expected_output: None,
            code: Some(CodeBlock {
                target: "src/lib.rs".to_string(),
                files: vec![
                    CodeFile {
                        path: "Cargo.toml".to_string(),
                        content: DEFAULT_CARGO_TOML.to_string(),
                    },
                    CodeFile {
                        path: "src/lib.rs".to_string(),
                        content: "pub fn add(a: i32, b: i32) -> i32 { todo!() }\n".to_string(),
                    },
                ],
                tests: vec![CodeFile {
                    path: "tests/spec.rs".to_string(),
                    content: "#[test]\nfn t() { assert_eq!(task::add(1, 2), 3); }\n".to_string(),
                }],
            }),
        };
        fs::write(&output, serde_json::to_string(&existing).unwrap() + "\n").unwrap();

        let input_arr = serde_json::json!([
            {
                "id": "alpha",
                "prompt": "Duplicate alpha",
                "stub": "pub fn add(a: i32, b: i32) -> i32 { todo!() }",
                "tests": "#[test]\nfn t() { assert_eq!(add(1, 2), 3); }"
            },
            {
                "id": "beta",
                "prompt": "Implement mul",
                "stub": "fn mul(a: i32, b: i32) -> i32 {",
                "tests": "fn main() { assert_eq!(mul(2, 3), 6); }"
            },
            {
                "id": "gamma",
                "prompt": "Implement sub",
                "stub": "fn sub(a: i32, b: i32) -> i32 {",
                "tests": "fn main() { assert_eq!(sub(5, 2), 3); }"
            }
        ]);
        fs::write(&input, input_arr.to_string()).unwrap();

        let report = run(&ImportArgs {
            input,
            output: output.clone(),
            format: ImportFormat::Generic,
            id_prefix: Some("ext-".to_string()),
            limit: Some(1),
            append: true,
            emit_mutants: None,
        })
        .unwrap();

        assert_eq!(report.skipped_duplicates, 1);
        assert_eq!(report.imported, 1);
        assert_eq!(report.total_rows, 2);

        let selection = dataset::load(&output, &[Family::Code], None).unwrap();
        let ids: Vec<&str> = selection.tasks.iter().map(|t| t.task_id.as_str()).collect();
        assert_eq!(ids, vec!["ext-alpha", "ext-beta"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multipl_e_leading_brace_uses_and_mixed_case_compile_and_pass() {
        let dir = temp_dir("real-multipl-e");
        let input = dir.join("real.jsonl");
        let output = dir.join("out.jsonl");

        let rows = [serde_json::json!({
            "name": "mbpp_6_differ_At_One_Bit_Pos",
            "prompt": "use std::collections::HashMap;\n/// Check if two numbers differ at one bit position.\nfn differ_At_One_Bit_Pos(a: isize, b: isize) -> bool {\n",
            "tests": "}\n\nfn main() {\n    let candidate = differ_At_One_Bit_Pos;\n    assert_eq!(candidate(13, 9), true);\n    assert_eq!(candidate(15, 8), false);\n}\n"
        })];
        fs::write(&input, rows[0].to_string() + "\n").unwrap();

        run(&ImportArgs {
            input,
            output: output.clone(),
            format: ImportFormat::MultiplE,
            id_prefix: None,
            limit: None,
            append: false,
            emit_mutants: None,
        })
        .unwrap();

        let selection = dataset::load(&output, &[Family::Code], None).unwrap();
        let code = selection.tasks[0].code.as_ref().unwrap();
        let test_src = &code.tests[0].content;
        assert!(!test_src.trim_start().starts_with('}'), "{test_src}");
        assert!(
            test_src.contains("use std::collections::HashMap;"),
            "{test_src}"
        );
        assert!(test_src.contains("non_snake_case"), "{test_src}");

        assert_eq!(score_local(code, &code.files[1].content, "real-stub"), 0.0);
        let solution = "use std::collections::HashMap;\n\
            pub fn differ_At_One_Bit_Pos(a: isize, b: isize) -> bool {\n\
                let x = a ^ b;\n\
                x != 0 && (x & (x - 1)) == 0\n\
            }\n";
        assert_eq!(score_local(code, solution, "real-pass"), 1.0);

        let _ = fs::remove_dir_all(&dir);
    }
}
