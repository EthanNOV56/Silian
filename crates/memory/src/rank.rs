use crate::atom::{DecayType, compute_decay_score};
use crate::tokenize::extract_terms;
use crate::{EmbedError, Embedder, SourceKey};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Local word/subword embeddings. Unknown tokens contribute no vector.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Embeddings {
    pub model: String,
    pub dimension: usize,
    #[serde(skip)]
    pub fingerprint: String,
    vectors: BTreeMap<String, Vec<f32>>,
}

impl Embeddings {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let bytes = std::fs::read(path)?;
        let mut model: Self = serde_json::from_slice(&bytes)?;
        model.fingerprint = crate::sha256_hex(&bytes);
        if model.dimension == 0
            || model.dimension > 8192
            || model.model.is_empty()
            || model.vectors.is_empty()
            || model.vectors.iter().any(|(k, v)| {
                k.is_empty() || v.len() != model.dimension || v.iter().any(|x| !x.is_finite())
            })
        {
            return Err("invalid local embeddings".into());
        }
        Ok(model)
    }

    pub fn encode(&self, text: &str) -> Option<Vec<f32>> {
        let mut sum = vec![0.; self.dimension];
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            let mut matched = None;
            for (n, _) in rest
                .char_indices()
                .skip(1)
                .take(12)
                .chain(std::iter::once((rest.len(), ' ')))
            {
                if let Some(sub) = rest.get(..n)
                    && let Some(v) = self.vectors.get(sub)
                {
                    matched = Some((n, v));
                }
            }
            if let Some((n, v)) = matched {
                for (s, x) in sum.iter_mut().zip(v) {
                    *s += x;
                }
                rest = rest.get(n..).unwrap_or("");
            } else {
                rest = rest.get(first.len_utf8()..).unwrap_or("");
            }
        }
        normalize(sum)
    }
}

pub fn normalize(mut v: Vec<f32>) -> Option<Vec<f32>> {
    if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0. && norm.is_finite() {
        for x in &mut v {
            *x /= norm;
        }
        Some(v)
    } else {
        None
    }
}

impl Embedder for Embeddings {
    fn model(&self) -> &str {
        &self.model
    }
    fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
    fn dimension(&self) -> usize {
        self.dimension
    }
    fn route(&self) -> &str {
        "local:json"
    }
    fn allows_private(&self) -> bool {
        true
    }
    fn embed(&self, texts: &[&str]) -> Result<Vec<Option<Vec<f32>>>, EmbedError> {
        Ok(texts.iter().map(|t| self.encode(t)).collect())
    }
}

