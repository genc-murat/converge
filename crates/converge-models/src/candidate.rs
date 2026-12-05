//! Generated candidate answer and token accounting (DESIGN §7.4).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::consensus::ValidationStatus;

/// Why the provider stopped generating (§8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: Uuid,
    pub run_id: Uuid,
    pub round: u8,
    /// `ModelConfig.id` — never the upstream name (§8.1).
    pub model_id: String,
    pub parent_id: Option<Uuid>,
    pub kind: CandidateKind,
    pub content: String,
    pub truncated: bool,
    pub finish_reason: FinishReason,
    /// Validator result (§7.8); `None` until the validators have run.
    #[serde(default)]
    pub validation: Option<ValidationStatus>,
    pub token_usage: TokenUsage,
    pub latency_ms: u64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Initial,
    Revision,
    Synthesis,
}

/// `None` when the provider reports no tokens; accounting then uses the `est_tokens`
/// estimate (§7.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate() -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            run_id: Uuid::new_v4(),
            round: 1,
            model_id: "qwen".to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: "answer".to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(2),
            },
            latency_ms: 120,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn round_trips_through_json() {
        let original = candidate();
        let json = serde_json::to_string(&original).unwrap();
        let parsed: Candidate = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, original);
    }

    #[test]
    fn validation_defaults_to_none_when_absent() {
        let mut value = serde_json::to_value(candidate()).unwrap();
        value.as_object_mut().unwrap().remove("validation");
        let parsed: Candidate = serde_json::from_value(value).unwrap();
        assert!(parsed.validation.is_none());
    }
}
