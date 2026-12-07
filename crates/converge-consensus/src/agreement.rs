//! `rater_agreement`: how far the reviewers agree with each other (DESIGN §4.3.1).
//!
//! Full mode compares the reviewers' orders pairwise: a pair of candidates two reviewers
//! both ranked is concordant or discordant, and a tie withdraws it from the count and the
//! denominator alike. Compact mode's rank is binary, so it compares the absolute rubric
//! scores of the same candidate instead. When a mode has nothing to compare it falls
//! back — full to compact, then to the neutral `0.5` of `insufficient_agreement_data`
//! (§14.1 test 17) — and the fallback travels out with the value.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use converge_models::{
    Candidate, CheckStatus, RankGroup, TaskType, ValidationState, ValidationStatus,
};
use uuid::Uuid;

use crate::ranking::Mode;

/// One reviewer's contribution: the ranks it gave and the absolute score `S_i` behind
/// them (§4.1). The score map is ordered so the sums are reproducible on replay.
#[derive(Debug)]
pub struct ReviewVote {
    pub ranking: Vec<RankGroup>,
    /// `S_i` per candidate; the compact formula reads these.
    pub scores: BTreeMap<Uuid, f64>,
}

/// The agreement and whether it needed the neutral fallback.
#[derive(Debug)]
pub struct Agreement {
    pub value: f64,
    /// `insufficient_agreement_data`: neither formula could be computed, so `value` is
    /// the neutral `0.5` (§4.3.1).
    pub insufficient_data: bool,
}

impl Agreement {
    fn neutral() -> Self {
        Self {
            value: 0.5,
            insufficient_data: true,
        }
    }
}

/// §4.3.1: the review panel's agreement, `0` (no agreement) to `1` (full agreement).
#[must_use]
pub fn rater_agreement(votes: &[ReviewVote], mode: Mode) -> Agreement {
    let ordered = if mode == Mode::Full {
        concordance(votes)
    } else {
        None
    };
    match ordered.or_else(|| spread(votes)) {
        Some(value) => Agreement {
            value,
            insufficient_data: false,
        },
        None => Agreement::neutral(),
    }
}

/// §4.3.1 full mode: `ΣC / (ΣC + ΣD)` over the shared pairs of every reviewer pair;
/// `None` when no pair is comparable.
fn concordance(votes: &[ReviewVote]) -> Option<f64> {
    let ranks: Vec<BTreeMap<Uuid, u8>> = votes.iter().map(ranks_of).collect();
    let (mut concordant, mut discordant) = (0, 0);
    for (index, left) in ranks.iter().enumerate() {
        for right in &ranks[index + 1..] {
            // The candidates both reviewers ranked: a shared pair is a pair of these.
            let shared: Vec<(u8, u8)> = left
                .iter()
                .filter_map(|(id, rank)| right.get(id).map(|other| (*rank, *other)))
                .collect();
            for (position, (left_a, right_a)) in shared.iter().enumerate() {
                for (left_b, right_b) in &shared[position + 1..] {
                    match (left_a.cmp(left_b), right_a.cmp(right_b)) {
                        // A tie on either side says nothing about the pair (§4.3.1).
                        (Ordering::Equal, _) | (_, Ordering::Equal) => {}
                        (one, other) if one == other => concordant += 1,
                        _ => discordant += 1,
                    }
                }
            }
        }
    }
    (concordant + discordant > 0).then(|| concordant as f64 / (concordant + discordant) as f64)
}

/// §4.3.1 compact mode: `1 − mean(|S_i − S_j|) / 10` over the candidates two reviewers
/// both scored; a candidate with a single score is skipped.
fn spread(votes: &[ReviewVote]) -> Option<f64> {
    let mut by_candidate: BTreeMap<Uuid, Vec<f64>> = BTreeMap::new();
    for vote in votes {
        for (id, score) in &vote.scores {
            by_candidate.entry(*id).or_default().push(*score);
        }
    }

    let (mut total, mut pairs) = (0.0, 0usize);
    for scores in by_candidate.values() {
        for (position, left) in scores.iter().enumerate() {
            for right in &scores[position + 1..] {
                total += (left - right).abs();
                pairs += 1;
            }
        }
    }
    (pairs > 0).then(|| 1.0 - (total / pairs as f64) / 10.0)
}

