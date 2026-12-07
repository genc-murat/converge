//! Selection utility `U` and the ε-greedy pick (DESIGN §3.2, §3.3).
//!
//! `U` orders the producer portfolio: [`utility`] composes §3.2's six terms from one
//! `profile_snapshot` entry, [`normalized`] is the one min-max behind `L` and `C`,
//! [`request_cost`] is the per-request `cost_i`, and [`choose`] is the ε-greedy draw.
//! The generator stays with the caller: the engine seeds one `StdRng` from the run seed
//! (§7.7) and hands it to every selection, so the same seed replays the same choices.

use converge_models::{ExecutionBudget, ModelConfig, ModelProfile, TaskType};
use rand::Rng;
use rand::rngs::StdRng;

/// A term without an observation, or one whose observations carry no variance (§3.2).
pub const NEUTRAL: f64 = 0.5;

/// §3.2 `U = 0.30·Qg_eff + 0.20·Qr + 0.20·St + 0.10·R + 0.10·L + 0.10·(1−C)` for one
/// profile; `latency` and `cost` are `L` and `C`, already normalized by [`normalized`].
/// `Qg_eff = min(1, Q_n + B)` is where the weak-signal bonus enters and stays bounded
/// (§3.1), `St = 0.7·specialty_match + 0.3·reasoning_quality` with a match worth 1.0 and
/// a miss 0.5, and the score is clamped to [0, 1] (§3.2).
#[must_use]
pub fn utility(profile: &ModelProfile, task_type: TaskType, latency: f64, cost: f64) -> f64 {
    let qg_eff = (profile.generation_quality + profile.weak_signal_bonus).min(1.0);
    let match_term = if profile.task_specialties.contains(&task_type) {
        1.0
    } else {
        0.5
    };
    let st = 0.7 * match_term + 0.3 * profile.reasoning_quality;
    let score = 0.30 * qg_eff
        + 0.20 * profile.review_quality
        + 0.20 * st
        + 0.10 * profile.reliability
        + 0.10 * latency
        + 0.10 * (1.0 - cost);
    score.clamp(0.0, 1.0)
}

/// §3.2 min-max, `(max − value) / (max − min)`, over `observations`. `NEUTRAL` when
/// `value` has no observation or every observation is equal: no variance, so no
/// division by zero. `observations` holds only the models that do have one.
pub fn normalized(value: Option<f64>, observations: impl IntoIterator<Item = f64>) -> f64 {
    let Some(value) = value else {
        return NEUTRAL;
    };
    let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
    for observation in observations {
        min = min.min(observation);
        max = max.max(observation);
    }
    if max <= min {
        return NEUTRAL;
    }
    ((max - value) / (max - min)).clamp(0.0, 1.0)
}

/// §3.2 `cost_i` for one request, `(input·price_in + output·price_out) / 1000`. `None`
/// when either price is 0 — no price data (§7.3), so `C` stays neutral.
#[must_use]
pub fn request_cost(input_tokens: u64, output_tokens: u64, model: &ModelConfig) -> Option<f64> {
    let (input_price, output_price) = (
        model.cost_per_1k_input_tokens,
        model.cost_per_1k_output_tokens,
    );
    if input_price == 0.0 || output_price == 0.0 {
        return None;
    }
    Some((input_tokens as f64 * input_price + output_tokens as f64 * output_price) / 1000.0)
}

/// §3.3 ε-greedy over `scored` (`model_id`, `U`): with probability `1 − ε` the highest
/// `U`, ties going to the smaller `model_id`, otherwise a uniformly random entry. `rng`
/// is the caller's run-seeded generator (§7.7); successive calls advance one stream, so
/// one selection never repeats the previous draw by seed alone.
pub fn choose<'a>(scored: &[(&'a str, f64)], epsilon: f64, rng: &mut StdRng) -> Option<&'a str> {
    if scored.is_empty() {
        return None;
    }
    if rng.gen_bool(epsilon.clamp(0.0, 1.0)) {
        return Some(scored[rng.gen_range(0..scored.len())].0);
    }
    best(scored)
}

