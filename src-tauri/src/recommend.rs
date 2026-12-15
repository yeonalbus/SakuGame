//! v0.9.0 Phase 1：统一用户兴趣画像引擎（全库 TF-IDF + 时间衰减）。
//!
//! 依据 `DSPlans/plans/0.9.0/v0.9.0-implementation-plan.md` Phase 1 与
//! `YeonPlans/版本规划/0.9.0/0.9.0智能推荐与缓存淘汰算法设计_gemini.md` 第二章。
//! Phase 2 / 3 的淘汰推荐与抽卡推荐引擎将在此基础上扩展。

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::Db;
use crate::error::AppResult;
use crate::models::{
    EvictionCandidate, EvictionFeedbackPayload, EvictionPlanResult, EvictionReasonChip,
};

// ---------------------------------------------------------------------------
// 已拍板默认超参数（v0.9.0 定稿，代码常量与施工方案「已拍板口径」同步）
// ---------------------------------------------------------------------------

/// 画像合成：游玩时长权重（$\alpha_1$）
pub const PROFILE_ALPHA_DURATION: f64 = 0.45;
/// 画像合成：游玩次数权重（$\alpha_2$）
pub const PROFILE_ALPHA_COUNT: f64 = 0.35;
/// 画像合成：收藏权重（$\alpha_3$）
pub const PROFILE_ALPHA_COLLECT: f64 = 0.80;
/// 画像合成：随笔权重（$\alpha_4$）
pub const PROFILE_ALPHA_NOTE: f64 = 0.40;
/// 画像合成：时间衰减率（按天，$\lambda_u$）
pub const PROFILE_DECAY_LAMBDA_U: f64 = 0.015;

/// 淘汰推荐：近期活跃度衰减率（$\lambda_{\text{rec}}$）
pub const EVICTION_DECAY_LAMBDA_REC: f64 = 0.05;
/// 淘汰推荐：5 维连续特征的先验权重 $w_0$
pub const EVICTION_PRIOR_WEIGHTS: [f64; 5] = [0.32, 0.18, 0.22, 0.18, 0.10];
/// 淘汰推荐：Pairwise 学习率（$\eta$）
pub const EVICTION_PAIRWISE_ETA: f64 = 0.08;
/// 淘汰推荐：L2 正则系数（$\gamma$）
pub const EVICTION_REG_LAMBDA: f64 = 0.05;
/// 淘汰推荐：权重裁剪下界
pub const EVICTION_WEIGHT_MIN: f64 = 0.05;
/// 淘汰推荐：权重裁剪上界
pub const EVICTION_WEIGHT_MAX: f64 = 0.60;
/// 淘汰推荐：后悔信号学习率（$\eta_{\text{regret}}$）
pub const EVICTION_REGRET_ETA: f64 = 0.12;
/// 淘汰推荐：保护期（天）
pub const EVICTION_PROTECT_DAYS: i64 = 7;
/// 淘汰推荐：后悔期（天）
pub const EVICTION_REGRET_DAYS: i64 = 14;
/// 淘汰推荐：0-1 背包离散化粒度（64 MiB）
pub const EVICTION_KNAPSACK_GRANULARITY_BYTES: i64 = 64 * 1024 * 1024;

/// 抽卡推荐：即时模式权重 `[Sim, Q_hat, Ready, Cost(负), Explore]`
pub const RECOMMEND_BETA_INSTANT: [f64; 5] = [0.34, 0.12, 0.34, 0.24, 0.08];
/// 抽卡推荐：沉浸模式权重 `[Sim, Q_hat, Ready, Cost(负), Explore]`
pub const RECOMMEND_BETA_IMMERSIVE: [f64; 5] = [0.38, 0.34, 0.06, 0.05, 0.22];
/// 抽卡推荐：贝叶斯平滑先验样本量（$m_0$）
pub const RECOMMEND_BAYES_M0: f64 = 5.0;
/// 抽卡推荐：全库无评分时的回退均值
pub const RECOMMEND_RATING_FALLBACK: f64 = 0.5;
/// 抽卡推荐：MMR 多样性权重（$\lambda_{\text{div}}$）
pub const RECOMMEND_MMR_LAMBDA: f64 = 0.72;
/// 抽卡推荐：MMR 候选集规模（Top-M）
pub const RECOMMEND_MMR_TOP_M: usize = 30;
/// 抽卡推荐：冷却天数
pub const RECOMMEND_COOLDOWN_DAYS: i64 = 7;
/// 抽卡推荐：随机扰动上界（`[0, 0.14]`）
pub const RECOMMEND_NOISE_MAX: f64 = 0.14;

/// 特征词条前缀：标签 / 社团 / 系列 / 作品类型（避免不同维度同名串维）
const TERM_TAG: &str = "tag:";
const TERM_MAKER: &str = "maker:";
const TERM_SERIES: &str = "series:";
const TERM_WORK_TYPE: &str = "type:";

/// 稀疏 TF-IDF 向量：`(词表下标, 权重)`，按词表下标升序。
pub type SparseVec = Vec<(usize, f64)>;

/// 全库用户兴趣画像（Phase 2 / 3 复用）。
pub struct UserProfile {
    /// 特征词表（`tag:<id>` / `maker:<id>` / `series:<name>` / `type:<name>`）
    pub vocab: Vec<String>,
    /// 游戏 id → L2 归一化稀疏 TF-IDF 向量 $\mathbf{g}_i$（空词条游戏为同 id 空向量）
    pub game_vectors: HashMap<i64, SparseVec>,
    /// 游戏 id → 隐式偏好强度 $r_i$（只含 $r_i > 0$ 的游戏，即交互集合 $\mathcal{H}$）
    pub interaction_weights: HashMap<i64, f64>,
    /// L2 归一化的用户兴趣向量 $\mathbf{u}$（冷启动全 0）
    pub user_vector: Vec<f64>,
}