/// The rank each candidate got, from its group (§4.2.1 admits one group per candidate).
fn ranks_of(vote: &ReviewVote) -> BTreeMap<Uuid, u8> {
    vote.ranking
        .iter()
        .flat_map(|group| group.candidate_ids.iter().map(move |id| (*id, group.rank)))
        .collect()
}

/// The answer clusters' agreement and whether the panel had a single voice (§4.3.2).
#[derive(Debug)]
pub struct AnswerAgreement {
    pub value: f64,
    /// `answer_agreement_degenerate`: one family spoke alone, so the value is not answer
    /// consensus (§4.3.2).
    pub degenerate: bool,
}

fn answer_clusters<'a>(
    candidates: &'a [Candidate],
    task_type: TaskType,
    validators: &[String],
    families: &HashMap<String, String>,
) -> (Vec<Vec<&'a Candidate>>, usize) {
    let representatives = representatives(candidates, families);
    let total = representatives.len();
    let clusters = match (task_type, validators.is_empty()) {
        (TaskType::Classification, _) => clusters_by_key(&representatives, |candidate| {
            candidate.content.trim().to_string()
        }),
        (TaskType::Code, false) => clusters_by_key(&representatives, |candidate| {
            candidate.validation.as_ref().map(output)
        }),
        _ => clusters_by_similarity(&representatives, threshold(task_type)),
    };
    (clusters, total)
}

/// §4.3.2: the share of the largest answer cluster among the family representatives.
///
/// Same-family candidates collapse to one representative — the lowest `candidate_id` —
/// so one family cannot vote twice. Classification compares labels, Code with validators
/// compares validator output, and everything else (including Code without validators)
/// clusters answers by 5-gram Jaccard against the task type's threshold.
pub fn answer_agreement(
    candidates: &[Candidate],
    task_type: TaskType,
    validators: &[String],
    families: &HashMap<String, String>,
) -> AnswerAgreement {
    let (clusters, total) = answer_clusters(candidates, task_type, validators, families);
    if total <= 1 {
        // §4.3.2: one voice is reported as full agreement but flagged as degenerate; a
        // round with fewer than three candidates ends before this (§3.5).
        return AnswerAgreement {
            value: 1.0,
            degenerate: true,
        };
    }
    let largest = clusters.iter().map(Vec::len).max().unwrap_or(0);
    AnswerAgreement {
        value: largest as f64 / total as f64,
        degenerate: false,
    }
}

fn validation_priority(candidate: &Candidate) -> u8 {
    match candidate
        .validation
        .as_ref()
        .map_or(ValidationState::NotConfigured, |v| v.status)
    {
        ValidationState::Passed => 0,
        ValidationState::NotConfigured | ValidationState::Skipped => 1,
        ValidationState::Failed => 2,
    }
}

/// §14.3 / P2-10: selects a deterministic winning candidate from the largest
/// `answer_agreement` cluster, returning `(winner, cluster_votes, total_votes)`.
/// Ties break by whether a cluster holds a `Passed` validation, then lowest
/// `candidate_id`.
#[must_use]
pub fn majority_winner<'a>(
    candidates: &'a [Candidate],
    task_type: TaskType,
    validators: &[String],
    families: &HashMap<String, String>,
) -> Option<(&'a Candidate, usize, usize)> {
    let (clusters, total) = answer_clusters(candidates, task_type, validators, families);
    if total == 0 {
        return None;
    }
    let winning_cluster = clusters.iter().max_by(|left, right| {
        let left_passed = left
            .iter()
            .any(|candidate| validation_priority(candidate) == 0);
        let right_passed = right
            .iter()
            .any(|candidate| validation_priority(candidate) == 0);
        let left_min_id = left.iter().map(|candidate| candidate.id).min();
        let right_min_id = right.iter().map(|candidate| candidate.id).min();
        left.len()
            .cmp(&right.len())
            .then_with(|| left_passed.cmp(&right_passed))
            // `Reverse` ordering on Uuid so earlier (smaller) candidate IDs win ties.
            .then_with(|| right_min_id.cmp(&left_min_id))
    })?;
    let winner = winning_cluster.iter().copied().min_by(|left, right| {
        validation_priority(left)
            .cmp(&validation_priority(right))
            .then_with(|| left.id.cmp(&right.id))
    })?;
    Some((winner, winning_cluster.len(), total))
}

