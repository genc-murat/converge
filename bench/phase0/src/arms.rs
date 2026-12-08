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

use async_trait::async_trait;
use converge_models::{ModelConfig, ProviderError, ProviderType};
use converge_providers::{GenerationRequest, ModelProvider};

use crate::cli::Arm;
use crate::dataset::{Family, Phase0Task};
use crate::judge::{block_id, nonce, review_with_repair};
use crate::protocol::Protocol;
use crate::summary::TaskScorer;

/// Bench-local system prompt; the §4.9 template text arrives with PR-02.
const SYSTEM_PROMPT: &str = "Answer the benchmark task. Reply with the answer only.";

const SYNTHESIS_SYSTEM_PROMPT: &str = "You synthesize the best single answer to the given task from the tied candidate answers. Output ONLY the final answer, with no commentary or explanation.";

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
    #[must_use]
    pub fn new(models: Vec<PortfolioModel>) -> Self {
        Self { models }
    }

    /// Deterministic stand-in portfolio for `--provider mock`: three small models
    /// from three families, quality 0.9 / 0.85 / 0.80.
    #[must_use]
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

    #[must_use]
    pub fn models(&self) -> &[PortfolioModel] {
        &self.models
    }

    /// Arm A's single model: highest `generation_quality`, ties broken by `id`.
    #[must_use]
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
    #[must_use]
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
#[async_trait]
pub trait Selector: Send + Sync {
    async fn select(&self, task: &Phase0Task, seed: u64, candidates: &[Candidate]) -> usize;
}

/// Outcome of one reviewer's ballot (§8.4: `groups = None` when repair fails).
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewVote {
    pub groups: Option<Vec<Vec<usize>>>,
    pub scores: BTreeMap<usize, f64>,
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One reviewer's ranking of the candidates it is allowed to see.
#[async_trait]
pub trait PeerReviewer: Send + Sync {
    /// Candidate indices grouped by rank, best first; every visible index once.
    async fn rank(
        &self,
        reviewer_model: &str,
        task: &Phase0Task,
        seed: u64,
        candidates: &[Candidate],
        visible: &[usize],
    ) -> ReviewVote;
}

/// Deterministic content-hash argmax. Mock flow only, never a measurement.
#[derive(Debug, Default)]
pub struct MockScoreSelector;

#[async_trait]
impl Selector for MockScoreSelector {
    async fn select(&self, _task: &Phase0Task, _seed: u64, candidates: &[Candidate]) -> usize {
        best_by_score(candidates)
    }
}

/// Deterministic content-hash ranking. Mock flow only, never a measurement.
#[derive(Debug, Default)]
pub struct MockPeerReviewer;

#[async_trait]
impl PeerReviewer for MockPeerReviewer {
    async fn rank(
        &self,
        _reviewer_model: &str,
        _task: &Phase0Task,
        _seed: u64,
        candidates: &[Candidate],
        visible: &[usize],
    ) -> ReviewVote {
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
        ReviewVote {
            groups: Some(groups),
            scores: BTreeMap::new(),
            requests: 1,
            input_tokens: 0,
            output_tokens: 0,
        }
    }
}

/// Real arm selector (§15.1.2): verifier score on `code`, portfolio model rubric on `generation`.
pub struct RealSelector<'a> {
    provider: &'a dyn ModelProvider,
    scorer: &'a dyn TaskScorer,
    model_name: String,
    temperature: f32,
}

impl<'a> RealSelector<'a> {
    pub fn new(
        provider: &'a dyn ModelProvider,
        scorer: &'a dyn TaskScorer,
        model_name: impl Into<String>,
        temperature: f32,
    ) -> Self {
        Self {
            provider,
            scorer,
            model_name: model_name.into(),
            temperature,
        }
    }
}