fn bigrams(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 2 {
        return chars.into_iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .filter_map(|w| {
            let [c0, c1] = w else {
                return None;
            };
            let mut s = String::with_capacity(8);
            s.push(*c0);
            s.push(*c1);
            Some(s)
        })
        .collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    if dot.is_finite() { dot.max(0.) } else { 0. }
}

pub fn relevance(
    query: &str,
    body: &str,
    query_vector: Option<&[f32]>,
    vector: Option<&[f32]>,
) -> f32 {
    let pairs = bigrams(query);
    let lexical = if pairs.is_empty() {
        f32::from(body.contains(query))
    } else {
        pairs.iter().filter(|g| body.contains(g.as_str())).count() as f32 / pairs.len() as f32
    };
    let semantic = match (query_vector, vector) {
        (Some(q), Some(v)) => cosine(q, v),
        _ => 0.,
    };
    lexical + semantic
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryIntent {
    General,
    Relational,
    Temporal,
    Factual,
}

/// Pure heuristic query intent classifier for dynamic dual-path (document vs. graph) weighting.
pub fn classify_query_intent(query: &str) -> QueryIntent {
    let q = query.trim();
    let lower = q.to_ascii_lowercase();
    const RELATIONAL_MARKERS: &[&str] = &[
        "认识",
        "朋友",
        "关系",
        "家人",
        "同事",
        "同学",
        "室友",
        "伴侣",
        "对象",
        "谁的",
        "和谁",
        "跟谁",
        "讨厌谁",
        "喜欢谁",
        "住在",
        "住在哪",
        "是谁",
        "friend",
        "knows",
        "relation",
        "who is",
    ];
    if RELATIONAL_MARKERS
        .iter()
        .any(|m| q.contains(m) || lower.contains(m))
    {
        return QueryIntent::Relational;
    }
    const TEMPORAL_MARKERS: &[&str] = &[
        "昨天",
        "今天",
        "明天",
        "后天",
        "上周",
        "下周",
        "上次",
        "最近",
        "近期",
        "什么时候",
        "几点",
        "日程",
        "安排",
        "计划",
        "几点钟",
        "进度",
        "today",
        "tomorrow",
        "yesterday",
        "schedule",
        "when",
    ];
    if TEMPORAL_MARKERS
        .iter()
        .any(|m| q.contains(m) || lower.contains(m))
    {
        return QueryIntent::Temporal;
    }
    const FACTUAL_MARKERS: &[&str] = &[
        "是什么",
        "定义",
        "名字",
        "地址",
        "偏好",
        "过敏",
        "喜欢喝",
        "喜欢吃",
        "爱喝",
        "爱吃",
        "习惯",
        "配置",
        "密码",
        "型号",
        "哪种",
        "什么豆",
        "what is",
        "prefer",
        "allergy",
    ];
    if FACTUAL_MARKERS
        .iter()
        .any(|m| q.contains(m) || lower.contains(m))
    {
        return QueryIntent::Factual;
    }
    QueryIntent::General
}

pub struct RankItem<'a> {
    pub key: &'a SourceKey,
    pub text: &'a str,
    pub known_at: i64,
    pub vector: Option<&'a [f32]>,
    pub last_accessed_at: i64,
    pub importance_bp: u16,
    pub ttl_days: u32,
    pub decay_type: DecayType,
    pub pinned: bool,
    pub graph_score: f32,
}

impl<'a> RankItem<'a> {
    pub fn basic(
        key: &'a SourceKey,
        text: &'a str,
        known_at: i64,
        vector: Option<&'a [f32]>,
    ) -> Self {
        Self {
            key,
            text,
            known_at,
            vector,
            last_accessed_at: known_at,
            importance_bp: 5000,
            ttl_days: 30,
            decay_type: DecayType::Exponential,
            pinned: false,
            graph_score: 0.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RankOptions {
    pub limit: usize,
    pub mmr_lambda: f32,
    pub recency_reserve: usize,
    pub protect_importance_bp: u16,
}

impl Default for RankOptions {
    fn default() -> Self {
        Self {
            limit: 24,
            mmr_lambda: 0.7,
            recency_reserve: 2,
            protect_importance_bp: 8000,
        }
    }
}

fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f32;
    let union = a.union(b).count() as f32;
    if union > 0.0 { inter / union } else { 0.0 }
}

fn pair_similarity(
    a: &RankItem<'_>,
    b: &RankItem<'_>,
    terms_a: &BTreeSet<String>,
    terms_b: &BTreeSet<String>,
    bg_a: &BTreeSet<String>,
    bg_b: &BTreeSet<String>,
) -> f32 {
    if let (Some(va), Some(vb)) = (a.vector, b.vector)
        && va.len() == vb.len()
        && !va.is_empty()
    {
        return cosine(va, vb);
    }
    let term_sim = jaccard(terms_a, terms_b);
    let bg_sim = jaccard(bg_a, bg_b);
    term_sim.max(bg_sim)
}

/// Apply recency-reserve + Maximal Marginal Relevance (MMR) selection over already-scored items.
/// Preserves deterministic `SourceKey` tie-breaking.
pub fn select_with_mmr_and_recency(
    items: &[RankItem<'_>],
    scored: &[(usize, f32)],
    opts: &RankOptions,
) -> Vec<(usize, f32)> {
    if items.is_empty() || opts.limit == 0 {
        return Vec::new();
    }
    let limit = opts.limit.min(items.len());
    let lambda = if opts.mmr_lambda.is_finite() {
        opts.mmr_lambda.clamp(0.3, 1.0)
    } else {
        0.7
    };

    let mut score_by_idx: BTreeMap<usize, f32> = BTreeMap::new();
    for &(idx, sc) in scored {
        score_by_idx.insert(idx, sc);
    }

    let mut selected: Vec<(usize, f32)> = Vec::with_capacity(limit);
    let mut selected_set: BTreeSet<usize> = BTreeSet::new();

    let cmp_keys = |a: usize, b: usize| {
        items
            .get(a)
            .map(|x| x.key)
            .cmp(&items.get(b).map(|x| x.key))
    };

    // 1. Reserve recency slots when requested and either candidates exceed limit or scored pool is sparse.
    let reserve = opts.recency_reserve.min(limit);
    if reserve > 0 && (items.len() > limit || scored.len() < reserve) {
        let mut by_recent: Vec<usize> = (0..items.len()).collect();
        by_recent.sort_by(|&a, &b| {
            items
                .get(b)
                .map(|x| x.known_at)
                .cmp(&items.get(a).map(|x| x.known_at))
                .then_with(|| cmp_keys(a, b))
        });
        for idx in by_recent.into_iter().take(reserve) {
            let sc = *score_by_idx.get(&idx).unwrap_or(&0.0);
            selected.push((idx, sc));
            selected_set.insert(idx);
        }
    }

    // Build ordered remaining pool from scored items (best-first, deterministic ties).
    let mut pool: Vec<(usize, f32)> = scored
        .iter()
        .copied()
        .filter(|(idx, _)| !selected_set.contains(idx))
        .collect();
    pool.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));

    if lambda >= 0.999 || pool.is_empty() {
        for pair in pool {
            if selected.len() >= limit {
                break;
            }
            selected.push(pair);
        }
        selected.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));
        return selected;
    }

    let max_rel = pool
        .iter()
        .map(|(_, s)| *s)
        .fold(0.0f32, f32::max)
        .max(1e-6);

    let doc_terms: Vec<BTreeSet<String>> = items.iter().map(|it| extract_terms(it.text)).collect();
    let doc_bgs: Vec<BTreeSet<String>> = items.iter().map(|it| bigrams(it.text)).collect();

    while selected.len() < limit && !pool.is_empty() {
        let mut best_pos = 0usize;
        let mut best_mmr = f32::NEG_INFINITY;
        for (pos, &(idx, rel)) in pool.iter().enumerate() {
            let norm_rel = (rel / max_rel).clamp(0.0, 1.0);
            let max_sim = selected
                .iter()
                .filter_map(|&(s_idx, _)| {
                    Some(pair_similarity(
                        items.get(idx)?,
                        items.get(s_idx)?,
                        doc_terms.get(idx)?,
                        doc_terms.get(s_idx)?,
                        doc_bgs.get(idx)?,
                        doc_bgs.get(s_idx)?,
                    ))
                })
                .fold(0.0f32, f32::max);
            let mmr = lambda * norm_rel - (1.0 - lambda) * max_sim;
            let better = match mmr.total_cmp(&best_mmr) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => pool
                    .get(best_pos)
                    .is_some_and(|&(best_idx, _)| cmp_keys(idx, best_idx).is_lt()),
                std::cmp::Ordering::Less => false,
            };
            if better {
                best_mmr = mmr;
                best_pos = pos;
            }
        }
        let chosen = pool.remove(best_pos);
        selected.push(chosen);
    }

    selected
}

