//! The four Phase 0 arms (§15.1.2), implemented inside this crate on top of
//! `converge-providers` — deliberately **not** on `converge-core` (§15.1.9).
//!
//! An arm decides three things and nothing else:
//!
//! | Arm | Models | Samples | Selection |
//! |---|---|---|---|
//! | A `single-best-of-n` | best `generation_quality` model | `n` | injected `Selector` |
//! | B `single-self-consistency` | same model | `n` | answer clustering |
//! | C `panel-verify-only` | every model | per model | injected `Selector`, no review |
//! | D `panel-rank` | every model | per model | peer review + rank aggregation, synthesis only on a tie |
//!
//! A tie costs one synthesis generation beyond the planned budget; §15.1.3
//! equalizes the *planned* work, and the actual cost is recorded rather than hidden.
//!
//! Request parameters are read from the arm's `provenance.protocol` entry, the
//! very values `summary.json` records, so the audited conditions of §15.1.2
//! cannot drift from what was actually sent.
//!
//! Candidate *scoring* is a separate concern: `code` tasks are scored by the
//! sandboxed test runner (PR-03) and `generation` tasks by the blind judge
//! (PR-02). Both plug into `Selector` / `PeerReviewer`; the mock implementations
//! here only serve the `--provider mock` flow check (§15.1.9 step 6) and are
//! never a measurement.

use std::collections::BTreeMap;

use converge_models::{ModelConfig, ProviderError, ProviderType};
use converge_providers::{GenerationRequest, ModelProvider};

use crate::cli::Arm;
use crate::dataset::Phase0Task;
use crate::protocol::Protocol;

/// Bench-local system prompt; the §4.9 template text arrives with PR-02.
const SYSTEM_PROMPT: &str = "Answer the benchmark task. Reply with the answer only.";

