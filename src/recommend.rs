//! Score-aware anime recommender: builds weighted seeds from the user's
//! MyAnimeList/AniList entries (falling back to Continue Watching), derives a
//! genre/tag taste profile, and ranks AniList recommendation-graph candidates
//! with a quality prior and per-seed diversity decay.
#![allow(dead_code)]

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::lists::{ListEntry, ListStatus};
use crate::model::AniListMedia;

/// Maximum number of seed shows queried from AniList's recommendation graph
/// (keeps the graph fetch to a single batch request).
pub const MAX_SEEDS: usize = 25;
/// Maximum scored entries fetched for genre/tag taste profiling (one AniList
/// `Page(perPage: 50)` request).
pub const MAX_TRAIT_ENTRIES: usize = 50;
/// Fallback user mean score when fewer than `MIN_SCORES_FOR_MEAN` shows are
/// rated; matches AniList/MAL's typical user average.
pub const DEFAULT_MEAN: f32 = 7.0;
/// Minimum rated shows required before trusting the user's personal mean.
pub const MIN_SCORES_FOR_MEAN: usize = 3;
/// Divisor turning `(score - mean)` into a seed/affinity weight (~3 points = 1.0).
const SCORE_SCALE: f32 = 3.0;
/// Lower clamp on a single seed's weight so one 1/10 does not drown out everything.
const WEIGHT_MIN: f32 = -1.0;
/// Upper clamp on a single seed's weight for harsh raters with low means.
const WEIGHT_MAX: f32 = 1.5;
/// Seed weight for a completed show with no user rating.
const UNSCORED_COMPLETED_WEIGHT: f32 = 0.5;
/// Seed weight for an unscored watching show once the user is at least two episodes in.
const UNSCORED_WATCHING_WEIGHT: f32 = 0.4;
/// Minimum episode progress before an unscored Watching show counts as a seed.
const WATCHING_MIN_PROGRESS: u32 = 2;
/// Seed weight for an unscored dropped show (negative signal).
const UNSCORED_DROPPED_WEIGHT: f32 = -0.6;
/// Seed weight for Continue Watching shows not already on a connected list.
const CONTINUE_WATCHING_WEIGHT: f32 = 0.4;
/// Minimum AniList tag rank (0–100) included in taste affinity so weak/noisy
/// tags do not dilute the profile.
pub const TAG_MIN_RANK: u8 = 60;
/// Weight of the genre/tag taste affinity term relative to graph support.
pub const TASTE_WEIGHT: f32 = 0.6;
/// Weight of the shrunk AniList average-score quality prior.
pub const QUALITY_WEIGHT: f32 = 0.4;
/// Neutral AniList `averageScore` baseline (0–100) where the quality prior is 0.
const QUALITY_BASE: f32 = 70.0;
/// Scale for `(averageScore - QUALITY_BASE) / QUALITY_SCALE`.
const QUALITY_SCALE: f32 = 30.0;
/// Popularity half-point for shrinking the quality prior toward zero on niche
/// shows with few user ratings.
pub const POPULARITY_HALF: f32 = 5000.0;
/// Multiplicative decay applied to a seed's contributions each time it drives
/// a picked recommendation, preventing one seed from dominating the list.
pub const SEED_DECAY: f32 = 0.85;
/// Maximum recommendations returned for the For you page.
pub const FOR_YOU_LIMIT: usize = 60;

#[derive(Clone, Debug, PartialEq)]
pub struct Seed {
    pub id: i64,
    pub weight: f32,
    pub title: String,
    pub score: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    pub seed: i64,
    pub rating: i32,
    pub media: AniListMedia,
    pub tags: Vec<(String, u8)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub media: AniListMedia,
    pub reason: String,
    pub score: f32,
}

pub type Profile = HashMap<String, f32>;

/// `(genres, tags)` with tag rank (0–100) for one AniList show.
pub type MediaTraits = (Vec<String>, Vec<(String, u8)>);

/// Mean of the user's rated entries, or `DEFAULT_MEAN` if fewer than
/// `MIN_SCORES_FOR_MEAN` shows have a score.
pub fn user_mean(entries: &[ListEntry]) -> f32 {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for entry in entries {
        if let Some(score) = entry.score.filter(|s| s.is_finite()) {
            sum += score;
            count += 1;
        }
    }
    if count < MIN_SCORES_FOR_MEAN {
        DEFAULT_MEAN
    } else {
        sum / count as f32
    }
}