#[async_trait]
impl Selector for RealSelector<'_> {
    async fn select(&self, task: &Phase0Task, seed: u64, candidates: &[Candidate]) -> usize {
        if candidates.is_empty() {
            return 0;
        }
        match task.family {
            Family::Code => {
                let mut best: Option<(usize, f64)> = None;
                for (index, candidate) in candidates.iter().enumerate() {
                    let score = self.scorer.score(task, &candidate.content);
                    if best.is_none_or(|(_, best_score)| score > best_score) {
                        best = Some((index, score));
                    }
                }
                best.map(|(index, _)| index).unwrap_or(0)
            }
            Family::Generation => {
                let blocks: Vec<(String, String)> = candidates
                    .iter()
                    .enumerate()
                    .map(|(index, candidate)| {
                        (
                            block_id(&task.task_id, seed, index),
                            candidate.content.clone(),
                        )
                    })
                    .collect();
                let nonce = nonce(&task.task_id, seed);
                match review_with_repair(
                    self.provider,
                    &self.model_name,
                    task,
                    seed,
                    self.temperature,
                    &blocks,
                    &nonce,
                )
                .await
                {
                    Ok(reply) => {
                        let mut best: Option<(usize, f64)> = None;
                        for (index, (id, _)) in blocks.iter().enumerate() {
                            let score = reply.scores[id].normalized();
                            if best.is_none_or(|(_, best_score)| score > best_score) {
                                best = Some((index, score));
                            }
                        }
                        best.map(|(index, _)| index).unwrap_or(0)
                    }
                    Err((err, _, _, _)) => {
                        eprintln!(
                            "warning: selector {} on {} seed {seed} fell back to index 0: {err}",
                            self.model_name, task.task_id
                        );
                        0
                    }
                }
            }
        }
    }
}

/// Real LLM peer reviewer (§15.1.2, §4.9): asks `reviewer_model` to rank visible candidates.
pub struct LlmPeerReviewer<'a> {
    provider: &'a dyn ModelProvider,
    temperature: f32,
}

impl<'a> LlmPeerReviewer<'a> {
    pub fn new(provider: &'a dyn ModelProvider, temperature: f32) -> Self {
        Self {
            provider,
            temperature,
        }
    }
}