/// §3.3 `U` descending, ties going to the smaller `model_id`.
fn best<'a>(scored: &[(&'a str, f64)]) -> Option<&'a str> {
    scored
        .iter()
        .max_by(|left, right| left.1.total_cmp(&right.1).then_with(|| right.0.cmp(left.0)))
        .map(|(model_id, _)| *model_id)
}

/// §3.3 adaptive growth, asked at the end of a round: the model to add now, if the
/// reserve covers one more producer. `producers` is `m_eff` and `unused` holds the
/// `enabled` models not in play with their `U`. At most one model per round, chosen by
/// [`best`], and the caller records the §11.2 `model_added` event for it. `AllModels`
/// never grows (§3.7), so only `Adaptive` asks.
#[must_use]
pub fn growth<'a>(
    budget: &ExecutionBudget,
    current_round: u8,
    producers: usize,
    used_requests: u32,
    unused: &[(&'a str, f64)],
) -> Option<&'a str> {
    let remaining_rounds = u32::from(budget.max_rounds.saturating_sub(current_round));
    if remaining_rounds == 0 || producers >= budget.max_models {
        return None;
    }
    // §3.3: `required_rest = 4·m_eff·r_rem + 1 + min(3, m_eff−1)` has to survive after this
    // round and `extra = max_requests − used_requests − required_rest` must leave `4·r_rem`
    // more. Spelled as one comparison so neither side can wrap.
    let producers = producers as u32;
    let required_rest = 4 * producers * remaining_rounds + 1 + producers.saturating_sub(1).min(3);
    let spare = budget.max_requests.saturating_sub(used_requests);
    if spare < required_rest + 4 * remaining_rounds {
        return None;
    }
    best(unused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{ProviderCapabilities, ProviderType};
    use rand::SeedableRng;

    fn profile() -> ModelProfile {
        ModelProfile::cold_start("qwen")
    }

    fn model() -> ModelConfig {
        ModelConfig {
            id: "qwen".to_string(),
            name: String::new(),
            provider: ProviderType::OllamaNative,
            endpoint: "http://127.0.0.1:11434".to_string(),
            model_name: "qwen3:4b".to_string(),
            family: "qwen".to_string(),
            context_window: 32768,
            enabled: true,
            capabilities: ProviderCapabilities::default(),
            max_concurrency: 2,
            cost_per_1k_input_tokens: 0.0,
            cost_per_1k_output_tokens: 0.0,
            api_key_env: None,
        }
    }

    /// §3.2: a cold profile with a Code specialty, `B = 0.05` and neutral `L`/`C`.
    #[test]
    fn the_six_terms_compose_at_the_spec_weights() {
        let mut profile = profile();
        profile.weak_signal_bonus = 0.05;
        profile.task_specialties = vec![TaskType::Code];

        // Qg_eff = 0.55, Qr = R = L = C = 0.5, St = 0.7·1.0 + 0.3·0.5 = 0.85
        let score = utility(&profile, TaskType::Code, NEUTRAL, NEUTRAL);

        let expected =
            0.30 * 0.55 + 0.20 * 0.5 + 0.20 * 0.85 + 0.10 * 0.5 + 0.10 * 0.5 + 0.10 * 0.5;
        assert!((score - expected).abs() < 1e-12, "{score} != {expected}");
    }

    /// §3.1: the bonus enters only through `Qg_eff`, capped at 1, and a task outside
    /// `task_specialties` takes the 0.5 match value.
    #[test]
    fn the_weak_signal_bonus_is_capped_and_an_unmatched_task_halves_the_match() {
        let mut profile = profile();
        profile.generation_quality = 0.95;
        profile.weak_signal_bonus = 0.1;

        // Qg_eff = min(1, 1.05) = 1.0, St = 0.7·0.5 + 0.3·0.5 = 0.5
        let score = utility(&profile, TaskType::Code, 0.0, 0.0);

        let expected = 0.30 * 1.0 + 0.20 * 0.5 + 0.20 * 0.5 + 0.10 * 0.5 + 0.0 + 0.10 * 1.0;
        assert!((score - expected).abs() < 1e-12, "{score} != {expected}");
    }

    /// §14.1 test 43: equal observations give the neutral 0.5, and so does a model
    /// without one; otherwise the min-max spans 1 … 0.
    #[test]
    fn a_term_without_variance_or_without_an_observation_is_neutral() {
        assert_eq!(normalized(Some(120.0), [120.0, 120.0, 120.0]), NEUTRAL);
        assert_eq!(normalized(None, [100.0, 300.0]), NEUTRAL);
        assert_eq!(normalized(Some(100.0), [100.0, 300.0]), 1.0);
        assert_eq!(normalized(Some(300.0), [100.0, 300.0]), 0.0);
        assert_eq!(normalized(Some(200.0), [100.0, 300.0]), NEUTRAL);
    }

    /// §3.2 `cost_i`, and test 43's "no price → `C = 0.5`".
    #[test]
    fn the_request_cost_needs_both_prices_and_divides_by_a_thousand_tokens() {
        let mut model = model();
        model.cost_per_1k_input_tokens = 0.5;
        model.cost_per_1k_output_tokens = 1.5;

        assert_eq!(request_cost(1000, 2000, &model), Some(3.5));

        model.cost_per_1k_output_tokens = 0.0;
        assert_eq!(request_cost(1000, 2000, &model), None);
    }

    fn sample_budget() -> ExecutionBudget {
        ExecutionBudget {
            max_rounds: 3,
            max_models: 5,
            max_parallel_requests: 5,
            max_requests: 59,
            max_total_tokens: 200_000,
            max_output_tokens: 4096,
            run_timeout_seconds: 600,
            request_timeout_seconds: 120,
            connect_timeout_seconds: 10,
        }
    }

    /// §14.1 test 26 and §3.3's reserve example: growth at the end of rounds 1 and 2,
    /// none once no round is left, and the added model is the highest `U` (ties by id).
    #[test]
    fn the_reserve_allows_one_model_per_round_and_the_top_utility_is_added() {
        let budget = sample_budget();
        let unused = [("phi", 0.4), ("llama", 0.9), ("qwen", 0.9)];

        // r_rem = 2, required_rest = 27, extra = 59 − 12 − 27 = 20 >= 8
        assert_eq!(growth(&budget, 1, 3, 12, &unused), Some("llama"));
        // r_rem = 1, required_rest = 4·4·1 + 1 + 3 = 20, extra = 11 >= 4
        assert_eq!(growth(&budget, 2, 4, 28, &unused), Some("llama"));
        // The last round has nothing left to reserve for.
        assert_eq!(growth(&budget, 3, 5, 44, &unused), None);
    }

    /// §3.3: without a spare reserve, at `max_models`, or with no unused model, the
    /// round adds nothing.
    #[test]
    fn growth_needs_the_reserve_the_cap_and_an_unused_model() {
        let mut budget = sample_budget();
        budget.max_requests = 39; // §3.6's minimum budget
        let unused = [("phi", 0.4)];

        assert_eq!(growth(&budget, 1, 3, 12, &unused), None, "extra = 0 < 8");

        budget.max_requests = 59;
        assert_eq!(
            growth(&budget, 1, 5, 12, &unused),
            None,
            "m_eff = max_models"
        );
        assert_eq!(growth(&budget, 1, 3, 12, &[]), None, "no unused model");
    }

    /// §3.3: `ε = 0` takes the highest `U` whatever the seed, ties going to the smaller
    /// `model_id`; `ε = 1` is a draw only the seed decides.
    #[test]
    fn the_greedy_pick_breaks_ties_by_model_id_and_exploration_follows_the_seed() {
        let scored = [("phi", 0.4), ("gemma", 0.9), ("llama", 0.9)];
        for seed in [1, 2, 3] {
            assert_eq!(
                choose(&scored, 0.0, &mut StdRng::seed_from_u64(seed)),
                Some("gemma")
            );
        }
        assert_eq!(
            choose(&scored, 1.0, &mut StdRng::seed_from_u64(42)),
            choose(&scored, 1.0, &mut StdRng::seed_from_u64(42))
        );
        assert_eq!(choose(&[], 1.0, &mut StdRng::seed_from_u64(42)), None);
    }
}