impl UserProfile {
    /// 游戏 $j$ 与用户兴趣向量 $\mathbf{u}$ 的余弦相似度。
    ///
    /// 两侧均已 L2 归一化，点积即余弦；游戏无词条或冷启动（$\mathbf{u} = \mathbf{0}$）时安全返回 `0.0`。
    pub fn similarity(&self, game_id: i64) -> f64 {
        let Some(vec) = self.game_vectors.get(&game_id) else {
            return 0.0;
        };
        let dot: f64 = vec
            .iter()
            .filter_map(|&(idx, w)| self.user_vector.get(idx).map(|u| u * w))
            .sum();
        if dot.is_finite() {
            dot.clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }
}

/// 稠密向量余弦相似度；任一侧模长为 0 或非有限值时返回 `0.0`（不产生 `NaN`）。
pub fn cosine_sim(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for i in 0..n {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 0.0 || !denom.is_finite() {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// 构建全库用户兴趣画像。
///
/// - 词条来源：`game_metadata.tags_json`、`maker_id`、`series_name`、`work_type`；
/// - IDF：$\ln((N+1)/(df(t)+1)) + 1$，$N$ = 全库游戏数；
/// - 隐式偏好 $r_i = \sigma(\alpha_1 \ln(1 + T_i/60) + \alpha_2 \ln(1 + C_i)
///   + \alpha_3 \mathbb{I}_{collect} + \alpha_4 \mathbb{I}_{note}) \cdot e^{-\lambda_u \Delta t_i}$；
/// - 从未玩过（`play_count == 0 && play_duration_secs == 0`）按无游玩交互处理：时间衰减不适用，
///   仅由收藏 / 随笔显式信号贡献；两者皆无则 $r_i = 0$、不进入 $\mathcal{H}$；
/// - 有历史游玩统计但缺 `last_played_at` 时回退 `game_versions.updated_at`，再空则 `created_at`。
///
/// `now_ts` 为 Unix 秒，用于计算 $\Delta t_i$。
pub fn build_library_profile(conn: &Connection, now_ts: i64) -> AppResult<UserProfile> {
    // 1. 全库游戏与词条字段（缺失元数据的游戏按无词条处理）
    let mut stmt = conn.prepare(
        "SELECT g.id,
                COALESCE(m.tags_json, '[]'),
                COALESCE(m.maker_id, ''),
                COALESCE(m.series_name, ''),
                COALESCE(m.work_type, ''),
                g.user_notes_json,
                EXISTS(SELECT 1 FROM collection_games cg WHERE cg.game_id = g.id)
         FROM games g
         LEFT JOIN game_metadata m ON m.game_id = g.id
         ORDER BY g.id",
    )?;
    let mut games: Vec<(i64, String, String, String, String, String, i64)> = Vec::new();
    {
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            games.push(row?);
        }
    }

    // 2. 版本聚合：总时长 T_i、总次数 C_i、最近可解析游玩时间戳
    struct GameSignals {
        duration: i64,
        count: i64,
        last_played_ts: Option<i64>,
    }
    let mut signals: HashMap<i64, GameSignals> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT game_id, play_count, play_duration_secs, last_played_at, updated_at, created_at
             FROM game_versions",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (gid, count, duration, last_played_at, updated_at, created_at) = row?;
            let entry = signals.entry(gid).or_insert(GameSignals {
                duration: 0,
                count: 0,
                last_played_ts: None,
            });
            entry.duration += duration.max(0);
            entry.count += count.max(0);
            let has_stats = count > 0 || duration > 0;
            let ts = last_played_at
                .as_deref()
                .and_then(parse_ts)
                .or_else(|| {
                    if has_stats {
                        parse_ts(&updated_at).or_else(|| parse_ts(&created_at))
                    } else {
                        None
                    }
                });
            if let Some(ts) = ts {
                entry.last_played_ts =
                    Some(entry.last_played_ts.map_or(ts, |cur| cur.max(ts)));
            }
        }
    }

    // 3. 词条集合与全库词表（BTreeSet 保证顺序确定）
    let mut per_game_terms: Vec<BTreeSet<String>> = Vec::with_capacity(games.len());
    let mut all_terms: BTreeSet<String> = BTreeSet::new();
    for (_, tags_json, maker_id, series_name, work_type, _, _) in &games {
        let mut set: BTreeSet<String> = BTreeSet::new();
        for tag in parse_tags(tags_json) {
            set.insert(format!("{TERM_TAG}{tag}"));
        }
        let maker = maker_id.trim();
        if !maker.is_empty() {
            set.insert(format!("{TERM_MAKER}{maker}"));
        }
        let series = series_name.trim();
        if !series.is_empty() {
            set.insert(format!("{TERM_SERIES}{series}"));
        }
        let wtype = work_type.trim();
        if !wtype.is_empty() {
            set.insert(format!("{TERM_WORK_TYPE}{wtype}"));
        }
        all_terms.extend(set.iter().cloned());
        per_game_terms.push(set);
    }
    let vocab: Vec<String> = all_terms.into_iter().collect();
    let index: HashMap<&str, usize> = vocab
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();

    // 4. IDF 与每游戏 L2 归一化稀疏 TF-IDF 向量 g_i（二值 TF）
    let n_games = games.len() as f64;
    let mut df = vec![0.0f64; vocab.len()];
    for set in &per_game_terms {
        for term in set {
            df[index[term.as_str()]] += 1.0;
        }
    }
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| ((n_games + 1.0) / (d + 1.0)).ln() + 1.0)
        .collect();

    let mut game_vectors: HashMap<i64, SparseVec> = HashMap::new();
    for ((gid, _, _, _, _, _, _), set) in games.iter().zip(per_game_terms.iter()) {
        let mut vec: SparseVec = set
            .iter()
            .map(|term| {
                let idx = index[term.as_str()];
                (idx, idf[idx])
            })
            .collect();
        vec.sort_by_key(|&(idx, _)| idx);
        let norm = vec.iter().map(|(_, w)| w * w).sum::<f64>().sqrt();
        if norm > 0.0 {
            for (_, w) in vec.iter_mut() {
                *w /= norm;
            }
        }
        game_vectors.insert(*gid, vec);
    }

    // 5. 隐式偏好强度 r_i
    let mut interaction_weights: HashMap<i64, f64> = HashMap::new();
    for (gid, _, _, _, _, notes_json, collected_flag) in &games {
        let sig = signals.get(gid);
        let duration = sig.map_or(0, |s| s.duration);
        let count = sig.map_or(0, |s| s.count);
        let last_ts = sig.and_then(|s| s.last_played_ts);
        let collect = *collected_flag != 0;
        let note = has_notes(notes_json);
        let never_played = count == 0 && duration == 0;

        let r = if never_played {
            // 无游玩交互：时间衰减不适用；仅显式信号贡献
            if !collect && !note {
                0.0
            } else {
                sigmoid(
                    PROFILE_ALPHA_COLLECT * f64::from(u8::from(collect))
                        + PROFILE_ALPHA_NOTE * f64::from(u8::from(note)),
                )
            }
        } else {
            let base = sigmoid(
                PROFILE_ALPHA_DURATION * (1.0 + duration as f64 / 60.0).ln()
                    + PROFILE_ALPHA_COUNT * (1.0 + count as f64).ln()
                    + PROFILE_ALPHA_COLLECT * f64::from(u8::from(collect))
                    + PROFILE_ALPHA_NOTE * f64::from(u8::from(note)),
            );
            let decay = match last_ts {
                Some(ts) => {
                    let days = (now_ts - ts).max(0) as f64 / 86_400.0;
                    (-PROFILE_DECAY_LAMBDA_U * days).exp()
                }
                // 回退链耗尽（无任何可解析时间）：时间未知，不作衰减
                None => 1.0,
            };
            base * decay
        };
        if r > 0.0 {
            interaction_weights.insert(*gid, r);
        }
    }

    // 6. 用户兴趣向量 u = normalize(Σ_{i∈H} r_i · g_i)
    let mut user_vector = vec![0.0f64; vocab.len()];
    for (gid, r) in &interaction_weights {
        if let Some(vec) = game_vectors.get(gid) {
            for &(idx, w) in vec {
                user_vector[idx] += r * w;
            }
        }
    }
    let norm = user_vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 {
        for x in user_vector.iter_mut() {
            *x /= norm;
        }
    }

    Ok(UserProfile {
        vocab,
        game_vectors,
        interaction_weights,
        user_vector,
    })
}

fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

fn parse_ts(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

fn parse_tags(json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<serde_json::Value>>(json)
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn has_notes(json: &str) -> bool {
    matches!(
        serde_json::from_str::<serde_json::Value>(json),
        Ok(serde_json::Value::Array(ref a)) if !a.is_empty()
    )
}

// ---------------------------------------------------------------------------
// v0.9.0 Phase 2：缓存池智能淘汰推荐（特征 + 在线权重自学习 + 0-1 背包）
// ---------------------------------------------------------------------------

/// 当前 Unix 秒时间戳
pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 构建淘汰推荐计划的输入（容量口径由命令层按 `cache::usage_with` 统一算好）
pub struct EvictionPlanInput<'a> {
    pub target_game_name: &'a str,
    pub target_version_label: &'a str,
    pub need_bytes: i64,
    /// 与 `cache::pool_capacity_reason` 拦截口径一致：min(quota - used, available_bytes)
    pub avail_bytes: i64,
    pub cache_cap_bytes: i64,
    pub disk_free_bytes: i64,
    pub now_ts: i64,
    /// 返回 busy 原因（运行中 / 有活跃任务）；None = 可移出
    pub busy_reason: &'a dyn Fn(i64) -> Option<String>,
}

/// 读取 `eviction` 保留价值权重；缺失或非法时回退先验。
pub fn load_eviction_weights(conn: &Connection) -> AppResult<[f64; 5]> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT weights_json FROM algo_weights WHERE model_key='eviction'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .as_deref()
        .and_then(parse_weights)
        .unwrap_or(EVICTION_PRIOR_WEIGHTS))
}

fn parse_weights(raw: &str) -> Option<[f64; 5]> {
    let v: Vec<f64> = serde_json::from_str(raw).ok()?;
    if v.len() != 5 || v.iter().any(|x| !x.is_finite() || *x < 0.0) {
        return None;
    }
    if v.iter().sum::<f64>() <= 0.0 {
        return None;
    }
    Some([v[0], v[1], v[2], v[3], v[4]])
}

