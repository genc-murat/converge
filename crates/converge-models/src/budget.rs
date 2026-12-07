//! Run budget and field-wise overrides (DESIGN §7.2).
//!
//! Precedence: **CLI > Task.budget > TOML `[budget]`**; each field is overridden independently.

use serde::{Deserialize, Serialize};

/// Effective budget applied to a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionBudget {
    pub max_rounds: u8,
    pub max_models: usize,
    pub max_parallel_requests: usize,
    pub max_requests: u32,
    pub max_total_tokens: u64,
    pub max_output_tokens: u32,
    pub run_timeout_seconds: u64,
    pub request_timeout_seconds: u64,
    pub connect_timeout_seconds: u64,
}

/// A `None` field keeps the value provided by the layer below (§7.2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetOverrides {
    pub max_rounds: Option<u8>,
    pub max_models: Option<usize>,
    pub max_parallel_requests: Option<usize>,
    pub max_requests: Option<u32>,
    pub max_total_tokens: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub run_timeout_seconds: Option<u64>,
    pub request_timeout_seconds: Option<u64>,
    pub connect_timeout_seconds: Option<u64>,
}

impl ExecutionBudget {
    /// §5: the request or token arm is spent, so the run stops with `BudgetExhausted`.
    #[must_use]
    pub fn exhausted(&self, requests: u32, tokens: u64) -> bool {
        requests >= self.max_requests || tokens >= self.max_total_tokens
    }

    /// Field-wise merge; fields without an override come from `self`.
    #[must_use]
    pub fn merge(&self, overrides: &BudgetOverrides) -> ExecutionBudget {
        ExecutionBudget {
            max_rounds: overrides.max_rounds.unwrap_or(self.max_rounds),
            max_models: overrides.max_models.unwrap_or(self.max_models),
            max_parallel_requests: overrides
                .max_parallel_requests
                .unwrap_or(self.max_parallel_requests),
            max_requests: overrides.max_requests.unwrap_or(self.max_requests),
            max_total_tokens: overrides.max_total_tokens.unwrap_or(self.max_total_tokens),
            max_output_tokens: overrides
                .max_output_tokens
                .unwrap_or(self.max_output_tokens),
            run_timeout_seconds: overrides
                .run_timeout_seconds
                .unwrap_or(self.run_timeout_seconds),
            request_timeout_seconds: overrides
                .request_timeout_seconds
                .unwrap_or(self.request_timeout_seconds),
            connect_timeout_seconds: overrides
                .connect_timeout_seconds
                .unwrap_or(self.connect_timeout_seconds),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> ExecutionBudget {
        ExecutionBudget {
            max_rounds: 3,
            max_models: 3,
            max_parallel_requests: 5,
            max_requests: 59,
            max_total_tokens: 200_000,
            max_output_tokens: 4096,
            run_timeout_seconds: 600,
            request_timeout_seconds: 120,
            connect_timeout_seconds: 10,
        }
    }

    #[test]
    fn merge_keeps_unset_fields() {
        let merged = base().merge(&BudgetOverrides {
            max_rounds: Some(5),
            ..BudgetOverrides::default()
        });
        assert_eq!(merged.max_rounds, 5);
        assert_eq!(merged.max_requests, 59);
        assert_eq!(merged.max_total_tokens, 200_000);
        assert_eq!(merged.run_timeout_seconds, 600);
    }

    #[test]
    fn empty_overrides_is_identity() {
        assert_eq!(base().merge(&BudgetOverrides::default()), base());
    }

    /// §5: either arm reaching its cap stops the run, and one short of it does not.
    #[test]
    fn the_budget_is_spent_when_either_arm_reaches_its_cap() {
        let budget = base();
        assert!(!budget.exhausted(58, 199_999));
        assert!(budget.exhausted(59, 10));
        assert!(budget.exhausted(1, 200_000));
    }
}
