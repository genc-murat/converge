//! Enum ↔ the snake_case name the schema stores and the prompts carry.
//!
//! Every model enum is `#[serde(rename_all = "snake_case")]` (§7.1), so its `serde`
//! name is the documented TEXT form; this is the single conversion point for the
//! database columns ([`crate::storage`]) and the prompt templates
//! ([`crate::orchestration`]).

use converge_models::ConvergeError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Enum → its snake_case name.
pub(crate) fn name(value: &impl Serialize) -> Result<String, ConvergeError> {
    match serde_json::to_value(value).map_err(error)? {
        Value::String(name) => Ok(name),
        _ => Err(error("enum column is not a JSON string")),
    }
}

/// The inverse of [`name`].
pub(crate) fn from_name<T: DeserializeOwned>(name: &str) -> Result<T, ConvergeError> {
    serde_json::from_value(Value::String(name.to_string())).map_err(error)
}

fn error(message: impl std::fmt::Display) -> ConvergeError {
    ConvergeError::Storage(message.to_string())
}