/// A portfolio entry: the provider config plus the quality that ranks arm A.
///
/// `ModelProfile` (§3.1) lands in `converge-models` with `P4-01`; Phase 0 only
/// needs the one field arm A ranks by.
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioModel {
    pub config: ModelConfig,
    pub generation_quality: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Portfolio {
    models: Vec<PortfolioModel>,
}

impl Portfolio {
    /// A portfolio in file order; `--portfolio` builds one, `mock` builds another.
    pub fn new(models: Vec<PortfolioModel>) -> Self {
        Self { models }
    }

    /// Deterministic stand-in portfolio for `--provider mock`: three small models
    /// from three families, quality 0.9 / 0.85 / 0.80.
    pub fn mock(count: usize) -> Self {
        let models = (1..=count)
            .map(|index| PortfolioModel {
                config: ModelConfig {
                    id: format!("mock-{index}"),
                    name: String::new(),
                    provider: ProviderType::OpenAiCompatible,
                    endpoint: "mock://phase0".to_string(),
                    model_name: format!("mock-model-{index}"),
                    family: format!("mock-family-{index}"),
                    context_window: 32_768,
                    enabled: true,
                    capabilities: Default::default(),
                    max_concurrency: 1,
                    cost_per_1k_input_tokens: 0.0,
                    cost_per_1k_output_tokens: 0.0,
                    api_key_env: None,
                },
                generation_quality: 0.9 - 0.05 * (index - 1) as f64,
            })
            .collect();
        Self::new(models)
    }

    pub fn models(&self) -> &[PortfolioModel] {
        &self.models
    }

    /// Arm A's single model: highest `generation_quality`, ties broken by `id`.
    pub fn best_generation(&self) -> &PortfolioModel {
        self.models
            .iter()
            .max_by(|a, b| {
                a.generation_quality
                    .partial_cmp(&b.generation_quality)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.config.id.cmp(&a.config.id))
            })
            .expect("a portfolio always has at least one model")
    }

    /// `ModelConfig`s for building the provider fixtures (`id → model_name`, §8.1).
    pub fn configs(&self) -> Vec<ModelConfig> {
        self.models.iter().map(|m| m.config.clone()).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub model_id: String,
    pub content: String,
}

/// Picks the winning candidate: validator for verifiable tasks, rubric otherwise
/// (§15.1.2). PR-03 and PR-02 provide the real implementations.
pub trait Selector: Send + Sync {
    fn select(&self, task: &Phase0Task, candidates: &[Candidate]) -> usize;
}

/// One reviewer's ranking of the candidates it is allowed to see.
pub trait PeerReviewer: Send + Sync {
    /// Candidate indices grouped by rank, best first; every visible index once.
    fn rank(
        &self,
        task: &Phase0Task,
        candidates: &[Candidate],
        visible: &[usize],
    ) -> Vec<Vec<usize>>;
}

/// Deterministic content-hash argmax. Mock flow only, never a measurement.
#[derive(Debug, Default)]
pub struct MockScoreSelector;

impl Selector for MockScoreSelector {
    fn select(&self, _task: &Phase0Task, candidates: &[Candidate]) -> usize {
        best_by_score(candidates)
    }
}

/// Deterministic content-hash ranking. Mock flow only, never a measurement.
#[derive(Debug, Default)]
pub struct MockPeerReviewer;

impl PeerReviewer for MockPeerReviewer {
    fn rank(
        &self,
        _task: &Phase0Task,
        candidates: &[Candidate],
        visible: &[usize],
    ) -> Vec<Vec<usize>> {
        let mut scored: Vec<(usize, f64)> = visible
            .iter()
            .map(|index| (*index, candidate_score(&candidates[*index].content)))
            .collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        // Group equal scores into the same rank.
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut previous: Option<f64> = None;
        for (index, score) in scored {
            match groups.last_mut() {
                Some(group) if previous == Some(score) => group.push(index),
                _ => groups.push(vec![index]),
            }
            previous = Some(score);
        }
        groups
    }
}

/// One task × seed under one arm.
#[derive(Debug, Clone, PartialEq)]
pub struct PairRun {
    pub answer: String,
    /// Every candidate the arm produced; `runs.jsonl` records their outcomes so
    /// `matrix.json` can correlate models from the same run (§15.1.10).
    pub candidates: Vec<Candidate>,
    /// LLM generation calls.
    pub generations: u32,
    /// Logical review calls: one per reviewer, even while the reviewer is a stub.
    pub review_requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl PairRun {
    /// Everything the budget counts under `equal-requests`.
    pub fn requests(&self) -> u32 {
        self.generations + self.review_requests
    }
}

/// Runs one arm at a time. Each arm is independent: no shared state, no
/// orchestrator, no consensus engine.
pub struct ArmRunner<'a> {
    provider: &'a dyn ModelProvider,
    portfolio: &'a Portfolio,
    selector: &'a dyn Selector,
    reviewer: &'a dyn PeerReviewer,
    protocol: Protocol,
}

impl<'a> ArmRunner<'a> {
    pub fn new(
        provider: &'a dyn ModelProvider,
        portfolio: &'a Portfolio,
        selector: &'a dyn Selector,
        reviewer: &'a dyn PeerReviewer,
        protocol: Protocol,
    ) -> Self {
        Self {
            provider,
            portfolio,
            selector,
            reviewer,
            protocol,
        }
    }

    pub async fn run(
        &self,
        arm: Arm,
        task: &Phase0Task,
        seed: u64,
    ) -> Result<PairRun, ProviderError> {
        let samples = self.protocol.samples(arm);
        match arm {
            Arm::SingleBestOfN => {
                let mut draft = self.sample_single(task, seed, arm, samples).await?;
                draft.answer = self.pick(task, &draft.candidates);
                Ok(draft.finish())
            }
            Arm::SingleSelfConsistency => {
                let mut draft = self.sample_single(task, seed, arm, samples).await?;
                draft.answer = draft.candidates[cluster_majority(&draft.candidates)]
                    .content
                    .clone();
                Ok(draft.finish())
            }
            Arm::PanelVerifyOnly => {
                let mut draft = self.sample_panel(task, seed, arm, samples).await?;
                draft.answer = self.pick(task, &draft.candidates);
                Ok(draft.finish())
            }
            Arm::PanelRank => self.panel_rank(task, seed).await,
        }
    }

    /// Arms A and C both delegate the pick to the injected selector (§15.1.2).
    fn pick(&self, task: &Phase0Task, candidates: &[Candidate]) -> String {
        let index = self.selector.select(task, candidates);
        candidates[index].content.clone()
    }

    /// Arm A and B: `samples` draws from the single best model.
    async fn sample_single(
        &self,
        task: &Phase0Task,
        seed: u64,
        arm: Arm,
        samples: usize,
    ) -> Result<Draft, ProviderError> {
        let model = self.portfolio.best_generation().clone();
        let mut draft = Draft::default();
        for sample in 0..samples {
            self.sample(&mut draft, arm, &model, task, seed, sample)
                .await?;
        }
        Ok(draft)
    }

    /// Arm C and D: `samples` draws from every model in the portfolio.
    async fn sample_panel(
        &self,
        task: &Phase0Task,
        seed: u64,
        arm: Arm,
        samples: usize,
    ) -> Result<Draft, ProviderError> {
        let mut draft = Draft::default();
        for model in self.portfolio.models() {
            for sample in 0..samples {
                self.sample(&mut draft, arm, model, task, seed, sample)
                    .await?;
            }
        }
        Ok(draft)
    }

    async fn sample(
        &self,
        draft: &mut Draft,
        arm: Arm,
        model: &PortfolioModel,
        task: &Phase0Task,
        seed: u64,
        sample: usize,
    ) -> Result<(), ProviderError> {
        let content = self
            .generate(
                draft,
                arm,
                model,
                task.prompt.clone(),
                sample_seed(seed, sample),
            )
            .await?;
        draft.candidates.push(Candidate {
            model_id: model.config.id.clone(),
            content,
        });
        Ok(())
    }

    /// One generation call with the arm's audited conditions, accounted on `draft`.
    async fn generate(
        &self,
        draft: &mut Draft,
        arm: Arm,
        model: &PortfolioModel,
        prompt: String,
        seed: u64,
    ) -> Result<String, ProviderError> {
        let conditions = self.protocol.arm(arm);
        let request = GenerationRequest {
            model: model.config.model_name.clone(),
            system_prompt: SYSTEM_PROMPT.to_string(),
            user_prompt: prompt,
            temperature: conditions.temperature,
            max_output_tokens: conditions.max_tokens,
            seed: Some(seed),
        };
        let response = self.provider.generate(request).await?;
        draft.generations += 1;
        draft.input_tokens += response.input_tokens.unwrap_or(0);
        draft.output_tokens += response.output_tokens.unwrap_or(0);
        Ok(response.content)
    }

    /// Peer review, rank aggregation, and synthesis only when the top rank ties.
    async fn panel_rank(&self, task: &Phase0Task, seed: u64) -> Result<PairRun, ProviderError> {
        let arm = Arm::PanelRank;
        let samples = self.protocol.samples(arm);
        let mut draft = self.sample_panel(task, seed, arm, samples).await?;

        // Every model reviews the candidates it did not produce (self-review ban, §3.4).
        let mut ranks: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for reviewer in self.portfolio.models() {
            let visible: Vec<usize> = draft
                .candidates
                .iter()
                .enumerate()
                .filter(|(_, candidate)| candidate.model_id != reviewer.config.id)
                .map(|(index, _)| index)
                .collect();
            if visible.is_empty() {
                continue;
            }
            let ranking = self.reviewer.rank(task, &draft.candidates, &visible);
            draft.review_requests += 1;
            for (position, group) in ranking.iter().enumerate() {
                for index in group {
                    ranks.entry(*index).or_default().push(position);
                }
            }
        }

        // Mean rank per candidate; lower is better, index breaks exact ties.
        let mut ranked: Vec<(usize, f64)> = ranks
            .iter()
            .map(|(index, positions)| {
                let mean = positions.iter().sum::<usize>() as f64 / positions.len() as f64;
                (*index, mean)
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        // A single-model portfolio leaves no candidate visible to its reviewer.
        let Some((best, best_mean)) = ranked.first().copied() else {
            draft.answer = draft
                .candidates
                .first()
                .map(|candidate| candidate.content.clone())
                .unwrap_or_default();
            return Ok(draft.finish());
        };
        let tied: Vec<usize> = ranked
            .iter()
            .filter(|(_, mean)| *mean == best_mean)
            .map(|(index, _)| *index)
            .collect();

        if tied.len() <= 1 {
            draft.answer = draft.candidates[best].content.clone();
            return Ok(draft.finish());
        }

        // Tie: synthesize from the tied candidates with a model that owns none of
        // them; when every model owns a tied candidate, the best one does it.
        let synthesizer = self
            .portfolio
            .models()
            .iter()
            .filter(|model| {
                tied.iter()
                    .all(|index| draft.candidates[*index].model_id != model.config.id)
            })
            .max_by(|a, b| {
                a.generation_quality
                    .partial_cmp(&b.generation_quality)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or_else(|| self.portfolio.best_generation())
            .clone();

        let prompt = tied
            .iter()
            .map(|index| draft.candidates[*index].content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        draft.answer = self
            .generate(
                &mut draft,
                arm,
                &synthesizer,
                prompt,
                sample_seed(seed, tied.len()),
            )
            .await?;
        Ok(draft.finish())
    }
}

#[derive(Debug, Default)]
struct Draft {
    candidates: Vec<Candidate>,
    answer: String,
    generations: u32,
    review_requests: u32,
    input_tokens: u64,
    output_tokens: u64,
}

impl Draft {
    fn finish(self) -> PairRun {
        PairRun {
            answer: self.answer,
            candidates: self.candidates,
            generations: self.generations,
            review_requests: self.review_requests,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
        }
    }
}

/// Self-consistency: biggest group of identical answers, earliest index on a tie.
fn cluster_majority(candidates: &[Candidate]) -> usize {
    let mut groups: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        let key = normalize(&candidate.content);
        let entry = groups.entry(key).or_insert((0, index));
        entry.0 += 1;
    }
    groups
        .values()
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
        .map(|(_, first)| *first)
        .unwrap_or(0)
}

fn normalize(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Deterministic pseudo-score in `[0, 1)`; a stand-in, not a rubric.
fn candidate_score(content: &str) -> f64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in content.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % 1_000_000) as f64 / 1_000_000.0
}

/// Highest score wins; the earliest candidate wins an exact tie.
fn best_by_score(candidates: &[Candidate]) -> usize {
    let mut best: Option<(usize, f64)> = None;
    for (index, candidate) in candidates.iter().enumerate() {
        let value = candidate_score(&candidate.content);
        if best.is_none_or(|(_, best_value)| value > best_value) {
            best = Some((index, value));
        }
    }
    best.map(|(index, _)| index).unwrap_or(0)
}

/// Distinct sampling seed per sample so `n` samples are not literally the same draw.
fn sample_seed(seed: u64, sample: usize) -> u64 {
    seed.wrapping_mul(1_000_003).wrapping_add(sample as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::BudgetProfile;
    use crate::dataset::Family;
    use crate::protocol::Equalization;
    use converge_providers::MockProvider;

    fn task() -> Phase0Task {
        Phase0Task {
            task_id: "gen-0001".to_string(),
            family: Family::Generation,
            task_type: crate::dataset::DatasetTaskType::Generation,
            prompt: "Summarize the text in three bullets.".to_string(),
            constraints: Vec::new(),
            expected_output: Some("- one\n- two\n- three".to_string()),
            code: None,
        }
    }

    fn portfolio() -> Portfolio {
        Portfolio::mock(3)
    }

    fn protocol(profile: BudgetProfile) -> Protocol {
        Protocol::derive(profile, &Equalization::default(), 3, 3).unwrap()
    }

    fn runner<'a>(
        provider: &'a MockProvider,
        portfolio: &'a Portfolio,
        selector: &'a dyn Selector,
        reviewer: &'a dyn PeerReviewer,
        profile: BudgetProfile,
    ) -> ArmRunner<'a> {
        ArmRunner::new(provider, portfolio, selector, reviewer, protocol(profile))
    }

    /// Strict ranking (no rank groups), so the planned budget is not disturbed
    /// by a synthesis call.
    #[derive(Debug, Default)]
    struct StrictReviewer;

    impl PeerReviewer for StrictReviewer {
        fn rank(
            &self,
            _task: &Phase0Task,
            candidates: &[Candidate],
            visible: &[usize],
        ) -> Vec<Vec<usize>> {
            let mut ordered: Vec<(usize, f64)> = visible
                .iter()
                .map(|index| (*index, candidate_score(&candidates[*index].content)))
                .collect();
            ordered.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            ordered.into_iter().map(|(index, _)| vec![index]).collect()
        }
    }

    /// Every visible candidate in one rank group: forces the tie path.
    #[derive(Debug, Default)]
    struct TiedReviewer;

    impl PeerReviewer for TiedReviewer {
        fn rank(
            &self,
            _task: &Phase0Task,
            _candidates: &[Candidate],
            visible: &[usize],
        ) -> Vec<Vec<usize>> {
            vec![visible.to_vec()]
        }
    }

    async fn run(arm: Arm, seed: u64) -> PairRun {
        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());
        runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &MockPeerReviewer,
            BudgetProfile::EqualGenerations,
        )
        .run(arm, &task(), seed)
        .await
        .unwrap()
    }

    /// A and B sample a single model: candidates differ only by sample index.
    #[tokio::test]
    async fn arms_a_and_b_use_only_the_best_model() {
        let portfolio = portfolio();
        let best = portfolio.best_generation().config.id.clone();
        for arm in [Arm::SingleBestOfN, Arm::SingleSelfConsistency] {
            let run = run(arm, 1).await;
            assert_eq!(run.candidates.len(), 6, "arm {arm}");
            assert_eq!(run.generations, 6);
            assert_eq!(run.review_requests, 0);
            assert_eq!(
                run.answer,
                format!("mock[{best}] Summarize the text in three bullets.")
            );
        }
    }

    /// C samples every model and never reviews.
    #[tokio::test]
    async fn arm_c_spans_the_whole_portfolio_without_review() {
        let run = run(Arm::PanelVerifyOnly, 1).await;
        assert_eq!(run.candidates.len(), 6); // 3 models × 2 samples
        assert_eq!(run.generations, 6);
        assert_eq!(run.review_requests, 0);
        assert_eq!(run.requests(), 6);
        assert_eq!(protocol(BudgetProfile::EqualGenerations).budget(), 6);
    }

    /// D spends part of an equal-requests budget on review (§15.1.3).
    #[tokio::test]
    async fn arm_d_reviews_once_per_model_and_respects_the_budget() {
        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());

        let equal_generations = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &StrictReviewer,
            BudgetProfile::EqualGenerations,
        )
        .run(Arm::PanelRank, &task(), 1)
        .await
        .unwrap();
        assert_eq!(equal_generations.generations, 6);
        assert_eq!(equal_generations.review_requests, 3);
        assert_eq!(equal_generations.candidates.len(), 6);

        let equal_requests = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &StrictReviewer,
            BudgetProfile::EqualRequests,
        )
        .run(Arm::PanelRank, &task(), 1)
        .await
        .unwrap();
        assert_eq!(equal_requests.generations, 3); // 3 models × 1 sample
        assert_eq!(equal_requests.review_requests, 3);
        assert_eq!(equal_requests.requests(), 6);
    }

    /// A top-rank tie adds exactly one synthesis generation (§15.1.2).
    #[tokio::test]
    async fn arm_d_synthesizes_only_on_a_tie() {
        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());
        let run = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &TiedReviewer,
            BudgetProfile::EqualGenerations,
        )
        .run(Arm::PanelRank, &task(), 1)
        .await
        .unwrap();

        assert_eq!(run.candidates.len(), 6);
        assert_eq!(run.generations, 7); // 6 planned + 1 synthesis
        assert_eq!(run.review_requests, 3);
        assert!(!run.answer.is_empty());
    }

    /// Self-consistency picks the majority answer, not the "best" one.
    #[test]
    fn cluster_majority_picks_the_biggest_group() {
        let candidates = vec![
            Candidate {
                model_id: "a".into(),
                content: "alpha".into(),
            },
            Candidate {
                model_id: "a".into(),
                content: "beta".into(),
            },
            Candidate {
                model_id: "a".into(),
                content: "  Beta \n".into(),
            },
        ];
        assert_eq!(cluster_majority(&candidates), 1);
    }

    #[tokio::test]
    async fn runs_are_deterministic() {
        for arm in [
            Arm::SingleBestOfN,
            Arm::SingleSelfConsistency,
            Arm::PanelVerifyOnly,
            Arm::PanelRank,
        ] {
            assert_eq!(run(arm, 7).await, run(arm, 7).await, "arm {arm}");
        }
    }

    #[test]
    fn portfolio_ranks_by_generation_quality() {
        let portfolio = portfolio();
        assert_eq!(portfolio.best_generation().config.id, "mock-1");
        assert_eq!(portfolio.models().len(), 3);
    }
}