/// 权重裁剪到 `[0.05, 0.60]` 后归一化（和为 1）
fn clip_normalize_weights(w: &mut [f64; 5]) {
    for x in w.iter_mut() {
        if !x.is_finite() {
            *x = 0.0;
        }
        *x = x.clamp(EVICTION_WEIGHT_MIN, EVICTION_WEIGHT_MAX);
    }
    let sum: f64 = w.iter().sum();
    if sum > 0.0 {
        for x in w.iter_mut() {
            *x /= sum;
        }
    } else {
        *w = EVICTION_PRIOR_WEIGHTS;
    }
}

fn rfc3339_from_ts(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339())
}

fn save_eviction_weights(conn: &Connection, w: &[f64; 5], now_ts: i64) -> AppResult<()> {
    let json = serde_json::to_string(w).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        "INSERT OR REPLACE INTO algo_weights(model_key, weights_json, updated_at)
         VALUES('eviction', ?1, ?2)",
        params![json, rfc3339_from_ts(now_ts)],
    )?;
    Ok(())
}

/// 把 5 维特征载荷校验并夹到 [0, 1]
fn parse_feature_vec(v: &[f64]) -> Option<[f64; 5]> {
    if v.len() != 5 || v.iter().any(|x| !x.is_finite()) {
        return None;
    }
    Some([
        v[0].clamp(0.0, 1.0),
        v[1].clamp(0.0, 1.0),
        v[2].clamp(0.0, 1.0),
        v[3].clamp(0.0, 1.0),
        v[4].clamp(0.0, 1.0),
    ])
}

/// BPR-Logistic 单对样本更新：`i ≻ j`（i 更值得保留）
fn pairwise_update(weights: &mut [f64; 5], x_i: &[f64; 5], x_j: &[f64; 5]) {
    let mut w = *weights;
    let mut diff = 0.0;
    for k in 0..5 {
        diff += w[k] * (x_i[k] - x_j[k]);
    }
    let p = sigmoid(diff);
    let grad = 1.0 - p;
    for k in 0..5 {
        w[k] += EVICTION_PAIRWISE_ETA * grad * (x_i[k] - x_j[k])
            - EVICTION_PAIRWISE_ETA * EVICTION_REG_LAMBDA * (w[k] - EVICTION_PRIOR_WEIGHTS[k]);
    }
    clip_normalize_weights(&mut w);
    *weights = w;
}

/// 后悔惩罚性拉高：`w ← Normalize(w + η_regret · x · e^{-Δt/7})`
fn regret_update(weights: &mut [f64; 5], x: &[f64; 5], days_since_evict: f64) {
    let decay = (-days_since_evict.max(0.0) / 7.0).exp();
    let mut w = *weights;
    for k in 0..5 {
        w[k] += EVICTION_REGRET_ETA * x[k] * decay;
    }
    clip_normalize_weights(&mut w);
    *weights = w;
}

fn lookup_game_id(conn: &Connection, version_id: i64) -> AppResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT game_id FROM game_versions WHERE id=?1",
            params![version_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn insert_eviction_event(
    conn: &Connection,
    version_id: i64,
    game_id: i64,
    action: &str,
    features_json: &str,
    created_at: &str,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO eviction_events(version_id, game_id, action, features_json, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5)",
        params![version_id, game_id, action, features_json, created_at],
    )?;
    Ok(())
}

/// 用户确认移出时上报 Pairwise 反馈：仅此入口做在线权重学习。
///
/// - `unpicked` = 推荐了但用户取消勾选（用户认为更值得保留，`i ≻ j`）
/// - `picked` = 未被推荐但用户手动勾选（用户认为更可移出）
/// - 事件写入：selected 中推荐命中 → `recommended_accepted`；selected 中用户自选 → `user_picked`；
///   unpicked → `user_unpicked`（不是移出记录，后悔信号不匹配）。
pub fn submit_eviction_feedback(
    conn: &Connection,
    payload: &EvictionFeedbackPayload,
    now_ts: i64,
) -> AppResult<[f64; 5]> {
    let mut features: HashMap<i64, [f64; 5]> = HashMap::new();
    for (vid, f) in &payload.candidate_features {
        if let Some(parsed) = parse_feature_vec(f) {
            features.insert(*vid, parsed);
        }
    }
    let rec: HashSet<i64> = payload.recommended_ids.iter().copied().collect();
    let sel: HashSet<i64> = payload.selected_ids.iter().copied().collect();

    let mut unpicked: Vec<i64> = rec.difference(&sel).copied().collect();
    let mut picked: Vec<i64> = sel.difference(&rec).copied().collect();
    unpicked.sort_unstable();
    picked.sort_unstable();

    let mut weights = load_eviction_weights(conn)?;
    const MAX_PAIRS: usize = 64;
    let mut pairs = 0usize;
    'outer: for i in &unpicked {
        let Some(xi) = features.get(i) else { continue };
        for j in &picked {
            let Some(xj) = features.get(j) else { continue };
            pairwise_update(&mut weights, xi, xj);
            pairs += 1;
            if pairs >= MAX_PAIRS {
                break 'outer;
            }
        }
    }

    let created_at = rfc3339_from_ts(now_ts);
    let tx = conn.unchecked_transaction()?;
    save_eviction_weights(&tx, &weights, now_ts)?;

    let mut selected: Vec<i64> = sel.iter().copied().collect();
    selected.sort_unstable();
    let mut events: Vec<(i64, &'static str)> = Vec::new();
    for vid in selected {
        let action = if rec.contains(&vid) {
            "recommended_accepted"
        } else {
            "user_picked"
        };
        events.push((vid, action));
    }
    for vid in &unpicked {
        events.push((*vid, "user_unpicked"));
    }

    for (vid, action) in events {
        let Some(game_id) = lookup_game_id(&tx, vid)? else {
            continue;
        };
        let feat = features
            .get(&vid)
            .and_then(|x| serde_json::to_string(x).ok())
            .unwrap_or_else(|| "[]".to_string());
        insert_eviction_event(&tx, vid, game_id, action, &feat, &created_at)?;
    }
    tx.commit()?;
    Ok(weights)
}

/// 后悔信号（Hit-after-Evict）：移出后 14 天内又被搬回缓存池时，按移出记录特征做一次权重拉高并记 `re_cached`。
///
/// 只匹配 `recommended_accepted` / `user_picked`（`user_unpicked` 不是移出记录）；
/// 同一条移出记录若已有更新的 `re_cached` 则跳过，避免重复惩罚。
pub fn on_version_recached(db: &Db, version_id: i64, now_ts: i64) -> AppResult<()> {
    db.with(|conn| on_version_recached_conn(conn, version_id, now_ts))
}

fn on_version_recached_conn(conn: &Connection, version_id: i64, now_ts: i64) -> AppResult<()> {
    struct EvRow {
        game_id: i64,
        action: String,
        features_json: String,
        created_at: String,
    }
    let mut stmt = conn.prepare(
        "SELECT game_id, action, features_json, created_at FROM eviction_events
         WHERE version_id=?1 ORDER BY id DESC",
    )?;
    let rows: Vec<EvRow> = stmt
        .query_map(params![version_id], |r| {
            Ok(EvRow {
                game_id: r.get(0)?,
                action: r.get(1)?,
                features_json: r.get(2)?,
                created_at: r.get(3)?,
            })
        })?
        .filter_map(|r| r.ok())
        .collect();

    let window_secs = EVICTION_REGRET_DAYS * 86_400;
    let Some(rec_idx) = rows.iter().position(|r| {
        matches!(r.action.as_str(), "recommended_accepted" | "user_picked")
            && parse_ts(&r.created_at)
                .is_some_and(|ts| now_ts - ts >= 0 && now_ts - ts <= window_secs)
    }) else {
        return Ok(());
    };
    // 该移出记录之后已经有 re_cached（行按 id 倒序，索引更小 = 更新）→ 已处理
    if rows[..rec_idx].iter().any(|r| r.action == "re_cached") {
        return Ok(());
    }
    let record = &rows[rec_idx];
    let Some(x) = parse_feature_vec(
        &serde_json::from_str::<Vec<f64>>(&record.features_json).unwrap_or_default(),
    ) else {
        return Ok(());
    };
    let evict_ts = parse_ts(&record.created_at).unwrap_or(now_ts);
    let days = (now_ts - evict_ts).max(0) as f64 / 86_400.0;

    let mut weights = load_eviction_weights(conn)?;
    regret_update(&mut weights, &x, days);
    let tx = conn.unchecked_transaction()?;
    save_eviction_weights(&tx, &weights, now_ts)?;
    insert_eviction_event(
        &tx,
        version_id,
        record.game_id,
        "re_cached",
        &record.features_json,
        &rfc3339_from_ts(now_ts),
    )?;
    tx.commit()?;
    Ok(())
}