#[async_trait]
impl PeerReviewer for LlmPeerReviewer<'_> {
    async fn rank(
        &self,
        reviewer_model: &str,
        task: &Phase0Task,
        seed: u64,
        candidates: &[Candidate],
        visible: &[usize],
    ) -> ReviewVote {
        if visible.is_empty() {
            return ReviewVote {
                groups: Some(Vec::new()),
                scores: BTreeMap::new(),
                requests: 0,
                input_tokens: 0,
                output_tokens: 0,
            };
        }
        let blocks: Vec<(String, String)> = visible
            .iter()
            .enumerate()
            .map(|(pos, &cand_idx)| {
                (
                    block_id(&task.task_id, seed, pos),
                    candidates[cand_idx].content.clone(),
                )
            })
            .collect();
        let nonce = nonce(&task.task_id, seed);
        match review_with_repair(
            self.provider,
            reviewer_model,
            task,
            seed,
            self.temperature,
            &blocks,
            &nonce,
        )
        .await
        {
            Ok(reply) => {
                let mut scores_by_index = BTreeMap::new();
                let mut scored: Vec<(usize, u32)> = visible
                    .iter()
                    .zip(&blocks)
                    .map(|(&cand_idx, (id, _))| {
                        let r = reply.scores[id];
                        scores_by_index.insert(cand_idx, r.normalized());
                        let raw = u32::from(r.correctness) * 15
                            + u32::from(r.completeness) * 40
                            + u32::from(r.reasoning) * 10
                            + u32::from(r.practicality) * 35;
                        (cand_idx, raw)
                    })
                    .collect();
                scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

                let mut groups: Vec<Vec<usize>> = Vec::new();
                let mut previous: Option<u32> = None;
                for (cand_idx, raw) in scored {
                    match groups.last_mut() {
                        Some(group) if previous == Some(raw) => group.push(cand_idx),
                        _ => groups.push(vec![cand_idx]),
                    }
                    previous = Some(raw);
                }
                ReviewVote {
                    groups: Some(groups),
                    scores: scores_by_index,
                    requests: reply.requests,
                    input_tokens: reply.input_tokens,
                    output_tokens: reply.output_tokens,
                }
            }
            Err((err, requests, input_tokens, output_tokens)) => {
                eprintln!(
                    "warning: reviewer {reviewer_model} dropped on {} seed {seed}: {err}",
                    task.task_id
                );
                ReviewVote {
                    groups: None,
                    scores: BTreeMap::new(),
                    requests,
                    input_tokens,
                    output_tokens,
                }
            }
        }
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
    #[must_use]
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
    verifier: Option<&'a dyn TaskScorer>,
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
            verifier: None,
            protocol,
        }
    }

    pub fn with_verifier(mut self, verifier: &'a dyn TaskScorer) -> Self {
        self.verifier = Some(verifier);
        self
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
                draft.answer = self.pick(task, seed, &draft.candidates).await;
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
                draft.answer = self.pick(task, seed, &draft.candidates).await;
                Ok(draft.finish())
            }
            Arm::PanelRank => self.panel_rank(task, seed).await,
        }
    }

    /// Arms A and C both delegate the pick to the injected selector (§15.1.2).
    async fn pick(&self, task: &Phase0Task, seed: u64, candidates: &[Candidate]) -> String {
        let index = self.selector.select(task, seed, candidates).await;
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
                SYSTEM_PROMPT,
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
        system_prompt: &str,
        prompt: String,
        seed: u64,
    ) -> Result<String, ProviderError> {
        let conditions = self.protocol.arm(arm);
        let request = GenerationRequest {
            model: model.config.model_name.clone(),
            system_prompt: system_prompt.to_string(),
            user_prompt: prompt,
            temperature: conditions.temperature,
            max_output_tokens: conditions.max_tokens,
            seed: Some(seed),
            response_format: None,
            endpoint_id: Some(model.config.id.clone()),
        };
        let mut attempt = 0u8;
        let response = loop {
            match self.provider.generate(request.clone()).await {
                Ok(response) => break response,
                Err(err) if err.is_retryable() && attempt < 2 => {
                    attempt += 1;
                    eprintln!(
                        "note: {} {} retry {attempt}/2 after transient error: {err}",
                        arm, model.config.id
                    );
                }
                Err(err) => return Err(err),
            }
        };
        draft.generations += 1;
        draft.input_tokens += response.input_tokens.unwrap_or(0);
        draft.output_tokens += response.output_tokens.unwrap_or(0);
        Ok(response.content)
    }

    /// Verify-first filtering, profile-weighted leniency-normalized peer review, and gated
    /// synthesis only when the top score ties (Consensus v2).
    async fn panel_rank(&self, task: &Phase0Task, seed: u64) -> Result<PairRun, ProviderError> {
        let arm = Arm::PanelRank;
        let samples = self.protocol.samples(arm);
        let mut draft = self.sample_panel(task, seed, arm, samples).await?;

        // 1. Verify-first filter for verifiable (`code`) tasks when a verifier is attached.
        let mut pool_indices: Vec<usize> = (0..draft.candidates.len()).collect();
        let mut verifier_scores: Option<Vec<f64>> = None;
        if task.family == Family::Code {
            if let Some(verifier) = self.verifier {
                let scores: Vec<f64> = draft
                    .candidates
                    .iter()
                    .map(|candidate| verifier.score(task, &candidate.content))
                    .collect();
                let max_v = scores.iter().copied().fold(0.0_f64, f64::max);
                if max_v > 0.0 {
                    let best: Vec<usize> = scores
                        .iter()
                        .enumerate()
                        .filter(|(_, score)| (**score - max_v).abs() < 1e-12)
                        .map(|(index, _)| index)
                        .collect();
                    if best.len() == 1 || identical_code(&draft.candidates, &best) {
                        draft.answer = draft.candidates[best[0]].content.clone();
                        return Ok(draft.finish());
                    }
                    pool_indices = best;
                }
                verifier_scores = Some(scores);
            }
        }

        // 2. Peer review over `pool_indices` (self-review ban, §3.4), with profile weights
        //    and leniency-centered rubric scores.
        let mut stats: BTreeMap<usize, (f64, f64, f64)> = BTreeMap::new();
        let mut saw_real_scores = false;
        for reviewer in self.portfolio.models() {
            let visible: Vec<usize> = pool_indices
                .iter()
                .copied()
                .filter(|&index| draft.candidates[index].model_id != reviewer.config.id)
                .collect();
            if visible.is_empty() {
                continue;
            }
            let vote = self
                .reviewer
                .rank(
                    &reviewer.config.model_name,
                    task,
                    seed,
                    &draft.candidates,
                    &visible,
                )
                .await;
            draft.review_requests += vote.requests;
            draft.input_tokens += vote.input_tokens;
            draft.output_tokens += vote.output_tokens;
            if let Some(ranking) = vote.groups {
                let weight = reviewer.generation_quality.max(0.01);
                let has_scores = !vote.scores.is_empty();
                if has_scores {
                    saw_real_scores = true;
                }
                let mean_score = if has_scores {
                    vote.scores.values().sum::<f64>() / vote.scores.len() as f64
                } else {
                    0.0
                };
                let levels = ranking.len();
                for (position, group) in ranking.iter().enumerate() {
                    let norm_rank = if levels <= 1 {
                        0.0
                    } else {
                        position as f64 / (levels - 1) as f64
                    };
                    for &index in group {
                        let centered = vote
                            .scores
                            .get(&index)
                            .map_or(0.0, |score| score - mean_score);
                        let entry = stats.entry(index).or_insert((0.0, 0.0, 0.0));
                        entry.0 += weight;
                        entry.1 += weight * norm_rank;
                        entry.2 += weight * centered;
                    }
                }
            }
        }

        let mut ranked: Vec<(usize, f64)> = stats
            .into_iter()
            .filter(|(_, (w_sum, _, _))| *w_sum > 0.0)
            .map(|(index, (w_sum, rank_sum, centered_sum))| {
                let weighted_norm_rank = rank_sum / w_sum;
                let weighted_centered = centered_sum / w_sum;
                let combined = (1.0 - weighted_norm_rank) + weighted_centered;
                (index, combined)
            })
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        // A single-model portfolio or all-dropped panel keeps the best available candidate.
        let Some((best, best_combined)) = ranked.first().copied() else {
            let fallback_idx = pool_indices.first().copied().unwrap_or(0);
            draft.answer = draft
                .candidates
                .get(fallback_idx)
                .map(|candidate| candidate.content.clone())
                .unwrap_or_default();
            return Ok(draft.finish());
        };
        let tied: Vec<usize> = ranked
            .iter()
            .filter(|(_, score)| (best_combined - *score).abs() <= 1e-9)
            .map(|(index, _)| *index)
            .collect();

        if tied.len() <= 1 {
            draft.answer = draft.candidates[best].content.clone();
            return Ok(draft.finish());
        }

        // 3. Gated tie synthesis: pick the best tied candidate as safe fallback and require
        //    synthesis `S` to beat or match (for code) the fallback before accepting it.
        let model_quality = |model_id: &str| -> f64 {
            self.portfolio
                .models()
                .iter()
                .find(|model| model.config.id == model_id)
                .map_or(0.0, |model| model.generation_quality)
        };
        let best_tied = *tied
            .iter()
            .max_by(|&&a, &&b| {
                model_quality(&draft.candidates[a].model_id)
                    .total_cmp(&model_quality(&draft.candidates[b].model_id))
                    .then_with(|| b.cmp(&a))
            })
            .expect("tied is non-empty");
        let max_tied_quality = model_quality(&draft.candidates[best_tied].model_id);

        let synthesizer = self
            .portfolio
            .models()
            .iter()
            .filter(|model| {
                tied.iter()
                    .all(|index| draft.candidates[*index].model_id != model.config.id)
                    && model.generation_quality >= 0.9 * max_tied_quality
            })
            .max_by(|a, b| a.generation_quality.total_cmp(&b.generation_quality))
            .unwrap_or_else(|| self.portfolio.best_generation())
            .clone();

        let mut prompt = format!("TASK:\n{}\n\n", task.prompt);
        for (idx, cand_idx) in tied.iter().enumerate() {
            prompt.push_str(&format!(
                "CANDIDATE {}:\n{}\n\n",
                idx + 1,
                draft.candidates[*cand_idx].content
            ));
        }
        prompt.push_str(
            "Produce one final answer to TASK combining the strongest parts of the tied \
             candidates. Output ONLY the final answer (for code tasks, output only valid \
             Rust code with no explanation or markdown prose).",
        );
        let synth_text = self
            .generate(
                &mut draft,
                arm,
                &synthesizer,
                SYNTHESIS_SYSTEM_PROMPT,
                prompt,
                sample_seed(seed, tied.len()),
            )
            .await?;

        let fallback_content = draft.candidates[best_tied].content.clone();
        match (task.family, self.verifier) {
            (Family::Code, Some(verifier)) => {
                let fallback_v = verifier_scores
                    .as_ref()
                    .map_or_else(|| verifier.score(task, &fallback_content), |v| v[best_tied]);
                let synth_v = verifier.score(task, &synth_text);
                draft.answer = if synth_v >= fallback_v {
                    synth_text
                } else {
                    fallback_content
                };
            }
            (Family::Generation, _) if saw_real_scores => {
                let gate_reviewer = self
                    .portfolio
                    .models()
                    .iter()
                    .find(|model| model.config.id != synthesizer.config.id)
                    .unwrap_or_else(|| self.portfolio.best_generation());
                let pair_cands = [
                    Candidate {
                        model_id: synthesizer.config.id.clone(),
                        content: synth_text.clone(),
                    },
                    draft.candidates[best_tied].clone(),
                ];
                let vote = self
                    .reviewer
                    .rank(
                        &gate_reviewer.config.model_name,
                        task,
                        sample_seed(seed, tied.len() + 1),
                        &pair_cands,
                        &[0, 1],
                    )
                    .await;
                draft.review_requests += vote.requests;
                draft.input_tokens += vote.input_tokens;
                draft.output_tokens += vote.output_tokens;
                let synth_wins = match (vote.scores.get(&0), vote.scores.get(&1)) {
                    (Some(s_synth), Some(s_fallback)) => s_synth > s_fallback,
                    _ => false,
                };
                draft.answer = if synth_wins {
                    synth_text
                } else {
                    fallback_content
                };
            }
            _ => {
                draft.answer = synth_text;
            }
        }
        Ok(draft.finish())
    }
}

