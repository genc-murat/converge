//! §9 TOML task-file parsing and `--task-type` helper.

use std::path::Path;

use converge_models::{BudgetOverrides, ConsensusMode, ConvergeError, Strategy, Task, TaskType};
use serde::Deserialize;

/// §9 task file: one `[task]` section carrying the §7.1 fields.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskFile {
    task: TaskSpec,
}

/// The fields of a task file; anything left out keeps the §7.1 default.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskSpec {
    prompt: String,
    #[serde(default)]
    task_type: Option<TaskType>,
    #[serde(default)]
    strategy: Option<Strategy>,
    #[serde(default)]
    consensus_mode: Option<ConsensusMode>,
    #[serde(default)]
    constraints: Option<Vec<String>>,
    #[serde(default)]
    expected_output: Option<String>,
    #[serde(default)]
    budget: Option<BudgetOverrides>,
}

impl TaskSpec {
    fn into_task_with_defaults(
        self,
        override_task_type: Option<TaskType>,
        default_strategy: impl FnOnce(TaskType) -> Strategy,
        default_consensus: impl FnOnce(TaskType) -> ConsensusMode,
    ) -> Task {
        let mut task = Task::new(self.prompt);
        if let Some(task_type) = override_task_type.or(self.task_type) {
            task.task_type = task_type;
        }
        task.strategy = self
            .strategy
            .unwrap_or_else(|| default_strategy(task.task_type));
        task.consensus_mode = self
            .consensus_mode
            .unwrap_or_else(|| default_consensus(task.task_type));
        if let Some(constraints) = self.constraints {
            task.constraints = constraints;
        }
        task.expected_output = self.expected_output;
        task.budget = self.budget;
        task
    }

    fn into_task(self) -> Task {
        let mut task = Task::new(self.prompt);
        if let Some(task_type) = self.task_type {
            task.task_type = task_type;
        }
        if let Some(strategy) = self.strategy {
            task.strategy = strategy;
        }
        if let Some(consensus_mode) = self.consensus_mode {
            task.consensus_mode = consensus_mode;
        }
        if let Some(constraints) = self.constraints {
            task.constraints = constraints;
        }
        task.expected_output = self.expected_output;
        task.budget = self.budget;
        task
    }
}

/// §9: `converge run --file` reads this TOML shape.
pub fn task_from_toml(text: &str) -> Result<Task, ConvergeError> {
    let file: TaskFile =
        toml::from_str(text).map_err(|err| ConvergeError::Config(format!("task file: {err}")))?;
    Ok(file.task.into_task())
}

pub(crate) fn task_from_toml_with_defaults(
    text: &str,
    override_task_type: Option<TaskType>,
    default_strategy: impl FnOnce(TaskType) -> Strategy,
    default_consensus: impl FnOnce(TaskType) -> ConsensusMode,
) -> Result<Task, ConvergeError> {
    let file: TaskFile =
        toml::from_str(text).map_err(|err| ConvergeError::Config(format!("task file: {err}")))?;
    Ok(file
        .task
        .into_task_with_defaults(override_task_type, default_strategy, default_consensus))
}

pub fn task_from_file(path: impl AsRef<Path>) -> Result<Task, ConvergeError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("cannot read {}: {err}", path.display())))?;
    task_from_toml(&text)
}

pub(crate) fn task_from_file_with_defaults(
    path: impl AsRef<Path>,
    override_task_type: Option<TaskType>,
    default_strategy: impl FnOnce(TaskType) -> Strategy,
    default_consensus: impl FnOnce(TaskType) -> ConsensusMode,
) -> Result<Task, ConvergeError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
        .map_err(|err| ConvergeError::Config(format!("cannot read {}: {err}", path.display())))?;
    task_from_toml_with_defaults(
        &text,
        override_task_type,
        default_strategy,
        default_consensus,
    )
}

/// §9 `--task-type`: the snake_case name of a [`TaskType`], read through its own serde shape
/// so the accepted names and the stored names cannot drift apart.
pub fn parse_task_type(name: &str) -> Result<TaskType, ConvergeError> {
    serde_json::from_value(serde_json::Value::String(name.to_string()))
        .map_err(|err| ConvergeError::Config(format!("unknown task type `{name}`: {err}")))
}

/// `--strategy`: the snake_case name of a [`Strategy`].
pub fn parse_strategy(name: &str) -> Result<Strategy, ConvergeError> {
    serde_json::from_value(serde_json::Value::String(name.to_string()))
        .map_err(|err| ConvergeError::Config(format!("unknown strategy `{name}`: {err}")))
}

/// `--consensus`: the snake_case name of a [`ConsensusMode`].
pub fn parse_consensus_mode(name: &str) -> Result<ConsensusMode, ConvergeError> {
    serde_json::from_value(serde_json::Value::String(name.to_string()))
        .map_err(|err| ConvergeError::Config(format!("unknown consensus mode `{name}`: {err}")))
}