fn median_duration(sorted: &[i64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid] as f64
    } else {
        (sorted[mid - 1] as f64 + sorted[mid] as f64) / 2.0
    }
}

fn format_size(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{} B", bytes.max(0))
    }
}

fn recent_play_label(days: f64) -> String {
    if days < 1.0 {
        "今天玩过".to_string()
    } else if days < 2.0 {
        "昨天玩过".to_string()
    } else {
        format!("{:.0} 天前玩过", days.floor())
    }
}

/// 按特征贡献挑选 2~3 条人话理由胶囊（保护期条目固定带一条 `keep` 胶囊）
#[allow(clippy::too_many_arguments)]
fn build_eviction_reasons(
    busy: Option<&str>,
    in_protect: bool,
    has_stats: bool,
    delta_days: Option<f64>,
    total_duration: i64,
    sim: f64,
    profile_ready: bool,
    size_bytes: i64,
    collected: bool,
    notes: bool,
    weights: &[f64; 5],
    features: &[f64; 5],
) -> Vec<EvictionReasonChip> {
    if let Some(reason) = busy {
        return vec![EvictionReasonChip {
            label: format!("{reason}，不可移出"),
            tone: "neg".to_string(),
        }];
    }
    let mut cands: Vec<(usize, f64, EvictionReasonChip)> = Vec::new();
    // 维度 0：近期活跃度
    if in_protect {
        let days = delta_days.unwrap_or(0.0);
        cands.push((
            0,
            weights[0] * features[0] + 1.0,
            EvictionReasonChip {
                label: recent_play_label(days),
                tone: "keep".to_string(),
            },
        ));
    } else if has_stats {
        let label = match delta_days {
            Some(days) => format!("{} 天未玩", days.floor().max(1.0) as i64),
            None => "最近活跃时间未知".to_string(),
        };
        cands.push((
            0,
            weights[0] * features[0],
            EvictionReasonChip {
                label,
                tone: "neg".to_string(),
            },
        ));
    } else {
        cands.push((
            0,
            weights[0] * features[0],
            EvictionReasonChip {
                label: "从未玩过".to_string(),
                tone: "neg".to_string(),
            },
        ));
    }
    // 维度 1：相对游玩投入
    if total_duration > 0 {
        let label = if total_duration >= 3600 {
            format!("累计游玩 {:.1} 小时", total_duration as f64 / 3600.0)
        } else {
            format!("累计仅玩 {} 分钟", (total_duration / 60).max(1))
        };
        let tone = if total_duration >= 3600 { "pos" } else { "neg" };
        cands.push((
            1,
            weights[1] * features[1],
            EvictionReasonChip {
                label,
                tone: tone.to_string(),
            },
        ));
    }
    // 维度 2：画像契合度（冷启动无画像时不乱说话）
    if profile_ready {
        if sim >= 0.5 {
            cands.push((
                2,
                weights[2] * features[2],
                EvictionReasonChip {
                    label: "近期兴趣匹配高".to_string(),
                    tone: "pos".to_string(),
                },
            ));
        } else if sim <= 0.15 {
            cands.push((
                2,
                weights[2] * features[2],
                EvictionReasonChip {
                    label: "近期兴趣匹配低".to_string(),
                    tone: "neg".to_string(),
                },
            ));
        }
    }
    // 维度 3：占用体积
    cands.push((
        3,
        weights[3] * features[3],
        EvictionReasonChip {
            label: format!("占用 {}", format_size(size_bytes)),
            tone: "neg".to_string(),
        },
    ));
    // 维度 4：显式偏好
    match (collected, notes) {
        (true, true) => cands.push((
            4,
            weights[4] * features[4],
            EvictionReasonChip {
                label: "已收藏 · 随笔".to_string(),
                tone: "pos".to_string(),
            },
        )),
        (true, false) => cands.push((
            4,
            weights[4] * features[4],
            EvictionReasonChip {
                label: "已收藏".to_string(),
                tone: "keep".to_string(),
            },
        )),
        (false, true) => cands.push((
            4,
            weights[4] * features[4],
            EvictionReasonChip {
                label: "已写随笔".to_string(),
                tone: "pos".to_string(),
            },
        )),
        (false, false) => {}
    }

    let mut chosen: Vec<(usize, f64, EvictionReasonChip)> = Vec::new();
    let mut remaining = cands;
    if in_protect {
        if let Some(pos) = remaining.iter().position(|(dim, _, _)| *dim == 0) {
            chosen.push(remaining.remove(pos));
        }
    }
    remaining.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let limit = if in_protect { 2 } else { 3 };
    chosen.extend(remaining.into_iter().take(limit));
    chosen.sort_by_key(|(dim, _, _)| *dim);
    chosen.into_iter().map(|(_, _, chip)| chip).collect()
}

fn ceil_units(bytes: i64) -> i64 {
    let g = EVICTION_KNAPSACK_GRANULARITY_BYTES;
    if bytes <= 0 {
        0
    } else {
        (bytes + g - 1) / g
    }
}

/// 覆盖型 0-1 背包：在 items 中选子集使 Σ units ≥ target，最小化 Σ value。
/// items: `(下标, units, value)`；返回被选下标（升序）与最小总价值，无解返回 None。
fn solve_cover_knapsack(
    items: &[(usize, i64, f64)],
    target_units: i64,
) -> Option<(Vec<usize>, f64)> {
    if target_units <= 0 {
        return Some((Vec::new(), 0.0));
    }
    let total_units: i64 = items.iter().map(|(_, u, _)| (*u).max(0)).sum();
    if total_units < target_units {
        return None;
    }
    const MAX_DP_UNITS: i64 = 200_000;
    if target_units > MAX_DP_UNITS {
        return greedy_cover(items, target_units);
    }
    let target = target_units as usize;
    let mut dp = vec![f64::INFINITY; target + 1];
    dp[0] = 0.0;
    // prev[i][t] = 处理到第 i 个物品时，达到状态 t 使用物品 i 之前的状态；-1 表示该状态未用物品 i
    let mut prev: Vec<Vec<i32>> = vec![vec![-1i32; target + 1]; items.len()];
    for (i, &(_, units, value)) in items.iter().enumerate() {
        let u = units.max(0) as usize;
        let old = dp.clone();
        for t in 0..=target {
            if !old[t].is_finite() {
                continue;
            }
            let nt = (t + u).min(target);
            let nv = old[t] + value.max(0.0);
            if nv < dp[nt] {
                dp[nt] = nv;
                prev[i][nt] = t as i32;
            }
        }
    }
    if !dp[target].is_finite() {
        return None;
    }
    let mut chosen = Vec::new();
    let mut t = target;
    for i in (0..items.len()).rev() {
        if prev[i][t] >= 0 {
            chosen.push(items[i].0);
            t = prev[i][t] as usize;
        }
    }
    chosen.sort_unstable();
    Some((chosen, dp[target]))
}

