//! Cross-layer error types (§8.5) and process exit codes (§9).
//!
//! The library surface never returns `anyhow` (§6.3); CI enforces this.

use thiserror::Error;

/// Provider-layer error (§8.5). Carries no consensus knowledge.
#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("network error: {0}")]
    Network(String),
    #[error("request timed out")]
    Timeout,
    #[error("context window exceeded: prompt={prompt}, max_output={max_output}")]
    ContextOverflow { prompt: u64, max_output: u64 },
    #[error("invalid provider response: {0}")]
    InvalidResponse(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("rate limited; retry after {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },
    #[error("unsupported capability: {0}")]
    Unsupported(String),
    #[error("request was cancelled in an earlier attempt")]
    Cancelled,
    #[error("provider internal error: {0}")]
    Internal(String),
}

impl ProviderError {
    /// Only network/timeout/5xx/429 is retried; 4xx is not (§8.3).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Network(_) | Self::Timeout | Self::RateLimited { .. } | Self::Internal(_)
        )
    }
}

/// Exit-code table from §9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum ExitCode {
    /// `Converged`, `MaxRoundsReached`.
    Success = 0,
    /// Genel hata: `Storage`, `Provider`.
    General = 1,
    /// Configuration validation error.
    ConfigInvalid = 2,
    InsufficientCandidates = 3,
    /// `QualityGateFailed`, `CriticalDisagreement`.
    LowConfidence = 4,
    /// `BudgetExhausted`, `Timeout`.
    BudgetOrTimeout = 5,
    ReplayUnavailable = 6,
    Cancelled = 7,
    ReplayMismatch = 8,
}

impl ExitCode {
    #[must_use]
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Top-level library error type.
#[derive(Debug, Error)]
pub enum ConvergeError {
    #[error("config invalid: {0}")]
    Config(String),
    #[error("insufficient candidates: need {need}, got {got}")]
    InsufficientCandidates { need: usize, got: usize },
    #[error("replay unavailable: {0}")]
    ReplayUnavailable(String),
    #[error("replay mismatch: {0}")]
    ReplayMismatch(String),
    #[error("run timed out")]
    Timeout,
    #[error("budget exhausted")]
    BudgetExhausted,
    #[error("run cancelled")]
    Cancelled,
    #[error("storage error: {0}")]
    Storage(String),
    #[error(transparent)]
    Provider(#[from] ProviderError),
}

impl ConvergeError {
    /// Process exit code per the §9 table.
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Config(_) => ExitCode::ConfigInvalid,
            Self::InsufficientCandidates { .. } => ExitCode::InsufficientCandidates,
            Self::ReplayUnavailable(_) => ExitCode::ReplayUnavailable,
            Self::ReplayMismatch(_) => ExitCode::ReplayMismatch,
            Self::Timeout | Self::BudgetExhausted => ExitCode::BudgetOrTimeout,
            Self::Cancelled => ExitCode::Cancelled,
            Self::Storage(_) | Self::Provider(_) => ExitCode::General,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_exit_codes_match_spec() {
        assert_eq!(
            ConvergeError::Config("bad".into()).exit_code(),
            ExitCode::ConfigInvalid
        );
        assert_eq!(
            ConvergeError::InsufficientCandidates { need: 3, got: 2 }.exit_code(),
            ExitCode::InsufficientCandidates
        );
        assert_eq!(
            ConvergeError::Timeout.exit_code(),
            ExitCode::BudgetOrTimeout
        );
        assert_eq!(
            ConvergeError::BudgetExhausted.exit_code(),
            ExitCode::BudgetOrTimeout
        );
        assert_eq!(ConvergeError::Cancelled.exit_code(), ExitCode::Cancelled);
        assert_eq!(
            ConvergeError::ReplayUnavailable("x".into()).exit_code(),
            ExitCode::ReplayUnavailable
        );
        assert_eq!(
            ConvergeError::ReplayMismatch("x".into()).exit_code(),
            ExitCode::ReplayMismatch
        );
        assert_eq!(
            ConvergeError::Storage("disk".into()).exit_code(),
            ExitCode::General
        );
        assert_eq!(
            ConvergeError::from(ProviderError::Unauthorized).exit_code(),
            ExitCode::General
        );
    }

    #[test]
    fn only_transient_provider_errors_are_retryable() {
        assert!(ProviderError::Network("reset".into()).is_retryable());
        assert!(ProviderError::Timeout.is_retryable());
        assert!(
            ProviderError::RateLimited {
                retry_after_ms: 100
            }
            .is_retryable()
        );
        assert!(ProviderError::Internal("HTTP 503".into()).is_retryable());
        assert!(!ProviderError::Unauthorized.is_retryable());
        assert!(!ProviderError::InvalidResponse("x".into()).is_retryable());
    }
}
