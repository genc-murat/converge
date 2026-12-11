//! §3.6/§7.2 request and token accounting.
//!
//! Two things live here: the conservative token estimate for a request whose provider
//! reports no usage, and the run's ledger. Nothing is charged here: the counters are read
//! back from the recorded requests (`storage::spent`), so the ceiling is judged on what was
//! actually sent and a replay reads the same numbers (§11.5). A request the quorum
//! cancelled is `cancelled` in the log: it was opened, so it counts against `max_requests`
//! even when it reported no tokens (§7.2).
//!
//! The ledger also owns the two flags that come from money rather than from consensus:
//! `token_usage_unavailable` once a provider left the usage out, and `budget_exhausted`
//! when no expansion reserve is left (§3.6). The latter is not the `BudgetExhausted`
//! termination: a run that returns its candidates from the remaining budget keeps
//! `Converged`/`MaxRoundsReached` and only reports that growth capacity is gone.

use converge_models::{ExecutionBudget, Flag, ProviderError};

/// §3.6: extra tokens added on top of the two messages for prompt framing.
pub const PROMPT_FRAMING_OVERHEAD: u64 = 16;
/// §3.6: safety margin reserved below `context_window` when shrinking `max_output_tokens`.
pub const CONTEXT_SAFETY_MARGIN: u64 = 64;
/// §3.6: minimum usable output headroom required before sending a request.
pub const MIN_OUTPUT_TOKENS: u32 = 256;

/// §3.6/§10 rule 9: `4·m·max_rounds + 1 + min(3, m−1)` — the requests a run needs before
/// any reserve; the recommended `max_requests` is this plus 20.
pub(crate) fn request_floor(models: usize, max_rounds: u8) -> u64 {
    let models = models as u64;
    4 * models * u64::from(max_rounds) + 1 + models.saturating_sub(1).min(3)
}

/// §3.6: one message's estimate from its UTF-8 byte length, `ceil(bytes / 3) + 8` —
/// deliberately on the high side for Turkish and code. This is the only copy of the formula:
/// `storage::spent` calls it per unreported reply, so the accounting and the specification
/// cannot drift apart.
#[must_use]
pub fn est_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(3) + 8
}

/// §3.6: conservative pre-request prompt estimate (`est_tokens(system) + est_tokens(user) + 16`).
#[must_use]
pub fn est_prompt(system: &str, user: &str) -> u64 {
    est_prompt_with(&ConservativeByteEstimator, system, user)
}

/// §3.6 pre-request prompt estimate using a caller-supplied [`TokenEstimator`].
#[must_use]
pub fn est_prompt_with(estimator: &dyn TokenEstimator, system: &str, user: &str) -> u64 {
    estimator
        .estimate(system)
        .saturating_add(estimator.estimate(user))
        .saturating_add(PROMPT_FRAMING_OVERHEAD)
}

/// §3.6 pre-check: returns `max_output_tokens` unmodified when `prompt_tokens + max_output_tokens <= context_window`;
/// otherwise clamps to `context_window - prompt_tokens - 64`, rejecting `< 256` with
/// [`ProviderError::ContextOverflow`].
pub fn fit_context_window(
    prompt_tokens: u64,
    max_output_tokens: u32,
    context_window: u32,
) -> Result<u32, ProviderError> {
    let window = u64::from(context_window);
    if prompt_tokens.saturating_add(u64::from(max_output_tokens)) <= window {
        return Ok(max_output_tokens);
    }
    let reduced = window
        .saturating_sub(prompt_tokens)
        .saturating_sub(CONTEXT_SAFETY_MARGIN);
    if reduced < u64::from(MIN_OUTPUT_TOKENS) {
        return Err(ProviderError::ContextOverflow {
            prompt: prompt_tokens,
            max_output: u64::from(max_output_tokens),
        });
    }
    Ok(u32::try_from(reduced)
        .unwrap_or(u32::MAX)
        .min(max_output_tokens))
}