fn identical_code(candidates: &[Candidate], indices: &[usize]) -> bool {
    let Some(&first) = indices.first() else {
        return true;
    };
    let expected = crate::code::extract_code(&candidates[first].content).trim();
    indices[1..]
        .iter()
        .all(|&index| crate::code::extract_code(&candidates[index].content).trim() == expected)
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

    #[async_trait]
    impl PeerReviewer for StrictReviewer {
        async fn rank(
            &self,
            _reviewer_model: &str,
            _task: &Phase0Task,
            _seed: u64,
            candidates: &[Candidate],
            visible: &[usize],
        ) -> ReviewVote {
            let mut ordered: Vec<(usize, f64)> = visible
                .iter()
                .map(|index| (*index, candidate_score(&candidates[*index].content)))
                .collect();
            ordered.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            ReviewVote {
                groups: Some(ordered.into_iter().map(|(index, _)| vec![index]).collect()),
                scores: BTreeMap::new(),
                requests: 1,
                input_tokens: 0,
                output_tokens: 0,
            }
        }
    }

    /// Every visible candidate in one rank group: forces the tie path.
    #[derive(Debug, Default)]
    struct TiedReviewer;

    #[async_trait]
    impl PeerReviewer for TiedReviewer {
        async fn rank(
            &self,
            _reviewer_model: &str,
            _task: &Phase0Task,
            _seed: u64,
            _candidates: &[Candidate],
            visible: &[usize],
        ) -> ReviewVote {
            ReviewVote {
                groups: Some(vec![visible.to_vec()]),
                scores: BTreeMap::new(),
                requests: 1,
                input_tokens: 0,
                output_tokens: 0,
            }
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

    struct StubScorer;
    impl TaskScorer for StubScorer {
        fn score(&self, _task: &Phase0Task, answer: &str) -> f64 {
            if answer.contains("good") { 1.0 } else { 0.0 }
        }
    }

    struct ScriptedProvider {
        replies: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ModelProvider for ScriptedProvider {
        async fn generate(
            &self,
            _request: GenerationRequest,
        ) -> Result<converge_providers::GenerationResponse, ProviderError> {
            let mut guard = self.replies.lock().unwrap();
            let content = if guard.is_empty() {
                "not json".to_string()
            } else {
                guard.remove(0)
            };
            Ok(converge_providers::GenerationResponse {
                content,
                finish_reason: converge_models::FinishReason::Stop,
                input_tokens: Some(12),
                output_tokens: Some(6),
                latency_ms: 1,
            })
        }

        async fn health_check(&self) -> Result<converge_models::ProviderHealth, ProviderError> {
            Ok(converge_models::ProviderHealth {
                healthy: true,
                latency_ms: None,
                message: None,
            })
        }
    }

    #[tokio::test]
    async fn real_selector_picks_verifier_winner_on_code() {
        let mut code_task = task();
        code_task.task_id = "code-0001".to_string();
        code_task.family = Family::Code;
        let provider = ScriptedProvider {
            replies: std::sync::Mutex::new(Vec::new()),
        };
        let selector = RealSelector::new(&provider, &StubScorer, "unused", 0.2);
        let candidates = vec![
            Candidate {
                model_id: "m1".into(),
                content: "bad".into(),
            },
            Candidate {
                model_id: "m2".into(),
                content: "good".into(),
            },
        ];
        assert_eq!(selector.select(&code_task, 0, &candidates).await, 1);
    }

    #[tokio::test]
    async fn real_selector_and_llm_reviewer_rank_and_handle_repair_and_drop() {
        let gen_task = task();
        let id0 = block_id(&gen_task.task_id, 0, 0);
        let id1 = block_id(&gen_task.task_id, 0, 1);
        let valid = format!(
            r#"{{"scores":[{{"candidate_id":"{id0}","correctness":4,"completeness":4,"reasoning":4,"practicality":4}},{{"candidate_id":"{id1}","correctness":9,"completeness":9,"reasoning":9,"practicality":9}}]}}"#
        );

        let provider = ScriptedProvider {
            replies: std::sync::Mutex::new(vec!["bad json".to_string(), valid.clone()]),
        };
        let selector = RealSelector::new(&provider, &StubScorer, "best-model", 0.2);
        let candidates = vec![
            Candidate {
                model_id: "m1".into(),
                content: "first".into(),
            },
            Candidate {
                model_id: "m2".into(),
                content: "second".into(),
            },
        ];
        assert_eq!(selector.select(&gen_task, 0, &candidates).await, 1);

        let rev_provider = ScriptedProvider {
            replies: std::sync::Mutex::new(vec!["bad".to_string(), valid]),
        };
        let reviewer = LlmPeerReviewer::new(&rev_provider, 0.2);
        let vote = reviewer
            .rank("rev-model", &gen_task, 0, &candidates, &[0, 1])
            .await;
        assert_eq!(vote.groups, Some(vec![vec![1], vec![0]]));
        assert!((vote.scores[&0] - 0.4).abs() < 1e-9);
        assert!((vote.scores[&1] - 0.9).abs() < 1e-9);
        assert_eq!(vote.requests, 2);
        assert_eq!(vote.input_tokens, 24);
        assert_eq!(vote.output_tokens, 12);

        let drop_provider = ScriptedProvider {
            replies: std::sync::Mutex::new(vec!["bad1".to_string(), "bad2".to_string()]),
        };
        let drop_reviewer = LlmPeerReviewer::new(&drop_provider, 0.2);
        let dropped = drop_reviewer
            .rank("rev-model", &gen_task, 0, &candidates, &[0, 1])
            .await;
        assert_eq!(dropped.groups, None);
        assert!(dropped.scores.is_empty());
        assert_eq!(dropped.requests, 2);
    }

    #[tokio::test]
    async fn panel_rank_verify_first_short_circuits_sole_passing_code() {
        struct Mock2Passes;
        impl TaskScorer for Mock2Passes {
            fn score(&self, _task: &Phase0Task, answer: &str) -> f64 {
                if answer.contains("mock[mock-2]") {
                    1.0
                } else {
                    0.0
                }
            }
        }
        struct PanicReviewer;
        #[async_trait]
        impl PeerReviewer for PanicReviewer {
            async fn rank(
                &self,
                _reviewer_model: &str,
                _task: &Phase0Task,
                _seed: u64,
                _candidates: &[Candidate],
                _visible: &[usize],
            ) -> ReviewVote {
                panic!("peer reviewer must not be called when verify-first yields one unique pass");
            }
        }

        let mut code_task = task();
        code_task.task_id = "code-0001".to_string();
        code_task.family = Family::Code;
        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());
        let verifier = Mock2Passes;
        let run = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &PanicReviewer,
            BudgetProfile::EqualRequests,
        )
        .with_verifier(&verifier)
        .run(Arm::PanelRank, &code_task, 0)
        .await
        .unwrap();

        assert_eq!(run.review_requests, 0);
        assert!(run.answer.contains("mock[mock-2]"));
    }

    #[tokio::test]
    async fn panel_rank_gated_synthesis_rejects_broken_code_synthesis() {
        struct Mock1And3Pass;
        impl TaskScorer for Mock1And3Pass {
            fn score(&self, _task: &Phase0Task, answer: &str) -> f64 {
                if (answer.contains("mock[mock-1]") || answer.contains("mock[mock-3]"))
                    && !answer.contains("CANDIDATE")
                {
                    1.0
                } else {
                    0.0
                }
            }
        }

        let mut code_task = task();
        code_task.task_id = "code-0002".to_string();
        code_task.family = Family::Code;
        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());
        let verifier = Mock1And3Pass;
        let run = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &TiedReviewer,
            BudgetProfile::EqualRequests,
        )
        .with_verifier(&verifier)
        .run(Arm::PanelRank, &code_task, 0)
        .await
        .unwrap();

        assert_eq!(run.generations, 4); // 3 planned + 1 attempted synthesis
        // Gated fallback picks best-quality passing tied model (`mock-1`), rejecting broken synthesis.
        assert!(run.answer.contains("mock[mock-1]"));
        assert!(!run.answer.contains("CANDIDATE"));
    }

    #[tokio::test]
    async fn panel_rank_centered_scores_break_ties_and_cancel_leniency_bias() {
        struct CenteredReviewer {
            bias: f64,
        }
        #[async_trait]
        impl PeerReviewer for CenteredReviewer {
            async fn rank(
                &self,
                reviewer_model: &str,
                _task: &Phase0Task,
                _seed: u64,
                _candidates: &[Candidate],
                visible: &[usize],
            ) -> ReviewVote {
                let mut scores = BTreeMap::new();
                // Equal ordinal rank (all tied in groups) except reviewer gives explicit rubric margin:
                // cand 1 outperforms cand 0 by +0.25 under mock-3, while mock-1 and mock-2 both
                // rate cand 1 slightly below/equal to cand 0 or absent: specifically ensure cand 1 wins
                // purely via centered margin regardless of additive `bias`.
                for &idx in visible {
                    let base = match (reviewer_model, idx) {
                        (_, 1) => 0.85,
                        (_, 0) => 0.60,
                        _ => 0.40,
                    };
                    scores.insert(idx, base + self.bias);
                }
                let mut ordered: Vec<(usize, f64)> =
                    visible.iter().map(|&idx| (idx, scores[&idx])).collect();
                ordered.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                // Force an exact rank tie across the visible items so only centered rubric scores separate 1 from 0.
                let groups = vec![ordered.into_iter().map(|(idx, _)| idx).collect()];
                ReviewVote {
                    groups: Some(groups),
                    scores,
                    requests: 1,
                    input_tokens: 0,
                    output_tokens: 0,
                }
            }
        }

        let portfolio = portfolio();
        let provider = MockProvider::from_models(&portfolio.configs());
        let run_unshifted = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &CenteredReviewer { bias: 0.0 },
            BudgetProfile::EqualRequests,
        )
        .run(Arm::PanelRank, &task(), 0)
        .await
        .unwrap();
        let run_shifted = runner(
            &provider,
            &portfolio,
            &MockScoreSelector,
            &CenteredReviewer { bias: 0.15 },
            BudgetProfile::EqualRequests,
        )
        .run(Arm::PanelRank, &task(), 0)
        .await
        .unwrap();

        // Candidate 1 (`mock-2`) wins deterministically via centered score without synthesis.
        assert!(run_unshifted.answer.contains("mock[mock-2]"));
        assert_eq!(run_unshifted.generations, 3);
        assert_eq!(run_shifted.answer, run_unshifted.answer);
        assert_eq!(run_shifted.generations, 3);
    }
}