/// §4.3.2: one representative per family, the lowest `candidate_id` in it, in
/// `candidate_id` order so the clustering that visits them is reproducible. A model the
/// portfolio does not name stands for itself, so an unknown family never merges votes.
fn representatives<'a>(
    candidates: &'a [Candidate],
    families: &HashMap<String, String>,
) -> Vec<&'a Candidate> {
    let mut elected: BTreeMap<&str, &Candidate> = BTreeMap::new();
    for candidate in candidates {
        let family = families
            .get(&candidate.model_id)
            .map_or(candidate.model_id.as_str(), String::as_str);
        match elected.get(family) {
            Some(current) if current.id <= candidate.id => {}
            _ => {
                elected.insert(family, candidate);
            }
        }
    }
    let mut representatives: Vec<&Candidate> = elected.into_values().collect();
    representatives.sort_by_key(|candidate| candidate.id);
    representatives
}

/// §4.3.2: the validator output that decides agreement — the state plus the name and
/// status of every check. Free-text `details` is diagnostic and stays out, so two
/// answers failing the same check are one cluster whatever the message says.
fn output(validation: &ValidationStatus) -> (ValidationState, Vec<(String, CheckStatus)>) {
    (
        validation.status,
        validation
            .checks
            .iter()
            .map(|check| (check.name.clone(), check.status))
            .collect(),
    )
}

/// Groups the candidates whose signature is equal, in first-seen order.
fn clusters_by_key<'a, K: PartialEq>(
    candidates: &[&'a Candidate],
    key: impl Fn(&'a Candidate) -> K,
) -> Vec<Vec<&'a Candidate>> {
    let mut clusters: Vec<(K, Vec<&'a Candidate>)> = Vec::new();
    for candidate in candidates {
        let signature = key(candidate);
        match clusters
            .iter_mut()
            .find(|(existing, _)| *existing == signature)
        {
            Some((_, members)) => members.push(*candidate),
            None => clusters.push((signature, vec![*candidate])),
        }
    }
    clusters.into_iter().map(|(_, members)| members).collect()
}

/// §4.3.2: a candidate joins the first cluster it is similar enough to.
fn clusters_by_similarity<'a>(
    candidates: &[&'a Candidate],
    threshold: f64,
) -> Vec<Vec<&'a Candidate>> {
    let sets: Vec<BTreeSet<String>> = candidates
        .iter()
        .map(|candidate| grams(&candidate.content))
        .collect();
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for index in 0..candidates.len() {
        match clusters
            .iter_mut()
            .find(|cluster| similarity(&sets[cluster[0]], &sets[index]) >= threshold)
        {
            Some(cluster) => cluster.push(index),
            None => clusters.push(vec![index]),
        }
    }
    clusters
        .into_iter()
        .map(|cluster| cluster.into_iter().map(|index| candidates[index]).collect())
        .collect()
}

/// The 5-grams of an answer, case and whitespace normalized; an answer shorter than one
/// gram counts as a single gram of its own text.
fn grams(content: &str) -> BTreeSet<String> {
    let text: String = content
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 5 {
        return std::iter::once(text).collect();
    }
    chars
        .windows(5)
        .map(|window| window.iter().collect())
        .collect()
}

/// Jaccard over two non-empty gram sets, so the union is never empty.
fn similarity(left: &BTreeSet<String>, right: &BTreeSet<String>) -> f64 {
    let shared = left.intersection(right).count();
    let total = left.union(right).count();
    shared as f64 / total as f64
}