/// Authorized-domain-only dual-path fusion (sparse + dense document path + graph path)
/// with query-intent weighting, cross-path bonus, importance + typed time decay, and MMR + recency reserve.
/// Guarantees: all DF statistics are computed exclusively over `items`; ties are broken by `SourceKey`.
pub fn rank_candidates_v2(
    query: &str,
    query_vector: Option<&[f32]>,
    items: &[RankItem<'_>],
    now: i64,
    opts: &RankOptions,
) -> Vec<(usize, f32)> {
    if items.is_empty() || opts.limit == 0 {
        return Vec::new();
    }
    let q_terms = extract_terms(query);
    let q_bgs = bigrams(query);
    let n = items.len() as f32;
    let doc_terms: Vec<BTreeSet<String>> = items.iter().map(|it| extract_terms(it.text)).collect();
    let doc_bgs: Vec<BTreeSet<String>> = items.iter().map(|it| bigrams(it.text)).collect();

    let mut df: BTreeMap<&str, usize> = BTreeMap::new();
    for term in &q_terms {
        let count = doc_terms
            .iter()
            .filter(|set| set.contains(term.as_str()))
            .count();
        if count > 0 {
            df.insert(term.as_str(), count);
        }
    }
    let mut bg_df: BTreeMap<&str, usize> = BTreeMap::new();
    for bg in &q_bgs {
        let count = doc_bgs
            .iter()
            .filter(|set| set.contains(bg.as_str()))
            .count();
        if count > 0 {
            bg_df.insert(bg.as_str(), count);
        }
    }

    let mut sparse_ranked: Vec<(usize, f32)> = Vec::new();
    let mut dense_ranked: Vec<(usize, f32)> = Vec::new();
    let mut graph_ranked: Vec<(usize, f32)> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let mut s_score = 0.0f32;
        if q_terms.is_empty() && q_bgs.is_empty() {
            if !query.is_empty() && item.text.contains(query) {
                s_score = 1.0;
            }
        } else {
            for term in &q_terms {
                if doc_terms
                    .get(idx)
                    .is_some_and(|set| set.contains(term.as_str()))
                {
                    let freq = *df.get(term.as_str()).unwrap_or(&1) as f32;
                    let idf = ((n - freq + 0.5) / (freq + 0.5) + 1.0).ln().max(0.1);
                    s_score += idf;
                }
            }
            // Mild bigram reinforcement for exact CJK substring matches when terms split differently.
            for bg in &q_bgs {
                if doc_bgs
                    .get(idx)
                    .is_some_and(|set| set.contains(bg.as_str()))
                {
                    let freq = *bg_df.get(bg.as_str()).unwrap_or(&1) as f32;
                    let idf = ((n - freq + 0.5) / (freq + 0.5) + 1.0).ln().max(0.1);
                    s_score += 0.35 * idf;
                }
            }
        }
        if s_score > 0.0 {
            sparse_ranked.push((idx, s_score));
        }

        if let (Some(qv), Some(dv)) = (query_vector, item.vector) {
            let d_score = cosine(qv, dv);
            if d_score > 0.15 {
                dense_ranked.push((idx, d_score));
            }
        }

        if item.graph_score.is_finite() && item.graph_score > 0.0 {
            graph_ranked.push((idx, item.graph_score));
        }
    }

    let cmp_keys = |a: usize, b: usize| {
        items
            .get(a)
            .map(|x| x.key)
            .cmp(&items.get(b).map(|x| x.key))
    };
    sparse_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));
    dense_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));
    graph_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));

    const RRF_K: f32 = 60.0;
    let mut doc_rrf: BTreeMap<usize, f32> = BTreeMap::new();
    for (rank, (idx, _)) in sparse_ranked.iter().enumerate() {
        *doc_rrf.entry(*idx).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
    }
    for (rank, (idx, _)) in dense_ranked.iter().enumerate() {
        *doc_rrf.entry(*idx).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
    }
    let max_doc = doc_rrf.values().copied().fold(0.0f32, f32::max);

    let mut graph_rrf: BTreeMap<usize, f32> = BTreeMap::new();
    for (rank, (idx, raw_g)) in graph_ranked.iter().enumerate() {
        let g = (1.0 / (RRF_K + rank as f32 + 1.0)) * (1.0 + raw_g.min(4.0) * 0.15);
        graph_rrf.insert(*idx, g);
    }
    let max_graph = graph_rrf.values().copied().fold(0.0f32, f32::max);

    let intent = classify_query_intent(query);
    let (w_doc, w_graph) = match intent {
        QueryIntent::General => (0.70f32, 0.30f32),
        QueryIntent::Relational => (0.50f32, 0.50f32),
        QueryIntent::Factual => (0.85f32, 0.15f32),
        QueryIntent::Temporal => (0.75f32, 0.25f32),
    };

    let mut hit_indices: BTreeSet<usize> = BTreeSet::new();
    hit_indices.extend(doc_rrf.keys().copied());
    hit_indices.extend(graph_rrf.keys().copied());

    let mut scored: Vec<(usize, f32)> = Vec::with_capacity(hit_indices.len());
    for idx in hit_indices {
        let Some(item) = items.get(idx) else {
            continue;
        };
        let d_norm = if max_doc > 0.0 {
            doc_rrf.get(&idx).copied().unwrap_or(0.0) / max_doc
        } else {
            0.0
        };
        let g_norm = if max_graph > 0.0 {
            graph_rrf.get(&idx).copied().unwrap_or(0.0) / max_graph
        } else {
            0.0
        };
        let cross_bonus = if d_norm > 0.0 && g_norm > 0.0 {
            0.08
        } else {
            0.0
        };
        let base = w_doc * d_norm + w_graph * g_norm + cross_bonus;

        let imp_factor = 0.75 + 0.50 * (item.importance_bp.min(10_000) as f32 / 10_000.0);
        let ref_ts = if item.last_accessed_at > 0 {
            item.last_accessed_at
        } else {
            item.known_at
        };
        let days_since = now.saturating_sub(ref_ts).max(0) as f32 / 86_400_000.0;
        let decay = compute_decay_score(
            item.decay_type,
            item.ttl_days,
            days_since,
            item.pinned,
            item.importance_bp,
            opts.protect_importance_bp,
        );
        let decay_weight = if intent == QueryIntent::Temporal {
            0.30 + 0.70 * decay
        } else {
            0.55 + 0.45 * decay
        };
        let total = base * imp_factor * decay_weight;
        scored.push((idx, total));
    }

    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| cmp_keys(a.0, b.0)));

    select_with_mmr_and_recency(items, &scored, opts)
}