/// Builds up to `MAX_SEEDS` weighted seeds from the user's merged list entries
/// and any Continue Watching shows not already on a list, ordered by `|weight|`
/// descending with ties broken by recency.
pub fn seeds(entries: &[ListEntry], continue_watching: &[(i64, String)]) -> Vec<Seed> {
    let mean = user_mean(entries);
    let listed_ids: HashSet<i64> = entries.iter().map(|e| e.anilist_id).collect();
    let mut candidates: Vec<(Seed, i64)> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();

    for entry in entries {
        let score = entry.score.filter(|s| s.is_finite());
        let weight = match (score, entry.status) {
            (Some(s), _) => ((s - mean) / SCORE_SCALE).clamp(WEIGHT_MIN, WEIGHT_MAX),
            (None, ListStatus::Completed) => UNSCORED_COMPLETED_WEIGHT,
            (None, ListStatus::Watching) if entry.progress >= WATCHING_MIN_PROGRESS => {
                UNSCORED_WATCHING_WEIGHT
            }
            (None, ListStatus::Dropped) => UNSCORED_DROPPED_WEIGHT,
            (None, _) => continue,
        };
        if seen.insert(entry.anilist_id) {
            candidates.push((
                Seed {
                    id: entry.anilist_id,
                    weight,
                    title: entry.title.clone(),
                    score,
                },
                entry.updated_at,
            ));
        }
    }

    for (idx, (id, title)) in continue_watching.iter().enumerate() {
        if !listed_ids.contains(id) && seen.insert(*id) {
            candidates.push((
                Seed {
                    id: *id,
                    weight: CONTINUE_WATCHING_WEIGHT,
                    title: title.clone(),
                    score: None,
                },
                i64::MAX.saturating_sub(idx as i64),
            ));
        }
    }

    candidates.sort_by(|(a, a_rec), (b, b_rec)| {
        b.weight
            .abs()
            .total_cmp(&a.weight.abs())
            .then_with(|| b_rec.cmp(a_rec))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates.truncate(MAX_SEEDS);
    candidates.into_iter().map(|(seed, _)| seed).collect()
}

/// Up to `MAX_TRAIT_ENTRIES` scored entry ids with the largest `|score - mean|`,
/// sorted ascending for a stable cache key.
pub fn trait_seed_ids(entries: &[ListEntry], mean: f32) -> Vec<i64> {
    let mut scored: Vec<(i64, f32, i64)> = entries
        .iter()
        .filter_map(|e| {
            let s = e.score.filter(|s| s.is_finite())?;
            Some((e.anilist_id, (s - mean).abs(), e.updated_at))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.truncate(MAX_TRAIT_ENTRIES);
    let mut ids: Vec<i64> = scored.into_iter().map(|(id, _, _)| id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Genre and high-rank tag taste affinity from the user's rated entries: each
/// rated entry adds `(score - mean) / 3` to its genres and tags (`rank >= 60`),
/// divided by `sqrt(count)` per feature.
pub fn profile(entries: &[ListEntry], mean: f32, traits: &HashMap<i64, MediaTraits>) -> Profile {
    let mut accum: HashMap<&str, (f32, u32)> = HashMap::new();
    for entry in entries {
        let Some(score) = entry.score.filter(|s| s.is_finite()) else {
            continue;
        };
        let Some((genres, tags)) = traits.get(&entry.anilist_id) else {
            continue;
        };
        let delta = (score - mean) / SCORE_SCALE;
        let mut seen: HashSet<&str> = HashSet::new();
        for genre in genres {
            if seen.insert(genre.as_str()) {
                let slot = accum.entry(genre.as_str()).or_default();
                slot.0 += delta;
                slot.1 += 1;
            }
        }
        for (tag, rank) in tags {
            if *rank >= TAG_MIN_RANK && seen.insert(tag.as_str()) {
                let slot = accum.entry(tag.as_str()).or_default();
                slot.0 += delta;
                slot.1 += 1;
            }
        }
    }
    accum
        .into_iter()
        .map(|(name, (sum, count))| (name.to_string(), sum / (count as f32).sqrt()))
        .collect()
}

struct Candidate {
    media: AniListMedia,
    contribs: Vec<(i64, f32)>,
    base_other: f32,
}

/// Scores and greedily diversifies recommendation-graph candidates, excluding
/// shows already on the user's lists or in `seeds` and dropping candidates with
/// non-positive graph support.
pub fn rank(
    seeds: &[Seed],
    edges: &[Edge],
    profile: &Profile,
    listed: &HashSet<i64>,
    limit: usize,
) -> Vec<Recommendation> {
    if limit == 0 || seeds.is_empty() || edges.is_empty() {
        return Vec::new();
    }
    let seed_by_id: HashMap<i64, &Seed> = seeds.iter().map(|s| (s.id, s)).collect();

    struct RawCandidate<'a> {
        media: &'a AniListMedia,
        tags: &'a [(String, u8)],
        seed_ratings: HashMap<i64, i32>,
    }

    let mut grouped: HashMap<i64, RawCandidate<'_>> = HashMap::new();
    for edge in edges {
        let cid = edge.media.id;
        if listed.contains(&cid)
            || seed_by_id.contains_key(&cid)
            || !seed_by_id.contains_key(&edge.seed)
        {
            continue;
        }
        let entry = grouped.entry(cid).or_insert_with(|| RawCandidate {
            media: &edge.media,
            tags: &edge.tags,
            seed_ratings: HashMap::new(),
        });
        if entry.tags.is_empty() && !edge.tags.is_empty() {
            entry.tags = &edge.tags;
        }
        entry
            .seed_ratings
            .entry(edge.seed)
            .and_modify(|r| *r = (*r).max(edge.rating))
            .or_insert(edge.rating);
    }

    let mut pool: Vec<Candidate> = Vec::with_capacity(grouped.len());
    for raw in grouped.into_values() {
        let contribs: Vec<(i64, f32)> = raw
            .seed_ratings
            .into_iter()
            .map(|(seed_id, rating)| {
                let w = seed_by_id[&seed_id].weight;
                let vote = (1.0 + rating.max(0) as f32).ln();
                (seed_id, w * vote)
            })
            .collect();
        let initial_graph: f32 = contribs.iter().map(|(_, c)| *c).sum();
        if initial_graph <= 0.0 {
            continue;
        }

        let mut taste = 0.0f32;
        let mut seen: HashSet<&str> = HashSet::new();
        for genre in &raw.media.genres {
            if seen.insert(genre.as_str())
                && let Some(&aff) = profile.get(genre.as_str())
            {
                taste += aff;
            }
        }
        for (tag, rank) in raw.tags {
            if *rank >= TAG_MIN_RANK
                && seen.insert(tag.as_str())
                && let Some(&aff) = profile.get(tag.as_str())
            {
                taste += aff * (f32::from(*rank) / 100.0);
            }
        }

        let quality = match (raw.media.score, raw.media.popularity) {
            (Some(avg), Some(pop)) => {
                let pop = pop as f32;
                ((f32::from(avg) - QUALITY_BASE) / QUALITY_SCALE) * (pop / (pop + POPULARITY_HALF))
            }
            _ => 0.0,
        };

        pool.push(Candidate {
            media: raw.media.clone(),
            contribs,
            base_other: TASTE_WEIGHT * taste + QUALITY_WEIGHT * quality,
        });
    }

    let mut seed_picks: HashMap<i64, i32> = HashMap::new();
    let mut out = Vec::with_capacity(pool.len().min(limit));

    while out.len() < limit && !pool.is_empty() {
        let mut best_idx = 0usize;
        let mut best_score = f32::NEG_INFINITY;
        let mut best_id = i64::MAX;

        for (idx, cand) in pool.iter().enumerate() {
            let eff_graph: f32 = cand
                .contribs
                .iter()
                .map(|&(seed_id, raw)| {
                    let k = seed_picks.get(&seed_id).copied().unwrap_or(0);
                    raw * SEED_DECAY.powi(k)
                })
                .sum();
            let total = eff_graph + cand.base_other;
            let better = match total.total_cmp(&best_score) {
                Ordering::Greater => true,
                Ordering::Equal => cand.media.id < best_id,
                Ordering::Less => false,
            };
            if better {
                best_idx = idx;
                best_score = total;
                best_id = cand.media.id;
            }
        }

        let picked = pool.swap_remove(best_idx);
        let best_seed = picked
            .contribs
            .iter()
            .filter_map(|&(seed_id, raw)| {
                if raw <= 0.0 {
                    return None;
                }
                let k = seed_picks.get(&seed_id).copied().unwrap_or(0);
                Some((seed_id, raw * SEED_DECAY.powi(k)))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.0.cmp(&a.0)));

        let reason = match best_seed {
            Some((seed_id, _)) => {
                *seed_picks.entry(seed_id).or_insert(0) += 1;
                reason_for(seed_by_id[&seed_id])
            }
            None => String::new(),
        };

        out.push(Recommendation {
            media: picked.media,
            reason,
            score: best_score,
        });
    }

    out
}

fn reason_for(seed: &Seed) -> String {
    match seed.score {
        Some(score) if score.fract() == 0.0 => {
            format!("Because you rated {} {score:.0}", seed.title)
        }
        Some(score) => format!("Because you rated {} {score:.1}", seed.title),
        None => format!("Because you watched {}", seed.title),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_entry(
        id: i64,
        title: &str,
        status: ListStatus,
        progress: u32,
        score: Option<f32>,
        updated_at: i64,
    ) -> ListEntry {
        ListEntry {
            anilist_id: id,
            mal_id: None,
            title: title.to_string(),
            cover_url: String::new(),
            status,
            progress,
            score,
            episodes: Some(12),
            updated_at,
        }
    }

    fn media(id: i64, title: &str) -> AniListMedia {
        AniListMedia {
            id,
            title_romaji: title.to_string(),
            ..Default::default()
        }
    }

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() < 1e-4, "expected {b}, got {a}");
    }

    #[test]
    fn user_mean_defaults_below_three_scores() {
        let one = [list_entry(1, "A", ListStatus::Completed, 12, Some(9.0), 10)];
        approx(user_mean(&one), DEFAULT_MEAN);

        let two = [
            list_entry(1, "A", ListStatus::Completed, 12, Some(9.0), 10),
            list_entry(2, "B", ListStatus::Completed, 12, Some(10.0), 20),
            list_entry(3, "C", ListStatus::Watching, 4, None, 30),
        ];
        approx(user_mean(&two), DEFAULT_MEAN);

        let three = [
            list_entry(1, "A", ListStatus::Completed, 12, Some(6.0), 10),
            list_entry(2, "B", ListStatus::Completed, 12, Some(8.0), 20),
            list_entry(3, "C", ListStatus::Completed, 12, Some(10.0), 30),
        ];
        approx(user_mean(&three), 8.0);
    }

    #[test]
    fn seed_weights() {
        // Scores (10 + 4 + 7 + 1 + 10 + 10) / 6 = 7.0 so user_mean is 7.0.
        let entries = vec![
            list_entry(1, "Ten", ListStatus::Completed, 12, Some(10.0), 100),
            list_entry(2, "Four", ListStatus::Completed, 12, Some(4.0), 90),
            list_entry(3, "Seven", ListStatus::Completed, 12, Some(7.0), 80),
            list_entry(4, "One", ListStatus::Dropped, 2, Some(1.0), 70),
            list_entry(5, "TenB", ListStatus::Completed, 12, Some(10.0), 60),
            list_entry(6, "TenC", ListStatus::Completed, 12, Some(10.0), 50),
            list_entry(7, "CompUnscored", ListStatus::Completed, 12, None, 40),
            list_entry(8, "Watch3", ListStatus::Watching, 3, None, 30),
            list_entry(9, "Watch1", ListStatus::Watching, 1, None, 25),
            list_entry(10, "DropUnscored", ListStatus::Dropped, 2, None, 20),
            list_entry(11, "PlanUnscored", ListStatus::Planning, 0, None, 15),
            list_entry(12, "PauseUnscored", ListStatus::Paused, 5, None, 10),
        ];
        approx(user_mean(&entries), 7.0);

        let got = seeds(&entries, &[]);
        let by_id: HashMap<i64, &Seed> = got.iter().map(|s| (s.id, s)).collect();

        approx(by_id[&1].weight, 1.0);
        approx(by_id[&2].weight, -1.0);
        approx(by_id[&4].weight, -1.0); // clamped from -2.0
        approx(by_id[&7].weight, 0.5);
        approx(by_id[&8].weight, 0.4);
        assert!(
            !by_id.contains_key(&9),
            "Watching progress 1 should be skipped"
        );
        approx(by_id[&10].weight, -0.6);
        assert!(
            !by_id.contains_key(&11),
            "Planning unscored should be skipped"
        );
        assert!(
            !by_id.contains_key(&12),
            "Paused unscored should be skipped"
        );
    }

    #[test]
    fn seeds_cap_and_order() {
        let mut entries = Vec::new();
        for i in 1..=30i64 {
            let score = if i <= 10 {
                10.0
            } else if i <= 20 {
                8.5
            } else {
                7.2
            };
            entries.push(list_entry(
                i,
                &format!("Show {i}"),
                ListStatus::Completed,
                12,
                Some(score),
                i * 10,
            ));
        }
        let got = seeds(&entries, &[]);
        assert_eq!(got.len(), MAX_SEEDS);
        for w in got.windows(2) {
            assert!(
                w[0].weight.abs() >= w[1].weight.abs() - 1e-6,
                "not sorted by |w|: {} < {}",
                w[0].weight.abs(),
                w[1].weight.abs()
            );
        }
        let front_ids: HashSet<i64> = got[..10].iter().map(|s| s.id).collect();
        for i in 1..=10i64 {
            assert!(front_ids.contains(&i), "missing strong seed {i}");
        }
    }

    #[test]
    fn seeds_fall_back_to_continue_watching() {
        let cw = vec![(1, "A".to_string())];
        let got = seeds(&[], &cw);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, 1);
        assert_eq!(got[0].title, "A");
        assert_eq!(got[0].score, None);
        approx(got[0].weight, 0.4);

        // CW id already on the list is not duplicated.
        let entries = vec![list_entry(
            1,
            "A",
            ListStatus::Completed,
            12,
            Some(9.0),
            100,
        )];
        let got = seeds(&entries, &[(1, "A".to_string()), (2, "B".to_string())]);
        assert_eq!(got.iter().filter(|s| s.id == 1).count(), 1);
        assert_eq!(got.iter().filter(|s| s.id == 2).count(), 1);
        approx(got.iter().find(|s| s.id == 2).unwrap().weight, 0.4);
    }

    #[test]
    fn rank_excludes_listed_and_seeds() {
        let seed_list = vec![Seed {
            id: 1,
            weight: 1.0,
            title: "Seed".into(),
            score: Some(10.0),
        }];
        let edges = vec![
            Edge {
                seed: 1,
                rating: 50,
                media: media(1, "Seed Itself"),
                tags: vec![],
            },
            Edge {
                seed: 1,
                rating: 40,
                media: media(2, "Already Listed"),
                tags: vec![],
            },
            Edge {
                seed: 1,
                rating: 30,
                media: media(3, "Fresh Pick"),
                tags: vec![],
            },
        ];
        let listed: HashSet<i64> = [2].into_iter().collect();
        let recs = rank(&seed_list, &edges, &Profile::new(), &listed, FOR_YOU_LIMIT);
        let ids: Vec<i64> = recs.iter().map(|r| r.media.id).collect();
        assert_eq!(ids, vec![3]);
    }

    #[test]
    fn rank_drops_negative_graph() {
        let seed_list = vec![
            Seed {
                id: 1,
                weight: -0.6,
                title: "Dropped".into(),
                score: None,
            },
            Seed {
                id: 2,
                weight: 1.0,
                title: "Loved".into(),
                score: Some(10.0),
            },
        ];
        let edges = vec![
            Edge {
                seed: 1,
                rating: 100,
                media: media(10, "From Dropped"),
                tags: vec![],
            },
            Edge {
                seed: 2,
                rating: 20,
                media: media(20, "From Loved"),
                tags: vec![],
            },
        ];
        let recs = rank(
            &seed_list,
            &edges,
            &Profile::new(),
            &HashSet::new(),
            FOR_YOU_LIMIT,
        );
        let ids: Vec<i64> = recs.iter().map(|r| r.media.id).collect();
        assert_eq!(ids, vec![20]);
    }

    #[test]
    fn rank_diversity() {
        let seed_list = vec![
            Seed {
                id: 1,
                weight: 1.0,
                title: "Seed A".into(),
                score: Some(10.0),
            },
            Seed {
                id: 2,
                weight: 0.85,
                title: "Seed B".into(),
                score: Some(9.5),
            },
        ];
        let mut edges = Vec::new();
        for i in 100..110 {
            edges.push(Edge {
                seed: 1,
                rating: 50,
                media: media(i, &format!("A-{i}")),
                tags: vec![],
            });
        }
        for i in 200..203 {
            edges.push(Edge {
                seed: 2,
                rating: 40,
                media: media(i, &format!("B-{i}")),
                tags: vec![],
            });
        }
        let recs = rank(
            &seed_list,
            &edges,
            &Profile::new(),
            &HashSet::new(),
            FOR_YOU_LIMIT,
        );
        let top6: Vec<i64> = recs.iter().take(6).map(|r| r.media.id).collect();
        assert!(
            top6.iter().any(|id| (200..203).contains(id)),
            "expected Seed B recommendations in top 6, got {top6:?}"
        );
    }

    #[test]
    fn reason_text() {
        let seed_list = vec![
            Seed {
                id: 1,
                weight: 1.0,
                title: "Frieren".into(),
                score: Some(10.0),
            },
            Seed {
                id: 2,
                weight: 0.5,
                title: "Frieren".into(),
                score: None,
            },
        ];
        let edges = vec![
            Edge {
                seed: 1,
                rating: 50,
                media: media(10, "Pick A"),
                tags: vec![],
            },
            Edge {
                seed: 2,
                rating: 50,
                media: media(20, "Pick B"),
                tags: vec![],
            },
        ];
        let recs = rank(
            &seed_list,
            &edges,
            &Profile::new(),
            &HashSet::new(),
            FOR_YOU_LIMIT,
        );
        let a = recs.iter().find(|r| r.media.id == 10).unwrap();
        let b = recs.iter().find(|r| r.media.id == 20).unwrap();
        assert_eq!(a.reason, "Because you rated Frieren 10");
        assert_eq!(b.reason, "Because you watched Frieren");
    }

    #[test]
    fn profile_and_taste_quality_scoring() {
        let entries = vec![
            list_entry(1, "A", ListStatus::Completed, 12, Some(10.0), 30),
            list_entry(2, "B", ListStatus::Completed, 12, Some(9.0), 20),
            list_entry(3, "C", ListStatus::Completed, 12, Some(5.0), 10),
        ];
        let mean = user_mean(&entries);
        approx(mean, 8.0);
        let mut traits = HashMap::new();
        traits.insert(
            1,
            (
                vec!["Fantasy".into()],
                vec![("Iyashikei".into(), 90), ("Noise".into(), 40)],
            ),
        );
        traits.insert(2, (vec!["Fantasy".into()], vec![]));
        traits.insert(3, (vec!["Horror".into()], vec![]));

        let prof = profile(&entries, mean, &traits);
        assert!(prof["Fantasy"] > 0.0);
        assert!(prof["Iyashikei"] > 0.0);
        assert!(!prof.contains_key("Noise"), "tags below rank 60 skipped");
        assert!(prof["Horror"] < 0.0);

        let seed_list = vec![Seed {
            id: 1,
            weight: 1.0,
            title: "A".into(),
            score: Some(10.0),
        }];
        let mut m_match = media(10, "Match");
        m_match.genres = vec!["Fantasy".into()];
        m_match.score = Some(90);
        m_match.popularity = Some(50_000);
        let mut m_clash = media(20, "Clash");
        m_clash.genres = vec!["Horror".into()];
        m_clash.score = Some(60);
        m_clash.popularity = Some(50_000);

        let edges = vec![
            Edge {
                seed: 1,
                rating: 30,
                media: m_clash,
                tags: vec![],
            },
            Edge {
                seed: 1,
                rating: 30,
                media: m_match,
                tags: vec![("Iyashikei".into(), 80)],
            },
        ];
        let recs = rank(&seed_list, &edges, &prof, &HashSet::new(), FOR_YOU_LIMIT);
        assert_eq!(recs[0].media.id, 10);
        assert_eq!(recs[1].media.id, 20);
        assert!(recs[0].score > recs[1].score);
    }
}