/// 超大容量兜底：按价值密度升序贪心选取覆盖（`target_units > 200_000`，即配额超过约 12.5 TiB）
fn greedy_cover(items: &[(usize, i64, f64)], target_units: i64) -> Option<(Vec<usize>, f64)> {
    let mut ordered: Vec<&(usize, i64, f64)> = items.iter().collect();
    ordered.sort_by(|a, b| {
        let da = a.2 / a.1.max(1) as f64;
        let db = b.2 / b.1.max(1) as f64;
        da.partial_cmp(&db)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut covered = 0i64;
    let mut chosen = Vec::new();
    let mut value = 0.0;
    for &&(idx, units, val) in &ordered {
        chosen.push(idx);
        value += val.max(0.0);
        covered += units.max(0);
        if covered >= target_units {
            chosen.sort_unstable();
            return Some((chosen, value));
        }
    }
    None
}

/// 在一组候选中按最小价值损失选子集覆盖 `gap` 字节；ceil 离散化后用实际字节复核并兜底补选。
fn select_cover(
    candidates: &[EvictionCandidate],
    idxs: &[usize],
    gap: i64,
    selected: &mut HashSet<usize>,
) {
    if gap <= 0 || idxs.is_empty() {
        return;
    }
    let items: Vec<(usize, i64, f64)> = idxs
        .iter()
        .map(|&i| {
            (
                i,
                ceil_units(candidates[i].size_bytes),
                candidates[i].retention_score,
            )
        })
        .collect();
    let chosen = solve_cover_knapsack(&items, ceil_units(gap))
        .map(|(v, _)| v)
        .unwrap_or_default();
    for i in &chosen {
        selected.insert(*i);
    }
    let mut covered: i64 = chosen.iter().map(|&i| candidates[i].size_bytes).sum();
    if covered < gap {
        let mut rest: Vec<usize> = idxs
            .iter()
            .copied()
            .filter(|i| !selected.contains(i))
            .collect();
        rest.sort_by(|&a, &b| {
            candidates[a]
                .retention_score
                .partial_cmp(&candidates[b].retention_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| candidates[b].size_bytes.cmp(&candidates[a].size_bytes))
                .then_with(|| a.cmp(&b))
        });
        for i in rest {
            if covered >= gap {
                break;
            }
            selected.insert(i);
            covered += candidates[i].size_bytes;
        }
    }
}

/// 构建淘汰推荐计划。
pub fn build_eviction_plan(
    conn: &Connection,
    input: &EvictionPlanInput<'_>,
) -> AppResult<EvictionPlanResult> {
    let weights = load_eviction_weights(conn)?;
    let profile = build_library_profile(conn, input.now_ts)?;
    let profile_ready = !profile.interaction_weights.is_empty();

    // 全库游戏投入与显式信号
    struct GameAgg {
        total_duration: i64,
        collected: bool,
        notes: bool,
    }
    let mut game_aggs: HashMap<i64, GameAgg> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT g.id, g.user_notes_json,
                    EXISTS(SELECT 1 FROM collection_games cg WHERE cg.game_id = g.id),
                    COALESCE((SELECT SUM(v.play_duration_secs) FROM game_versions v WHERE v.game_id = g.id), 0)
             FROM games g",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (gid, notes_json, collected, duration) = row?;
            game_aggs.insert(
                gid,
                GameAgg {
                    total_duration: duration.max(0),
                    collected: collected != 0,
                    notes: has_notes(&notes_json),
                },
            );
        }
    }
    let mut durations: Vec<i64> = game_aggs.values().map(|g| g.total_duration).collect();
    durations.sort_unstable();
    let median = median_duration(&durations);

    // 当前缓存池 100% 全集
    struct RawCand {
        version_id: i64,
        game_id: i64,
        size_bytes: i64,
        cache_created_at: String,
        game_name: String,
        cover_path: Option<String>,
        version_label: String,
        play_count: i64,
        play_duration_secs: i64,
        last_played_at: Option<String>,
        updated_at: String,
        created_at: String,
    }
    let mut raw: Vec<RawCand> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT ce.version_id, ce.game_id, ce.size_bytes, ce.created_at,
                    g.display_name, g.cover_path,
                    v.version_label, v.play_count, v.play_duration_secs,
                    v.last_played_at, v.updated_at, v.created_at
             FROM cache_entries ce
             JOIN games g ON g.id = ce.game_id
             JOIN game_versions v ON v.id = ce.version_id
             WHERE ce.status = 'ok'
             ORDER BY ce.version_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RawCand {
                version_id: r.get(0)?,
                game_id: r.get(1)?,
                size_bytes: r.get(2)?,
                cache_created_at: r.get(3)?,
                game_name: r.get(4)?,
                cover_path: r.get(5)?,
                version_label: r.get(6)?,
                play_count: r.get(7)?,
                play_duration_secs: r.get(8)?,
                last_played_at: r.get(9)?,
                updated_at: r.get(10)?,
                created_at: r.get(11)?,
            })
        })?;
        for row in rows {
            raw.push(row?);
        }
    }
    let max_ln = raw
        .iter()
        .map(|r| (1.0 + r.size_bytes.max(0) as f64).ln())
        .fold(0.0f64, f64::max);

    let mut candidates: Vec<EvictionCandidate> = Vec::with_capacity(raw.len());
    for r in &raw {
        let has_stats = r.play_count > 0 || r.play_duration_secs > 0;
        // 近期时间戳：有统计 → last_played_at → updated_at → created_at；
        // 从未玩过 → cache_entries.created_at（入池时间）
        let recent_ts = if has_stats {
            r.last_played_at
                .as_deref()
                .and_then(parse_ts)
                .or_else(|| parse_ts(&r.updated_at))
                .or_else(|| parse_ts(&r.created_at))
        } else {
            parse_ts(&r.cache_created_at)
        };
        let delta_days = recent_ts.map(|ts| (input.now_ts - ts).max(0) as f64 / 86_400.0);
        let x0 = delta_days
            .map(|d| (-EVICTION_DECAY_LAMBDA_REC * d).exp())
            .unwrap_or(0.0);
        let in_protect = has_stats
            && recent_ts.is_some_and(|ts| input.now_ts - ts <= EVICTION_PROTECT_DAYS * 86_400);

        let agg = game_aggs.get(&r.game_id);
        let total_duration = agg.map_or(0, |g| g.total_duration);
        let collected = agg.is_some_and(|g| g.collected);
        let notes = agg.is_some_and(|g| g.notes);
        let x1 = if total_duration <= 0 {
            0.0
        } else {
            let denom = (2.0 + median).ln(); // ln(1 + T_median + ε)，ε = 1 秒
            ((1.0 + total_duration as f64).ln() / denom).clamp(0.0, 1.0)
        };
        let sim = profile.similarity(r.game_id).clamp(0.0, 1.0);
        let x3 = if max_ln > 0.0 {
            ((1.0 + r.size_bytes.max(0) as f64).ln() / max_ln).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let x4 = (0.7 * f64::from(u8::from(collected)) + 0.3 * f64::from(u8::from(notes)))
            .clamp(0.0, 1.0);
        let features = [x0, x1, sim, x3, x4];
        let mut retention_score = 0.0;
        for k in 0..5 {
            retention_score += weights[k] * features[k];
        }
        let busy = (input.busy_reason)(r.version_id);
        let reasons = build_eviction_reasons(
            busy.as_deref(),
            in_protect,
            has_stats,
            delta_days,
            total_duration,
            sim,
            profile_ready,
            r.size_bytes,
            collected,
            notes,
            &weights,
            &features,
        );
        candidates.push(EvictionCandidate {
            version_id: r.version_id,
            game_id: r.game_id,
            game_name: r.game_name.clone(),
            version_label: r.version_label.clone(),
            cover_path: r.cover_path.clone(),
            size_bytes: r.size_bytes,
            recommended: false,
            in_protect_period: in_protect,
            busy_reason: busy,
            retention_score,
            reasons,
            features,
        });
    }

    let gap = (input.need_bytes - input.avail_bytes).max(0);
    let mut selected: HashSet<usize> = HashSet::new();
    let mut protect_fallback_used = false;
    let mut need_expand = false;
    if gap > 0 {
        let out_idx: Vec<usize> = (0..candidates.len())
            .filter(|&i| candidates[i].busy_reason.is_none() && !candidates[i].in_protect_period)
            .collect();
        let in_idx: Vec<usize> = (0..candidates.len())
            .filter(|&i| candidates[i].busy_reason.is_none() && candidates[i].in_protect_period)
            .collect();
        let out_total: i64 = out_idx.iter().map(|&i| candidates[i].size_bytes.max(0)).sum();
        let in_total: i64 = in_idx.iter().map(|&i| candidates[i].size_bytes.max(0)).sum();
        if out_total >= gap {
            select_cover(&candidates, &out_idx, gap, &mut selected);
        } else {
            selected.extend(out_idx.iter().copied());
            let remaining = gap - out_total;
            if in_total >= remaining {
                protect_fallback_used = !in_idx.is_empty();
                select_cover(&candidates, &in_idx, remaining, &mut selected);
            } else {
                protect_fallback_used = !in_idx.is_empty();
                selected.extend(in_idx.iter().copied());
                need_expand = true;
            }
        }
    }
    for (i, c) in candidates.iter_mut().enumerate() {
        c.recommended = c.busy_reason.is_none() && selected.contains(&i);
    }

    Ok(EvictionPlanResult {
        target_game_name: input.target_game_name.to_string(),
        target_version_label: input.target_version_label.to_string(),
        need_bytes: input.need_bytes,
        avail_bytes: input.avail_bytes,
        gap_bytes: gap,
        cache_cap_bytes: input.cache_cap_bytes,
        disk_free_bytes: input.disk_free_bytes,
        protect_fallback_used,
        need_expand,
        candidates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::PathBuf;

    use crate::db::Db;

    const NOW: i64 = 1_800_000_000;

    fn ts_days_ago(days: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp(NOW - days * 86_400, 0)
            .unwrap()
            .to_rfc3339()
    }

    fn temp_db(tag: &str) -> (Db, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_recommend_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(id, name, relative_root, created_at) VALUES(1,'R','','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        (db, dir)
    }

    struct GameSpec<'a> {
        id: i64,
        tags: &'a [&'a str],
        play_count: i64,
        duration_secs: i64,
        last_played_at: Option<&'a str>,
        updated_at: &'a str,
        created_at: &'a str,
        notes_json: &'a str,
        collected: bool,
    }

    impl<'a> GameSpec<'a> {
        fn unplayed(id: i64, tags: &'a [&'a str]) -> Self {
            Self {
                id,
                tags,
                play_count: 0,
                duration_secs: 0,
                last_played_at: None,
                updated_at: "2026-01-01T00:00:00+00:00",
                created_at: "2026-01-01T00:00:00+00:00",
                notes_json: "[]",
                collected: false,
            }
        }
    }

    fn insert_game(db: &Db, g: &GameSpec) {
        db.with(|c| {
            c.execute(
                "INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at, user_notes_json)
                 VALUES(?1, 1, ?2, 'standard', ?2, 0, 'ok', ?3, ?4, ?5)",
                params![g.id, format!("G{}", g.id), g.created_at, g.updated_at, g.notes_json],
            )?;
            c.execute(
                "INSERT INTO game_metadata(game_id, tags_json, updated_at) VALUES(?1, ?2, ?3)",
                params![g.id, serde_json::to_string(g.tags).unwrap(), g.updated_at],
            )?;
            c.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at,
                    play_count, play_duration_secs, last_played_at)
                 VALUES(?1, ?2, 'v1', ?3, 'folder', 0, 'scan', 'ok', ?4, ?5, ?6, ?7, ?8)",
                params![
                    g.id,
                    format!("G{}/v1", g.id),
                    format!("G{}", g.id),
                    g.created_at,
                    g.updated_at,
                    g.play_count,
                    g.duration_secs,
                    g.last_played_at,
                ],
            )?;
            if g.collected {
                c.execute(
                    "INSERT OR IGNORE INTO collections(id, name, created_at, updated_at)
                     VALUES(1,'col','x','x')",
                    [],
                )?;
                c.execute(
                    "INSERT INTO collection_games(collection_id, game_id, added_at)
                     VALUES(1, ?1, 'x')",
                    params![g.id],
                )?;
            }
            Ok(())
        })
        .unwrap();
    }

    fn term_weight(profile: &UserProfile, term: &str) -> f64 {
        let idx = profile
            .vocab
            .iter()
            .position(|t| t == term)
            .unwrap_or_else(|| panic!("词表中没有 {term}: {:?}", profile.vocab));
        profile.user_vector[idx]
    }

    /// 常玩 / 收藏游戏的标签在 u 中权重显著高于未玩未收藏游戏的标签
    #[test]
    fn profile_weights_played_and_collected_tags_over_unplayed() {
        let (db, dir) = temp_db("weights");
        let recent = ts_days_ago(1);
        insert_game(
            &db,
            &GameSpec {
                id: 1,
                tags: &["RPG", "Story"],
                play_count: 5,
                duration_secs: 7200,
                last_played_at: Some(&recent),
                updated_at: &recent,
                created_at: &ts_days_ago(60),
                notes_json: "[]",
                collected: false,
            },
        );
        insert_game(&db, &GameSpec::unplayed(2, &["Match3"]));
        insert_game(
            &db,
            &GameSpec {
                id: 3,
                tags: &["Puzzle"],
                collected: true,
                ..GameSpec::unplayed(3, &["Puzzle"])
            },
        );

        let profile = db
            .with(|c| build_library_profile(c, NOW))
            .unwrap();
        assert!(term_weight(&profile, "tag:RPG") > 0.0, "常玩标签应进入 u");
        assert!(term_weight(&profile, "tag:Story") > 0.0);
        assert!(
            term_weight(&profile, "tag:Puzzle") > 0.0,
            "收藏显式信号应贡献画像"
        );
        assert_eq!(
            term_weight(&profile, "tag:Match3"),
            0.0,
            "未玩未收藏游戏的标签不得进入 u"
        );
        assert!(profile.similarity(1) > 0.0);
        assert_eq!(profile.similarity(2), 0.0);
        assert!(profile.similarity(3) > 0.0);
        let cos = cosine_sim(&profile.user_vector, &profile.user_vector);
        assert!((cos - 1.0).abs() < 1e-9, "自相似度应为 1: {cos}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 冷启动零交互：不报错、u 全零、余弦安全返回 0.0、不产生 NaN
    #[test]
    fn cold_start_profile_is_zero_and_cosine_safe() {
        let (db, dir) = temp_db("cold");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_game(&db, &GameSpec::unplayed(2, &["Story"]));

        let profile = db.with(|c| build_library_profile(c, NOW)).unwrap();
        assert!(profile.interaction_weights.is_empty());
        assert!(profile.user_vector.iter().all(|&x| x == 0.0));
        assert!(profile.user_vector.iter().all(|x| x.is_finite()));
        assert_eq!(profile.similarity(1), 0.0);
        assert_eq!(profile.similarity(2), 0.0);
        assert_eq!(profile.similarity(999), 0.0, "不存在的游戏安全返回 0");
        assert_eq!(
            cosine_sim(&profile.user_vector, &profile.user_vector),
            0.0
        );
        assert_eq!(cosine_sim(&[], &[]), 0.0);
        let _ = std::fs::remove_dir_all(&dir);

        // 完全空库也不报错
        let (empty, dir2) = temp_db("empty");
        let profile = empty.with(|c| build_library_profile(c, NOW)).unwrap();
        assert!(profile.vocab.is_empty());
        assert!(profile.user_vector.is_empty());
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// 时间衰减：同样游玩统计下，久远历史行为在 u 中的权重被压低
    #[test]
    fn time_decay_downweights_stale_history() {
        let (db, dir) = temp_db("decay");
        let recent = ts_days_ago(1);
        let stale = ts_days_ago(120);
        insert_game(
            &db,
            &GameSpec {
                id: 1,
                tags: &["RPG"],
                play_count: 2,
                duration_secs: 600,
                last_played_at: Some(&recent),
                updated_at: &recent,
                created_at: &stale,
                notes_json: "[]",
                collected: false,
            },
        );
        insert_game(
            &db,
            &GameSpec {
                id: 2,
                tags: &["SLG"],
                play_count: 2,
                duration_secs: 600,
                last_played_at: Some(&stale),
                updated_at: &stale,
                created_at: &stale,
                notes_json: "[]",
                collected: false,
            },
        );

        let profile = db.with(|c| build_library_profile(c, NOW)).unwrap();
        let w_recent = profile.interaction_weights[&1];
        let w_stale = profile.interaction_weights[&2];
        assert!(w_recent > 0.0 && w_stale > 0.0);
        assert!(
            w_stale < w_recent * 0.5,
            "120 天前的行为权重应显著低于 1 天前: recent={w_recent}, stale={w_stale}"
        );
        assert!(
            term_weight(&profile, "tag:RPG") > term_weight(&profile, "tag:SLG"),
            "近期偏好标签应高于久远偏好标签"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有历史统计但缺 last_played_at：回退 updated_at，再空则 created_at；从未玩过不进入 H
    #[test]
    fn legacy_history_falls_back_to_updated_and_created_at() {
        let (db, dir) = temp_db("legacy");
        let fresh_updated = ts_days_ago(1);
        let old_updated = ts_days_ago(120);
        insert_game(
            &db,
            &GameSpec {
                id: 1,
                tags: &["RPG"],
                play_count: 2,
                duration_secs: 300,
                last_played_at: None,
                updated_at: &fresh_updated,
                created_at: &ts_days_ago(300),
                notes_json: "[]",
                collected: false,
            },
        );
        insert_game(
            &db,
            &GameSpec {
                id: 2,
                tags: &["SLG"],
                play_count: 2,
                duration_secs: 300,
                last_played_at: None,
                updated_at: &old_updated,
                created_at: &ts_days_ago(300),
                notes_json: "[]",
                collected: false,
            },
        );
        // 从未玩过、无显式信号：不进入交互集合
        insert_game(&db, &GameSpec::unplayed(3, &["Puzzle"]));

        let profile = db.with(|c| build_library_profile(c, NOW)).unwrap();
        let w_updated = profile.interaction_weights[&1];
        let w_old = profile.interaction_weights[&2];
        assert!(w_updated > 0.0);
        assert!(
            w_old < w_updated * 0.5,
            "缺 last_played_at 时应回退 updated_at 计算衰减: updated={w_updated}, old={w_old}"
        );
        assert!(!profile.interaction_weights.contains_key(&3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 随笔（user_notes_json 非空数组）作为显式信号贡献 r_i；从未玩过也能进入 H
    #[test]
    fn notes_signal_contributes_without_play_stats() {
        let (db, dir) = temp_db("notes");
        insert_game(
            &db,
            &GameSpec {
                id: 1,
                tags: &["RPG"],
                notes_json: r#"[{"text":"玩过"}]"#,
                ..GameSpec::unplayed(1, &["RPG"])
            },
        );
        let profile = db.with(|c| build_library_profile(c, NOW)).unwrap();
        assert!(profile.interaction_weights.contains_key(&1));
        assert!(term_weight(&profile, "tag:RPG") > 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -----------------------------------------------------------------------
    // Phase 2 测试：0-1 背包 / 保护期分层 / 在线学习 / 后悔信号
    // -----------------------------------------------------------------------

    const GIB: i64 = 1024 * 1024 * 1024;

    fn version_id_of(db: &Db, game_id: i64) -> i64 {
        db.with(|c| {
            Ok(c.query_row(
                "SELECT id FROM game_versions WHERE game_id=?1",
                params![game_id],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    }

    fn insert_cache_entry(
        db: &Db,
        game_id: i64,
        version_id: i64,
        size_bytes: i64,
        cache_created_at: &str,
    ) {
        db.with(|c| {
            c.execute(
                "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no,
                    dest_rel, size_bytes, file_count, status, created_at)
                 VALUES(1, ?1, ?2, 'R01', ?3, ?4, 1, 'ok', ?5)",
                params![
                    game_id,
                    version_id,
                    format!("R01/G{game_id}/v{version_id}"),
                    size_bytes,
                    cache_created_at,
                ],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn plan_for(
        db: &Db,
        need_bytes: i64,
        busy: &dyn Fn(i64) -> Option<String>,
    ) -> EvictionPlanResult {
        db.with(|c| {
            build_eviction_plan(
                c,
                &EvictionPlanInput {
                    target_game_name: "新作",
                    target_version_label: "v1",
                    need_bytes,
                    avail_bytes: 0,
                    cache_cap_bytes: 50 * GIB,
                    disk_free_bytes: 100 * GIB,
                    now_ts: NOW,
                    busy_reason: busy,
                },
            )
        })
        .unwrap()
    }

    /// 0-1 背包：缺口 10 GB 时选 6.8 + 3.5 组合，而不是 15.0 单项（贪心会选中 15.0）
    #[test]
    fn cover_knapsack_prefers_combination_over_single_big_item() {
        let target = ceil_units(10 * GIB);
        let items = vec![
            (0usize, ceil_units((6.8 * GIB as f64) as i64), 0.30f64),
            (1usize, ceil_units((3.5 * GIB as f64) as i64), 0.10f64),
            (2usize, ceil_units(15 * GIB), 0.55f64),
        ];
        let (chosen, loss) = solve_cover_knapsack(&items, target).expect("应求得最优解");
        assert_eq!(chosen, vec![0, 1], "应选 6.8 + 3.5 组合而非 15.0");
        assert!((loss - 0.40).abs() < 1e-9, "最小价值损失应为 0.40: {loss}");

        // 同一场景按价值密度贪心：先 3.5（0.0286）再 15.0（0.0367）→ 过度淘汰 8.5 GB
        let (greedy, _) = greedy_cover(&items, target).expect("贪心应有解");
        assert!(
            greedy.contains(&2),
            "贪心应选中 15.0 大项（对照：{greedy:?}）"
        );
    }

    /// 保护期分层：默认不选中保护项，仅在不足时降级补选，全清仍不足置 need_expand
    #[test]
    fn protect_layer_avoided_then_fallback_then_expand() {
        let (db, dir) = temp_db("evict_protect");
        let recent = ts_days_ago(1);
        let stale = ts_days_ago(30);
        insert_game(
            &db,
            &GameSpec {
                id: 1,
                tags: &["RPG"],
                play_count: 2,
                duration_secs: 7200,
                last_played_at: Some(&recent),
                updated_at: &recent,
                created_at: &ts_days_ago(100),
                notes_json: "[]",
                collected: false,
            },
        );
        insert_game(
            &db,
            &GameSpec {
                id: 2,
                tags: &["SLG"],
                play_count: 1,
                duration_secs: 600,
                last_played_at: Some(&stale),
                updated_at: &stale,
                created_at: &ts_days_ago(100),
                notes_json: "[]",
                collected: false,
            },
        );
        let v1 = version_id_of(&db, 1);
        let v2 = version_id_of(&db, 2);
        insert_cache_entry(&db, 1, v1, 2 * GIB, &ts_days_ago(100));
        insert_cache_entry(&db, 2, v2, 3 * GIB, &ts_days_ago(100));
        let no_busy = |_: i64| -> Option<String> { None };

        // A：保护期外（v2 = 3GB）足够覆盖 2GB 缺口 → 只选 v2
        let p = plan_for(&db, 2 * GIB, &no_busy);
        assert_eq!(p.candidates.len(), 2, "应返回缓存池 100% 全集");
        assert!(!p.protect_fallback_used);
        assert!(!p.need_expand);
        let c1 = p.candidates.iter().find(|c| c.version_id == v1).unwrap();
        let c2 = p.candidates.iter().find(|c| c.version_id == v2).unwrap();
        assert!(c1.in_protect_period, "1 天前玩过应属保护期");
        assert!(!c2.in_protect_period);
        assert!(!c1.recommended, "保护项默认不选中");
        assert!(c2.recommended);
        assert!(
            c1.reasons.iter().any(|r| r.tone == "keep"),
            "保护期应带 keep 胶囊: {:?}",
            c1.reasons
        );
        assert!(c1.reasons.len() >= 2 && c1.reasons.len() <= 3);
        let expected_recency = (-EVICTION_DECAY_LAMBDA_REC * 1.0).exp();
        assert!(
            (c1.features[0] - expected_recency).abs() < 1e-6,
            "1 天前活跃度应为 e^-λ_rec: {}",
            c1.features[0]
        );

        // B：缺口 4GB > 保护期外 3GB → 全选 v2 并降级补选 v1
        let p = plan_for(&db, 4 * GIB, &no_busy);
        assert!(p.protect_fallback_used, "应触发保护期降级");
        assert!(!p.need_expand);
        assert!(p.candidates.iter().all(|c| c.recommended));

        // C：缺口 6GB > 全集 5GB → 全选可移出并置 need_expand
        let p = plan_for(&db, 6 * GIB, &no_busy);
        assert!(p.need_expand);
        assert_eq!(p.gap_bytes, 6 * GIB);
        assert!(p.candidates.iter().all(|c| c.recommended));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// busy 条目（运行中 / 活跃任务）保留在全集但永不被选中，理由为不可移出说明
    #[test]
    fn busy_candidates_listed_but_never_selected() {
        let (db, dir) = temp_db("evict_busy");
        let long_ago = ts_days_ago(200);
        for (id, tag) in [(1i64, "RPG"), (2, "SLG")] {
            insert_game(
                &db,
                &GameSpec {
                    id,
                    tags: &[tag],
                    play_count: 0,
                    duration_secs: 0,
                    last_played_at: None,
                    updated_at: &long_ago,
                    created_at: &long_ago,
                    notes_json: "[]",
                    collected: false,
                },
            );
        }
        let v1 = version_id_of(&db, 1);
        let v2 = version_id_of(&db, 2);
        insert_cache_entry(&db, 1, v1, GIB, &long_ago);
        insert_cache_entry(&db, 2, v2, GIB, &long_ago);
        let busy = |vid: i64| -> Option<String> {
            if vid == v2 {
                Some("运行中".to_string())
            } else {
                None
            }
        };
        // 缺口 2GB，但仅 v1 可移出（1GB）→ need_expand，且 busy 项绝不被选中
        let p = plan_for(&db, 2 * GIB, &busy);
        assert!(p.need_expand);
        let c1 = p.candidates.iter().find(|c| c.version_id == v1).unwrap();
        let c2 = p.candidates.iter().find(|c| c.version_id == v2).unwrap();
        assert!(c1.recommended);
        assert!(!c2.recommended);
        assert_eq!(c2.busy_reason.as_deref(), Some("运行中"));
        assert_eq!(c2.reasons.len(), 1);
        assert!(c2.reasons[0].label.contains("不可移出"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pairwise 反馈：unpicked 为 i、picked 为 j，更新权重并写入正确事件
    #[test]
    fn pairwise_feedback_updates_weights_and_events() {
        let (db, dir) = temp_db("evict_feedback");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_game(&db, &GameSpec::unplayed(2, &["SLG"]));
        let v1 = version_id_of(&db, 1);
        let v2 = version_id_of(&db, 2);
        let payload = EvictionFeedbackPayload {
            recommended_ids: vec![v1],
            selected_ids: vec![v2],
            candidate_features: vec![
                (v1, vec![0.9, 0.1, 0.1, 0.1, 0.1]),
                (v2, vec![0.1, 0.9, 0.1, 0.1, 0.1]),
            ],
        };
        let w = db
            .with(|c| submit_eviction_feedback(c, &payload, NOW))
            .unwrap();
        assert!(
            w[0] > EVICTION_PRIOR_WEIGHTS[0],
            "应上调「用户保留项」更突出的特征权重: {w:?}"
        );
        assert!(
            w[1] < EVICTION_PRIOR_WEIGHTS[1],
            "应下调「用户移出项」更突出的特征权重: {w:?}"
        );
        assert!((w.iter().sum::<f64>() - 1.0).abs() < 1e-9, "归一化后和为 1");
        // 已持久化
        let persisted = db.with(|c| load_eviction_weights(c)).unwrap();
        assert_eq!(w, persisted);
        // 事件：v1 = user_unpicked，v2 = user_picked
        let count = |action: &str, vid: i64| -> i64 {
            db.with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM eviction_events WHERE action=?1 AND version_id=?2",
                    params![action, vid],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(count("user_unpicked", v1), 1);
        assert_eq!(count("user_picked", v2), 1);
        assert_eq!(count("recommended_accepted", v1), 0);
        assert_eq!(count("recommended_accepted", v2), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// recommended_accepted 事件：推荐命中并确认移出时记 recommended_accepted
    #[test]
    fn accepted_recommendation_event_uses_recommended_accepted() {
        let (db, dir) = temp_db("evict_accept");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        let v1 = version_id_of(&db, 1);
        let payload = EvictionFeedbackPayload {
            recommended_ids: vec![v1],
            selected_ids: vec![v1],
            candidate_features: vec![(v1, vec![0.1, 0.1, 0.1, 0.1, 0.1])],
        };
        let _ = db
            .with(|c| submit_eviction_feedback(c, &payload, NOW))
            .unwrap();
        let n: i64 = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM eviction_events WHERE action='recommended_accepted' AND version_id=?1",
                    params![v1],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn insert_eviction_event_row(
        db: &Db,
        version_id: i64,
        game_id: i64,
        action: &str,
        features_json: &str,
        created_at: &str,
    ) {
        db.with(|c| {
            c.execute(
                "INSERT INTO eviction_events(version_id, game_id, action, features_json, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![version_id, game_id, action, features_json, created_at],
            )?;
            Ok(())
        })
        .unwrap();
    }

    /// 后悔信号：14 天内回搬按移出记录特征拉高权重并记 re_cached（同记录只触发一次）
    #[test]
    fn regret_signal_updates_weights_once_within_window() {
        let (db, dir) = temp_db("evict_regret");
        for id in 1..=3 {
            insert_game(&db, &GameSpec::unplayed(id, &["RPG"]));
        }
        let v1 = version_id_of(&db, 1);
        let v2 = version_id_of(&db, 2);
        let v3 = version_id_of(&db, 3);
        let features = "[0.5,0.5,0.1,0.1,0.1]";
        // v1：2 天前 recommended_accepted（在 14 天窗口内）
        insert_eviction_event_row(
            &db,
            v1,
            1,
            "recommended_accepted",
            features,
            &ts_days_ago(2),
        );
        // v2：15 天前已超过窗口 → 不触发
        insert_eviction_event_row(&db, v2, 2, "user_picked", features, &ts_days_ago(15));
        // v3：user_unpicked 不是移出记录 → 不触发
        insert_eviction_event_row(&db, v3, 3, "user_unpicked", features, &ts_days_ago(1));

        db.with(|c| on_version_recached_conn(c, v1, NOW)).unwrap();
        let w1 = db.with(|c| load_eviction_weights(c)).unwrap();
        assert!(
            w1[0] > EVICTION_PRIOR_WEIGHTS[0] && w1[2] < EVICTION_PRIOR_WEIGHTS[2],
            "应按特征拉高近期活跃 / 投入权重: {w1:?}"
        );
        assert!((w1.iter().sum::<f64>() - 1.0).abs() < 1e-9);
        let re_cached = |vid: i64| -> i64 {
            db.with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM eviction_events WHERE action='re_cached' AND version_id=?1",
                    params![vid],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(re_cached(v1), 1);

        // 同一移出记录再次触发：幂等（不重复惩罚）
        db.with(|c| on_version_recached_conn(c, v1, NOW + 60)).unwrap();
        let w2 = db.with(|c| load_eviction_weights(c)).unwrap();
        assert_eq!(w1, w2, "同一移出记录只应触发一次后悔惩罚");
        assert_eq!(re_cached(v1), 1);

        // 窗口外（v2）与 user_unpicked（v3）：不产生 re_cached，也不改权重
        db.with(|c| on_version_recached_conn(c, v2, NOW)).unwrap();
        db.with(|c| on_version_recached_conn(c, v3, NOW)).unwrap();
        let w3 = db.with(|c| load_eviction_weights(c)).unwrap();
        assert_eq!(w2, w3);
        assert_eq!(re_cached(v2), 0);
        assert_eq!(re_cached(v3), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