/// Estimates `(system, user)` prompt tokens via `estimator` and applies [`fit_context_window`].
pub fn fit_request_context(
    estimator: &dyn TokenEstimator,
    system: &str,
    user: &str,
    max_output_tokens: u32,
    context_window: u32,
) -> Result<u32, ProviderError> {
    let prompt_tokens = est_prompt_with(estimator, system, user);
    fit_context_window(prompt_tokens, max_output_tokens, context_window)
}

/// Pluggable token estimator interface (E4).
pub trait TokenEstimator: Send + Sync {
    fn estimate(&self, text: &str) -> u64;
}

/// Conservative byte-based estimator backed by [`est_tokens`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ConservativeByteEstimator;

impl TokenEstimator for ConservativeByteEstimator {
    fn estimate(&self, text: &str) -> u64 {
        est_tokens(text.len() as u64)
    }
}

/// Deterministic zero-dependency lexical subword estimator suited for English prose,
/// Turkish text, and source code (no external tokenizer downloads required).
#[derive(Debug, Clone, Copy, Default)]
pub struct SubwordHeuristicEstimator;

impl TokenEstimator for SubwordHeuristicEstimator {
    fn estimate(&self, text: &str) -> u64 {
        estimate_text_tokens(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenClass {
    AsciiAlpha,
    AsciiDigit,
    NonAscii,
    Whitespace,
    Punctuation,
}

fn classify_char(ch: char) -> TokenClass {
    if ch.is_ascii_alphabetic() || ch == '_' {
        TokenClass::AsciiAlpha
    } else if ch.is_ascii_digit() {
        TokenClass::AsciiDigit
    } else if ch.is_whitespace() {
        TokenClass::Whitespace
    } else if !ch.is_ascii() {
        TokenClass::NonAscii
    } else {
        TokenClass::Punctuation
    }
}

fn flush_run(class: TokenClass, count: usize) -> u64 {
    if count == 0 {
        return 0;
    }
    let count = count as u64;
    match class {
        TokenClass::AsciiAlpha => count.div_ceil(4),
        TokenClass::AsciiDigit => count.div_ceil(3),
        TokenClass::NonAscii => count.div_ceil(2),
        TokenClass::Whitespace => {
            if count <= 1 {
                0
            } else {
                count.div_ceil(4)
            }
        }
        TokenClass::Punctuation => count,
    }
}

/// Lexical subword token estimate plus `+ 8` message framing overhead.
#[must_use]
pub fn estimate_text_tokens(text: &str) -> u64 {
    let mut total: u64 = 0;
    let mut current: Option<(TokenClass, usize)> = None;
    for ch in text.chars() {
        let class = classify_char(ch);
        match current {
            Some((prev, count)) if prev == class && class != TokenClass::Punctuation => {
                current = Some((prev, count + 1));
            }
            Some((prev, count)) => {
                total += flush_run(prev, count);
                current = Some((class, 1));
            }
            None => {
                current = Some((class, 1));
            }
        }
    }
    if let Some((class, count)) = current {
        total += flush_run(class, count);
    }
    total + 8
}

/// §7.2: what the run's recorded requests add up to. `execute` reads it back from
/// `llm_requests` between phases and `replay` from the same rows, so the ceiling is one
/// rule for both (§11.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spending {
    pub requests: u32,
    pub tokens: u64,
    /// Requests whose provider left the usage out; their tokens are the §3.6 estimate.
    pub unreported: u32,
}

/// §7.2: what the run has spent so far.
#[derive(Debug, Clone)]
pub struct Ledger {
    budget: ExecutionBudget,
    requests: u32,
    tokens: u64,
    unreported: bool,
}

impl Ledger {
    #[must_use]
    pub fn new(budget: ExecutionBudget) -> Self {
        Self {
            budget,
            requests: 0,
            tokens: 0,
            unreported: false,
        }
    }

    /// §7.2: a ledger rebuilt from the requests the run recorded; the counters are the
    /// run's own, so the ceiling is judged on what was sent.
    #[must_use]
    pub fn with_spent(mut self, spent: Spending) -> Self {
        self.requests = spent.requests;
        self.tokens = spent.tokens;
        self.unreported = spent.unreported > 0;
        self
    }

    /// §7.2: `max_requests` is a hard ceiling, checked before a request is sent.
    #[must_use]
    pub fn can_request(&self) -> bool {
        self.requests < self.budget.max_requests
    }

    /// §3.6: either arm is spent, so the run ends with `BudgetExhausted` instead of
    /// converging — the token arm can only be known after a reply, hence a query rather
    /// than a pre-check.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.budget.exhausted(self.requests, self.tokens)
    }

    #[must_use]
    pub fn requests(&self) -> u32 {
        self.requests
    }

    #[must_use]
    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// §3.6: the requests left on top of the run's own floor (`4·m_eff·max_rounds + 1 +
    /// min(3, m_eff−1)`). Adaptive growth spends from here and stops when it is empty.
    #[must_use]
    pub fn reserve(&self, m_eff: usize) -> u32 {
        let floor = request_floor(m_eff, self.budget.max_rounds);
        self.budget
            .max_requests
            .saturating_sub(u32::try_from(floor).unwrap_or(u32::MAX))
            .saturating_sub(self.requests)
    }

    /// §3.6/§7.2: the flags the ledger contributes. `budget_exhausted` reports the empty
    /// expansion reserve, not the termination.
    #[must_use]
    pub fn flags(&self, m_eff: usize) -> Vec<Flag> {
        let mut flags = Vec::new();
        if self.unreported {
            flags.push(Flag::TokenUsageUnavailable);
        }
        if self.reserve(m_eff) == 0 {
            flags.push(Flag::BudgetExhausted);
        }
        flags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget() -> ExecutionBudget {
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

    /// §14.1 test 16: the §3.6 budget table — three rounds of three models need 39 and are
    /// recommended 59, four models need 52 and are recommended 72.
    #[test]
    fn test16_the_budget_table_matches_the_request_floor() {
        assert_eq!(request_floor(3, 3), 39);
        assert_eq!(request_floor(4, 3), 52);
        assert_eq!(request_floor(3, 3) + 20, 59);
        assert_eq!(request_floor(4, 3) + 20, 72);
    }

    /// §14.1 test 23 / §7.2: a provider that reported no usage is flagged once, and the
    /// recorded counts are the ones the ceiling is judged on.
    #[test]
    fn an_unreporting_provider_is_flagged_and_the_ceiling_still_counts() {
        let ledger = Ledger::new(ExecutionBudget {
            max_requests: 40,
            ..budget()
        })
        .with_spent(Spending {
            requests: 40,
            tokens: 1_800,
            unreported: 2,
        });
        assert_eq!(ledger.requests(), 40);
        assert_eq!(ledger.tokens(), 1_800);
        assert_eq!(
            ledger.flags(3),
            [Flag::TokenUsageUnavailable, Flag::BudgetExhausted],
            "the reserve is empty as well, and both are reported"
        );
        assert!(!ledger.can_request(), "40 of 40 requests are spent");

        let reported = Ledger::new(budget()).with_spent(Spending {
            requests: 1,
            tokens: 140,
            unreported: 0,
        });
        assert!(reported.flags(3).is_empty());
    }

    /// §3.6: the reserve is what is left over the run's own floor, and spending it reports
    /// `budget_exhausted` without changing the termination.
    #[test]
    fn the_reserve_and_its_flag_are_counted_requests() {
        let ledger = Ledger::new(ExecutionBudget {
            max_requests: 40,
            ..budget()
        })
        .with_spent(Spending {
            requests: 39,
            tokens: 100,
            unreported: 0,
        });
        assert_eq!(ledger.reserve(3), 0);
        assert_eq!(ledger.flags(3), [Flag::BudgetExhausted]);
        assert!(ledger.can_request());

        let roomy = Ledger::new(budget()).with_spent(Spending {
            requests: 1,
            tokens: 100,
            unreported: 0,
        });
        assert_eq!(roomy.reserve(3), 19, "59 - 39 floor - 1 spent");
        assert!(roomy.flags(3).is_empty());
    }

    /// §7.2: a ledger rebuilt from the run's rows judges the ceiling on what was recorded.
    #[test]
    fn a_rehydrated_ledger_judges_the_ceiling_on_the_recorded_spend() {
        let spent = Spending {
            requests: 40,
            tokens: 900,
            unreported: 0,
        };
        let ledger = Ledger::new(ExecutionBudget {
            max_requests: 40,
            ..budget()
        })
        .with_spent(spent);

        assert_eq!((ledger.requests(), ledger.tokens()), (40, 900));
        assert!(!ledger.can_request(), "40 of 40 requests are spent");
        assert!(ledger.exhausted());
    }

    /// §3.6: the estimate counts UTF-8 bytes, so a Turkish letter costs more than an ASCII
    /// one, and the prompt adds the framing.
    #[test]
    fn the_estimate_reads_bytes_and_adds_the_framing() {
        assert_eq!(est_tokens(0), 8);
        assert_eq!(est_tokens(3), 9);
        assert_eq!(est_tokens(6), 10, "six bytes are two tokens, not three");
        assert_eq!(est_tokens(7), 11, "and a partial byte still rounds up");
    }

    #[test]
    fn e4_subword_estimator_tracks_lexical_classes_and_is_monotone() {
        let byte_est = ConservativeByteEstimator;
        let subword = SubwordHeuristicEstimator;

        assert_eq!(byte_est.estimate(""), 8);
        assert_eq!(subword.estimate(""), 8);
        assert_eq!(byte_est.estimate("hello!"), est_tokens(6));

        let english_short = "Write a concise summary.";
        let english_long = "Write a concise summary with detailed edge-case coverage and tests.";
        assert!(subword.estimate(english_long) > subword.estimate(english_short));

        let turkish = "Türkçe öğretmenleri öğrencilerine çözümler önerdi.";
        assert!(subword.estimate(turkish) > 8);

        let rust_code = "pub fn add_pair(left: u64, right: u64) -> u64 { left + right }";
        assert!(subword.estimate(rust_code) > 8);
        assert!(subword.estimate(rust_code) < byte_est.estimate(rust_code) * 2);
    }

    #[test]
    fn est_prompt_adds_system_user_and_framing_overhead() {
        let sys = "system prompt";
        let usr = "user prompt text";
        assert_eq!(
            est_prompt(sys, usr),
            est_tokens(sys.len() as u64) + est_tokens(usr.len() as u64) + PROMPT_FRAMING_OVERHEAD
        );

        let subword = SubwordHeuristicEstimator;
        assert_eq!(
            est_prompt_with(&subword, sys, usr),
            subword.estimate(sys) + subword.estimate(usr) + PROMPT_FRAMING_OVERHEAD
        );
    }

    #[test]
    fn fit_context_window_clamps_or_rejects_per_spec() {
        assert_eq!(fit_context_window(1000, 2000, 4096).unwrap(), 2000);
        // Small explicit cap that already fits is kept even below 256.
        assert_eq!(fit_context_window(100, 128, 4096).unwrap(), 128);
        // Exceeding window shrinks to `window - prompt - 64`.
        assert_eq!(fit_context_window(3500, 2000, 4096).unwrap(), 532);
        // Exact boundary 256 passes.
        assert_eq!(fit_context_window(3776, 2000, 4096).unwrap(), 256);
        // 255 remaining rejects before request.
        let err = fit_context_window(3777, 2000, 4096).unwrap_err();
        assert!(matches!(
            err,
            ProviderError::ContextOverflow {
                prompt: 3777,
                max_output: 2000
            }
        ));
        // Prompt larger than the window itself overflows.
        assert!(matches!(
            fit_context_window(5000, 1024, 4096),
            Err(ProviderError::ContextOverflow {
                prompt: 5000,
                max_output: 1024
            })
        ));
    }
}