/// Authorized-domain-only sparse + dense Reciprocal Rank Fusion with time decay.
/// Kept backward-compatible for existing P3/NF callers by delegating to `rank_candidates_v2`
/// with `mmr_lambda = 1.0` and `recency_reserve = 0`.
pub fn rank_candidates(
    query: &str,
    query_vector: Option<&[f32]>,
    items: &[RankItem<'_>],
    now: i64,
    limit: usize,
) -> Vec<(usize, f32)> {
    rank_candidates_v2(
        query,
        query_vector,
        items,
        now,
        &RankOptions {
            limit,
            mmr_lambda: 1.0,
            recency_reserve: 0,
            protect_importance_bp: 8000,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str) -> SourceKey {
        SourceKey {
            instance: "local:dev".into(),
            kind: "message".into(),
            id: id.into(),
        }
    }

    #[test]
    fn mmr_suppresses_near_duplicates_and_promotes_diverse_context() {
        let keys: Vec<SourceKey> = (0..7).map(|i| key(&format!("m{i}"))).collect();
        let texts = [
            "明天开会讨论项目进度",
            "明天开会讨论项目进度安排",
            "明天开会讨论项目进度细节",
            "明天开会讨论项目进度和分工",
            "明天开会讨论项目进度需要准备材料",
            "明天开会讨论项目进度不要迟到",
            "新架构评审背景：明天开会重点核对数据库分片方案",
        ];
        let items: Vec<RankItem<'_>> = (0..7)
            .map(|i| RankItem::basic(&keys[i], texts[i], 1_000 + i as i64 * 10, None))
            .collect();
        let ranked = rank_candidates_v2(
            "明天开会",
            None,
            &items,
            2_000,
            &RankOptions {
                limit: 3,
                mmr_lambda: 0.55,
                recency_reserve: 0,
                protect_importance_bp: 8000,
            },
        );
        let picked: Vec<usize> = ranked.iter().map(|(i, _)| *i).collect();
        assert!(
            picked.contains(&6),
            "MMR should surface the diverse architecture context: picked={picked:?}"
        );
    }

    #[test]
    fn relational_intent_boosts_graph_score() {
        let k1 = key("m1");
        let k2 = key("m2");
        let mut i1 = RankItem::basic(&k1, "普通日常聊天记录", 1000, None);
        i1.graph_score = 1.5;
        let i2 = RankItem::basic(&k2, "普通日常聊天朋友记录", 1000, None);
        let ranked = rank_candidates_v2(
            "乙的朋友住在哪？",
            None,
            &[i1, i2],
            2000,
            &RankOptions {
                limit: 2,
                mmr_lambda: 1.0,
                recency_reserve: 0,
                protect_importance_bp: 8000,
            },
        );
        assert_eq!(ranked[0].0, 0);
    }
}
