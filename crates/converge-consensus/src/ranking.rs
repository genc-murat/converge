//! Ranking: a reviewer's order becomes normalized ranks (DESIGN §4.2).
//!
//! §4.2.1's shape check lives here alone and `review`'s parse calls it, so a reply
//! cannot reach ranking through a second, looser reading. §4.2.2 turns a ranking into
//! `r_ij`: the average rank of a tie, and `0.5` for a lone candidate. In compact mode
//! the binary rank carries no further ordering, so §3.4's absolute-score tie-break
//! splits a tied group by `S_i` before the average is taken; the recorded `RankGroup`s
//! stay exactly as the reviewer wrote them.

use std::collections::HashMap;

use converge_models::{ConvergeError, ProviderError, RankGroup};

/// §5: one slice of the producer-level aggregated ranking. The ids are `model_id`s, not
/// candidate ids, because rounds are matched through the producer (§4.5): candidate ids are
/// fresh every round, so only the producer can hold "the same position" across rounds.
#[derive(Debug, Clone, PartialEq)]
pub struct ProducerGroup {
    pub rank: u8,
    pub model_ids: Vec<String>,
}

/// §5: the producer ranking of one round — `r̄` ascending, ties by `quality_score`
/// descending then `model_id` ascending, and equal `r̄` sharing a group. `(model_id, r̄,
/// quality_score)` per producer.
#[must_use]
pub fn producers(entries: &[(&str, f64, f64)]) -> Vec<ProducerGroup> {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| {
        left.1
            .total_cmp(&right.1)
            .then_with(|| right.2.total_cmp(&left.2))
            .then_with(|| left.0.cmp(right.0))
    });
    let mut groups: Vec<ProducerGroup> = Vec::new();
    let mut current: Option<f64> = None;
    for (model_id, rank, _) in sorted {
        if current != Some(rank) {
            groups.push(ProducerGroup {
                rank: groups.len() as u8,
                model_ids: Vec::new(),
            });
            current = Some(rank);
        }
        if let Some(group) = groups.last_mut() {
            group.model_ids.push(model_id.to_string());
        }
    }
    groups
}
use uuid::Uuid;

/// §3.4 evaluation mode, derived from the successful candidate count and never stored:
/// 4 or more is `Full`, exactly 3 is `Compact` (below 3 the run ends with
/// `InsufficientCandidates` instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 3 visible candidates and a ternary rank.
    Full,
    /// 2 visible candidates and a binary rank.
    Compact,
}

impl Mode {
    /// §3.4: `Full` from 4 successful candidates up, `Compact` at exactly 3.
    #[must_use]
    pub fn of(actual_candidates: usize) -> Self {
        if actual_candidates >= 4 {
            Self::Full
        } else {
            Self::Compact
        }
    }
}

/// §4.2.1: the ranking covers the visible set exactly once, with contiguous ranks that
/// start at 0. Foreign, doubled and missing candidates are rejected, so the caller can
/// drop the reviewer instead of ranking garbage.
pub fn validate(ranking: &[RankGroup], visible: &[Uuid]) -> Result<(), ConvergeError> {
    // The visible set is small (§3.4), so plain scans stay cheaper than a set.
    let mut ranked = Vec::with_capacity(visible.len());
    for (position, group) in ranking.iter().enumerate() {
        if usize::from(group.rank) != position {
            return Err(invalid(format!(
                "rank {} at position {position}; ranks must start at 0 and be contiguous",
                group.rank
            )));
        }
        for id in &group.candidate_ids {
            if !visible.contains(id) {
                return Err(invalid(format!("ranked candidate {id} is not visible")));
            }
            if ranked.contains(id) {
                return Err(invalid(format!("candidate {id} is ranked twice")));
            }
            ranked.push(*id);
        }
    }
    for id in visible {
        if !ranked.contains(id) {
            return Err(invalid(format!(
                "candidate {id} is missing from the ranking"
            )));
        }
    }
    Ok(())
}

/// The normalized rank `r_ij` of every ranked candidate (§4.2.2); low is good.
///
/// `mode` is the §3.4 evaluation mode: with a binary rank a tie only carries the
/// absolute score's ordering, so tied groups are ordered by `absolute` (`S_i`, §4.2.5)
/// first. Expects a ranking [`validate`] admits.
pub fn normalized(
    ranking: &[RankGroup],
    mode: Mode,
    absolute: impl Fn(Uuid) -> f64,
) -> HashMap<Uuid, f64> {
    let total: usize = ranking.iter().map(|group| group.candidate_ids.len()).sum();
    let mut ranks = HashMap::with_capacity(total);
    let mut position = 0;
    for group in ranking {
        let mut members: Vec<(f64, Uuid)> = group
            .candidate_ids
            .iter()
            .map(|id| (absolute(*id), *id))
            .collect();
        if mode == Mode::Compact {
            // Stable, so equal scores keep the reviewer's own order and stay tied.
            members.sort_by(|left, right| right.0.total_cmp(&left.0));
        }
        // Full mode keeps the group as the reviewer wrote it — one tie; compact mode
        // splits it wherever the absolute score differs.
        for run in members.chunk_by(|left, right| mode == Mode::Full || left.0 == right.0) {
            let rank = average_rank(position, run.len(), total);
            for (_, id) in run {
                ranks.insert(*id, rank);
            }
            position += run.len();
        }
    }
    ranks
}

/// §4.2.2: `r = (p + (k − 1) / 2) / (n_j − 1)` for a tie of `count` candidates that
/// starts at `position`; a lone candidate is neutral instead of best.
fn average_rank(position: usize, count: usize, total: usize) -> f64 {
    if total == 1 {
        return 0.5;
    }
    (position as f64 + (count as f64 - 1.0) / 2.0) / (total as f64 - 1.0)
}