/// §4.3.2: label-like answers are held to a stricter threshold than answers that may be
/// paraphrased.
fn threshold(task_type: TaskType) -> f64 {
    match task_type {
        TaskType::Code | TaskType::Classification => 0.85,
        TaskType::Generation | TaskType::Analysis | TaskType::Reasoning | TaskType::General => 0.60,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use converge_models::{
        CandidateKind, FinishReason, TokenUsage, ValidationCheck, ValidationState, ValidationStatus,
    };

    /// A single `code-compile` check in `status`, with a free-text detail.
    fn validation(status: ValidationState, details: &str) -> ValidationStatus {
        let check = match status {
            ValidationState::Passed => CheckStatus::Passed,
            _ => CheckStatus::Failed,
        };
        ValidationStatus {
            status,
            checks: vec![ValidationCheck {
                name: "code-compile".to_string(),
                status: check,
                details: details.to_string(),
            }],
        }
    }

    fn answer(id: u128, model_id: &str, content: &str) -> Candidate {
        Candidate {
            id: Uuid::from_u128(id),
            run_id: Uuid::from_u128(0),
            round: 1,
            model_id: model_id.to_string(),
            parent_id: None,
            kind: CandidateKind::Initial,
            content: content.to_string(),
            truncated: false,
            finish_reason: FinishReason::Stop,
            validation: None,
            token_usage: TokenUsage {
                input_tokens: Some(1),
                output_tokens: Some(1),
            },
            latency_ms: 1,
            created_at: chrono::Utc::now(),
        }
    }

    fn families(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(model, family)| (model.to_string(), family.to_string()))
            .collect()
    }

    fn ids(count: usize) -> Vec<Uuid> {
        (0..count).map(|_| Uuid::new_v4()).collect()
    }

    fn group(rank: u8, candidate_ids: &[Uuid]) -> RankGroup {
        RankGroup {
            rank,
            candidate_ids: candidate_ids.to_vec(),
        }
    }

    fn vote(ranking: Vec<RankGroup>, scores: &[(Uuid, f64)]) -> ReviewVote {
        ReviewVote {
            ranking,
            scores: scores.iter().copied().collect(),
        }
    }

    /// §4.3.1: two of three shared pairs agree, one is the other way round → `2/3`.
    #[test]
    fn full_mode_counts_the_shared_pairs() {
        let candidate = ids(3);
        let left = vote(
            vec![
                group(0, &candidate[0..1]),
                group(1, &candidate[1..2]),
                group(2, &candidate[2..3]),
            ],
            &[],
        );
        let right = vote(
            vec![
                group(0, &candidate[0..1]),
                group(1, &candidate[2..3]),
                group(2, &candidate[1..2]),
            ],
            &[],
        );

        let agreement = rater_agreement(&[left, right], Mode::Full);
        assert!(!agreement.insufficient_data);
        assert!((agreement.value - 2.0 / 3.0).abs() < 1e-12, "{agreement:?}");
    }

    /// §4.3.1: a tie on either side leaves the pair out of both numerator and
    /// denominator, so a single tied pair leaves nothing to measure.
    #[test]
    fn a_tie_withdraws_the_pair_from_both_sides() {
        let candidate = ids(2);
        let tied = vote(vec![group(0, &candidate[0..2])], &[]);
        let ordered = vote(
            vec![group(0, &candidate[0..1]), group(1, &candidate[1..2])],
            &[],
        );

        let agreement = rater_agreement(&[tied, ordered], Mode::Full);
        assert!(agreement.insufficient_data);
        assert_eq!(agreement.value, 0.5);
    }

    /// §4.3.1: `1 − mean(|S_i − S_j|) / 10`; a candidate with one score is skipped.
    #[test]
    fn compact_mode_compares_the_absolute_scores_of_a_candidate() {
        let candidate = ids(2);
        let left = vote(vec![], &[(candidate[0], 8.0), (candidate[1], 6.0)]);
        let right = vote(vec![], &[(candidate[0], 6.0)]);

        let agreement = rater_agreement(&[left, right], Mode::Compact);
        assert!(!agreement.insufficient_data);
        // Only the shared candidate counts: |8 − 6| = 2 → 1 − 2/10.
        assert!((agreement.value - 0.8).abs() < 1e-12, "{agreement:?}");
    }

    /// §4.3.1 fallback 1: full mode without a comparable pair uses the score formula.
    #[test]
    fn full_mode_without_shared_pairs_falls_back_to_the_score_formula() {
        let candidate = ids(3);
        let left = vote(vec![group(0, &candidate[0..1])], &[(candidate[2], 9.0)]);
        let right = vote(vec![group(0, &candidate[1..2])], &[(candidate[2], 5.0)]);

        let agreement = rater_agreement(&[left, right], Mode::Full);
        assert!(!agreement.insufficient_data);
        assert!((agreement.value - 0.6).abs() < 1e-12, "{agreement:?}");
    }

    /// §14.1 test 17: with nothing to compare the value is neutral and the flag says why.
    #[test]
    fn test17_without_agreement_data_the_value_is_neutral() {
        let nothing = rater_agreement(&[], Mode::Full);
        assert_eq!((nothing.value, nothing.insufficient_data), (0.5, true));

        // One reviewer alone has nothing to be compared with, in either mode.
        let lone = vote(vec![group(0, &ids(2)[0..2])], &[]);
        let alone = rater_agreement(std::slice::from_ref(&lone), Mode::Full);
        assert_eq!((alone.value, alone.insufficient_data), (0.5, true));

        // Compact mode needs two scores for the same candidate.
        let candidate = ids(1);
        let single = vote(vec![], &[(candidate[0], 8.0)]);
        let compact = rater_agreement(std::slice::from_ref(&single), Mode::Compact);
        assert_eq!((compact.value, compact.insufficient_data), (0.5, true));
    }

    /// §4.3.2: the share of the largest cluster; identical answers form one.
    #[test]
    fn the_largest_cluster_share_is_the_answer_agreement() {
        let candidates = [
            answer(1, "qwen", "the cat sat on the mat"),
            answer(2, "phi", "the cat sat on the mat"),
            answer(3, "gemma", "a dog barked all night"),
        ];
        let families = families(&[("qwen", "qwen"), ("phi", "phi"), ("gemma", "gemma")]);

        let agreement = answer_agreement(&candidates, TaskType::General, &[], &families);
        assert!(!agreement.degenerate);
        assert!((agreement.value - 2.0 / 3.0).abs() < 1e-12, "{agreement:?}");
    }

    /// §4.3.2: the lowest `candidate_id` of a family is its only vote, so a sibling's
    /// different answer does not split the family.
    #[test]
    fn the_lowest_id_of_a_family_is_its_only_vote() {
        let candidates = [
            answer(1, "qwen-a", "the cat sat on the mat"),
            answer(2, "qwen-b", "completely different words here"),
            answer(3, "phi", "the cat sat on the mat"),
        ];
        let families = families(&[("qwen-a", "qwen"), ("qwen-b", "qwen"), ("phi", "phi")]);

        // Two representatives, both with the same answer: the panel is unanimous.
        let agreement = answer_agreement(&candidates, TaskType::General, &[], &families);
        assert!((agreement.value - 1.0).abs() < 1e-12, "{agreement:?}");
        assert!(!agreement.degenerate);
    }

    /// §14.1 test 28: a single family collapses to one voice, so the value is reported as
    /// 1.0 with `answer_agreement_degenerate` instead of counting as consensus.
    #[test]
    fn test28_a_single_family_is_degenerate() {
        let candidates = [
            answer(1, "qwen-a", "the cat sat on the mat"),
            answer(2, "qwen-b", "a dog barked all night"),
            answer(3, "qwen-c", "nothing else to say"),
        ];
        let families = families(&[("qwen-a", "qwen"), ("qwen-b", "qwen"), ("qwen-c", "qwen")]);

        let agreement = answer_agreement(&candidates, TaskType::General, &[], &families);
        assert_eq!(agreement.value, 1.0);
        assert!(agreement.degenerate);
    }

    /// §4.3.2: a classification answer is its label, so only the text has to match.
    #[test]
    fn classification_answers_cluster_by_label() {
        let candidates = [
            answer(1, "qwen", "spam"),
            answer(2, "phi", "spam "),
            answer(3, "gemma", "ham"),
        ];
        let families = families(&[("qwen", "qwen"), ("phi", "phi"), ("gemma", "gemma")]);

        let agreement = answer_agreement(&candidates, TaskType::Classification, &[], &families);
        assert!((agreement.value - 2.0 / 3.0).abs() < 1e-12, "{agreement:?}");
    }

    /// §4.3.2: with validators configured, Code answers agree when the state and the
    /// checks match, whatever the code text and the diagnostic detail say.
    #[test]
    fn code_with_validators_clusters_by_their_output() {
        let mut first = answer(1, "qwen", "fn main() { let x = 1; }");
        first.validation = Some(validation(ValidationState::Passed, "ok"));
        let mut second = answer(2, "phi", "fn main() { println!(); }");
        second.validation = Some(validation(ValidationState::Passed, "compiled in 1.2 s"));
        let mut third = answer(3, "gemma", "fn main() { let x = 1; }");
        third.validation = Some(validation(ValidationState::Failed, "error[E0308]"));
        let candidates = [first, second, third];
        let families = families(&[("qwen", "qwen"), ("phi", "phi"), ("gemma", "gemma")]);
        let validators = ["code-compile".to_string()];

        // The two passing answers differ in text and detail but agree on the output.
        let agreement = answer_agreement(&candidates, TaskType::Code, &validators, &families);
        assert!((agreement.value - 2.0 / 3.0).abs() < 1e-12, "{agreement:?}");
        assert!(!agreement.degenerate);
    }

    /// §4.3.2: without validators, Code falls back to the text similarity.
    #[test]
    fn code_without_validators_falls_back_to_the_text_similarity() {
        let candidates = [
            answer(1, "qwen", "the cat sat on the mat"),
            answer(2, "phi", "the cat sat on the mat"),
            answer(3, "gemma", "a dog barked all night"),
        ];
        let families = families(&[("qwen", "qwen"), ("phi", "phi"), ("gemma", "gemma")]);

        let agreement = answer_agreement(&candidates, TaskType::Code, &[], &families);
        assert!((agreement.value - 2.0 / 3.0).abs() < 1e-12, "{agreement:?}");
    }

    #[test]
    fn the_similarity_threshold_follows_the_task_type() {
        assert_eq!(threshold(TaskType::Code), 0.85);
        assert_eq!(threshold(TaskType::Classification), 0.85);
        for task_type in [
            TaskType::Generation,
            TaskType::Analysis,
            TaskType::Reasoning,
            TaskType::General,
        ] {
            assert_eq!(threshold(task_type), 0.60);
        }
    }

    #[test]
    fn majority_winner_picks_largest_cluster_even_when_minority_has_lowest_uuid() {
        let families = families(&[("qwen", "qwen"), ("phi", "phi"), ("gemma", "gemma")]);

        // Minority ("ham") holds the lowest UUID (1), while majority ("spam") holds 2 and 3.
        let class_candidates = [
            answer(1, "qwen", "ham"),
            answer(2, "phi", "spam"),
            answer(3, "gemma", "spam "),
        ];
        let (winner, votes, total) =
            majority_winner(&class_candidates, TaskType::Classification, &[], &families).unwrap();
        assert_eq!(votes, 2);
        assert_eq!(total, 3);
        assert_eq!(winner.id, Uuid::from_u128(2));
        assert_eq!(winner.content.trim(), "spam");

        // General task (5-gram Jaccard): minority holds lowest UUID (1).
        let general_candidates = [
            answer(1, "qwen", "completely unrelated sentence about oceans"),
            answer(2, "phi", "the quick brown fox jumps over the lazy dog"),
            answer(3, "gemma", "the quick brown fox jumps over a lazy dog"),
        ];
        let (winner, votes, total) =
            majority_winner(&general_candidates, TaskType::General, &[], &families).unwrap();
        assert_eq!(votes, 2);
        assert_eq!(total, 3);
        assert_eq!(winner.id, Uuid::from_u128(2));

        // Code with validators: majority failed? No — Passed cluster wins if largest, and
        // on ties Passed validation wins over lowest UUID.
        let mut c1 = answer(1, "qwen", "fn a() {}");
        c1.validation = Some(validation(ValidationState::Failed, "err1"));
        let mut c2 = answer(2, "phi", "fn b() {}");
        c2.validation = Some(validation(ValidationState::Failed, "err2"));
        let mut c3 = answer(3, "gemma", "fn c() {}");
        c3.validation = Some(validation(ValidationState::Passed, "ok"));
        let validators = ["code-compile".to_string()];
        let code_candidates = [c1, c2, c3];
        let (winner, votes, total) =
            majority_winner(&code_candidates, TaskType::Code, &validators, &families).unwrap();
        assert_eq!(votes, 2);
        assert_eq!(total, 3);
        assert_eq!(winner.id, Uuid::from_u128(1));

        // Equal-size tie (1 vs 1): Passed cluster beats Failed even with higher UUID.
        let mut t1 = answer(1, "qwen", "fn a() {}");
        t1.validation = Some(validation(ValidationState::Failed, "err1"));
        let mut t2 = answer(2, "phi", "fn b() {}");
        t2.validation = Some(validation(ValidationState::Passed, "ok"));
        let tie_families = super::tests::families(&[("qwen", "qwen"), ("phi", "phi")]);
        let tie_candidates = [t1, t2];
        let (winner, votes, total) =
            majority_winner(&tie_candidates, TaskType::Code, &validators, &tie_families).unwrap();
        assert_eq!(votes, 1);
        assert_eq!(total, 2);
        assert_eq!(winner.id, Uuid::from_u128(2));
    }
}
