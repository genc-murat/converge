//! Review session, rank group and evaluation types (DESIGN §7.5).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankGroup {
    pub rank: u8,
    pub candidate_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewSession {
    pub id: Uuid,
    pub run_id: Uuid,
    pub round: u8,
    pub reviewer_id: String,
    pub visible_candidates: Vec<Uuid>,
    pub ranking: Vec<RankGroup>,
    pub evaluations: Vec<Evaluation>,
    pub confidence: f64,
    pub created_at: DateTime<Utc>,
}

/// Persisted evaluation form (`ScoreEntry` is the wire form, §7.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    pub id: Uuid,
    pub run_id: Uuid,
    pub round: u8,
    pub candidate_id: Uuid,
    pub reviewer_id: String,
    pub correctness: u8,
    pub completeness: u8,
    pub reasoning: u8,
    pub practicality: u8,
    pub weighted_score: f64,
    pub confidence: f64,
}

/// Parsed form of the review JSON returned by a provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewerResponse {
    pub ranking: Vec<RankGroup>,
    pub scores: Vec<ScoreEntry>,
    pub confidence: f64,
}

/// The four raw rubric scores; all four fields are mandatory (§7.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScoreEntry {
    pub candidate_id: Uuid,
    pub correctness: u8,
    pub completeness: u8,
    pub reasoning: u8,
    pub practicality: u8,
}