#[must_use]
pub fn invalid(message: String) -> ConvergeError {
    ConvergeError::Provider(ProviderError::InvalidResponse(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<Uuid> {
        (0..5).map(|_| Uuid::new_v4()).collect()
    }

    fn group(rank: u8, candidate_ids: &[Uuid]) -> RankGroup {
        RankGroup {
            rank,
            candidate_ids: candidate_ids.to_vec(),
        }
    }

    /// §3.4: the mode follows the successful candidate count.
    #[test]
    fn the_mode_follows_the_candidate_count() {
        assert_eq!(Mode::of(5), Mode::Full);
        assert_eq!(Mode::of(4), Mode::Full);
        assert_eq!(Mode::of(3), Mode::Compact);
    }

    #[test]
    fn a_ranking_over_the_visible_set_is_accepted() {
        let candidate = ids();
        let visible = [candidate[0], candidate[1]];
        validate(&[group(0, &visible)], &visible).unwrap();
        validate(
            &[group(0, &candidate[0..1]), group(1, &candidate[1..2])],
            &visible,
        )
        .unwrap();
    }

    #[test]
    fn a_gap_a_foreign_a_doubled_or_a_missing_candidate_is_rejected() {
        let candidate = ids();
        let visible = [candidate[0], candidate[1]];

        let gap = validate(
            &[group(0, &candidate[0..1]), group(2, &candidate[1..2])],
            &visible,
        )
        .unwrap_err();
        assert!(gap.to_string().contains("contiguous"), "{gap}");

        let foreign = validate(
            &[group(0, &candidate[0..1]), group(1, &candidate[2..3])],
            &visible,
        )
        .unwrap_err();
        assert!(foreign.to_string().contains("not visible"), "{foreign}");

        let doubled = validate(
            &[group(0, &candidate[0..1]), group(1, &candidate[0..1])],
            &visible,
        )
        .unwrap_err();
        assert!(doubled.to_string().contains("ranked twice"), "{doubled}");

        let missing = validate(&[group(0, &candidate[0..1])], &visible).unwrap_err();
        assert!(missing.to_string().contains("missing"), "{missing}");
    }

    /// §4.2.2 worked example: `n_j = 3`, `[C1, {C2, C3}]` → `0`, `0.75`, `0.75`.
    #[test]
    fn a_tie_takes_its_average_rank() {
        let candidate = ids();
        let ranking = [group(0, &candidate[0..1]), group(1, &candidate[1..3])];

        let ranks = normalized(&ranking, Mode::Full, |_| 0.0);
        assert_eq!(ranks[&candidate[0]], 0.0);
        assert_eq!(ranks[&candidate[1]], 0.75);
        assert_eq!(ranks[&candidate[2]], 0.75);
    }

    #[test]
    fn an_untied_ranking_spreads_over_the_unit_interval() {
        let candidate = ids();
        let ranking: Vec<RankGroup> = (0..4)
            .map(|index| group(index as u8, &candidate[index..=index]))
            .collect();

        let ranks = normalized(&ranking, Mode::Full, |_| 0.0);
        assert_eq!(ranks[&candidate[0]], 0.0);
        assert!((ranks[&candidate[1]] - 1.0 / 3.0).abs() < 1e-12);
        assert!((ranks[&candidate[2]] - 2.0 / 3.0).abs() < 1e-12);
        assert_eq!(ranks[&candidate[3]], 1.0);
    }

    #[test]
    fn a_lone_candidate_is_neutral() {
        let candidate = ids();
        let ranks = normalized(&[group(0, &candidate[0..1])], Mode::Compact, |_| 0.0);
        assert_eq!(ranks[&candidate[0]], 0.5);
    }

    /// §14.1 test 12: the compact rank is binary, so a tie is broken by the absolute
    /// score; only an equal score leaves the tie in place, and full mode keeps it.
    #[test]
    fn test12_compact_ties_are_broken_by_the_absolute_score() {
        let candidate = ids();
        let ranking = [group(0, &candidate[0..2])];
        let scores = HashMap::from([(candidate[0], 6.0), (candidate[1], 8.0)]);

        let compact = normalized(&ranking, Mode::Compact, |id| scores[&id]);
        assert_eq!(compact[&candidate[1]], 0.0, "the higher score leads");
        assert_eq!(compact[&candidate[0]], 1.0);

        let equal = normalized(&ranking, Mode::Compact, |_| 7.0);
        assert_eq!(equal[&candidate[0]], 0.5);
        assert_eq!(equal[&candidate[1]], 0.5);

        let full = normalized(&ranking, Mode::Full, |id| scores[&id]);
        assert_eq!(full[&candidate[0]], 0.5);
        assert_eq!(full[&candidate[1]], 0.5);
    }

    /// §5: the producer ranking orders by `r̄` ascending, breaks ties by `quality_score`
    /// descending then `model_id` ascending, and keeps equal `r̄` in one group.
    #[test]
    fn producers_group_equal_ranks_and_order_ties_by_quality_then_id() {
        let groups = producers(&[
            ("gemma", 0.5, 7.0),
            ("qwen", 0.0, 8.0),
            ("phi", 0.5, 8.0),
            ("llama", 0.0, 8.0),
        ]);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].rank, 0);
        assert_eq!(groups[0].model_ids, vec!["llama", "qwen"]);
        assert_eq!(groups[1].rank, 1);
        assert_eq!(groups[1].model_ids, vec!["phi", "gemma"]);
        assert!(producers(&[]).is_empty());
    }
}
