//! v0.9.0 Phase 1：统一用户兴趣画像引擎（全库 TF-IDF + 时间衰减）。
//!
//! 依据 `DSPlans/plans/0.9.0/v0.9.0-implementation-plan.md` Phase 1 与
//! `YeonPlans/版本规划/0.9.0/0.9.0智能推荐与缓存淘汰算法设计_gemini.md` 第二章。
//! Phase 2 / 3 的淘汰推荐与抽卡推荐引擎将在此基础上扩展。

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::models::{
    DrawRecommendRequest, DrawRecommendResult, EvictionCandidate, EvictionFeedbackPayload,
    EvictionPlanResult, EvictionReasonChip, RecommendCardItem, RecommendFilter, RecommendPoolCount,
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
/// 抽卡推荐：即时 / 沉浸模型在 `algo_weights` 里的 key
pub const RECOMMEND_MODEL_INSTANT: &str = "rec_instant";
pub const RECOMMEND_MODEL_IMMERSIVE: &str = "rec_immersive";
/// 抽卡推荐：搬运代价 Cost 归一化参考体积（30 GiB）
pub const RECOMMEND_COST_REF_BYTES: i64 = 30 * 1024 * 1024 * 1024;
/// 抽卡推荐：MMR 相似度惩罚 —— 同社团 / 同系列
pub const RECOMMEND_MMR_SAME_MAKER: f64 = 0.30;
pub const RECOMMEND_MMR_SAME_SERIES: f64 = 0.20;
/// 抽卡推荐：高口碑理由胶囊阈值（原始 0~5 评分）
pub const RECOMMEND_HIGH_RATING: f64 = 4.5;
/// 抽卡推荐：契合标签理由胶囊阈值（画像相似度）
pub const RECOMMEND_SIM_CHIP_THRESHOLD: f64 = 0.50;
/// 抽卡推荐：`dismissed` 温和负向微调学习率
pub const RECOMMEND_FEEDBACK_ETA: f64 = 0.02;
/// 抽卡推荐：理由胶囊「近期复访」窗口（天）
pub const RECOMMEND_REVISIT_DAYS: i64 = 7;
/// 与主页筛选一致的「未配置语言」哨兵
pub const RECOMMEND_UNCONFIGURED_LANGUAGE: &str = "__UNCONFIGURED__";
/// `settings` 里的累计抽卡次数键（U C B 的 N_draw）
const RECOMMEND_DRAW_COUNT_KEY: &str = "recommend_draw_count";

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

/// 读取指定模型的 5 维权重；缺失或非法时回退默认值。
fn load_model_weights(
    conn: &Connection,
    model_key: &str,
    default: [f64; 5],
) -> AppResult<[f64; 5]> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT weights_json FROM algo_weights WHERE model_key=?1",
            params![model_key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .as_deref()
        .and_then(parse_weights)
        .unwrap_or(default))
}

/// 读取 `eviction` 保留价值权重；缺失或非法时回退先验。
pub fn load_eviction_weights(conn: &Connection) -> AppResult<[f64; 5]> {
    load_model_weights(conn, "eviction", EVICTION_PRIOR_WEIGHTS)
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

fn save_model_weights(
    conn: &Connection,
    model_key: &str,
    w: &[f64; 5],
    now_ts: i64,
) -> AppResult<()> {
    let json = serde_json::to_string(w).unwrap_or_else(|_| "[]".to_string());
    conn.execute(
        "INSERT OR REPLACE INTO algo_weights(model_key, weights_json, updated_at)
         VALUES(?1, ?2, ?3)",
        params![model_key, json, rfc3339_from_ts(now_ts)],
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
    save_model_weights(&tx, "eviction", &weights, now_ts)?;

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
    save_model_weights(&tx, "eviction", &weights, now_ts)?;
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

// ---------------------------------------------------------------------------
// v0.9.0 Phase 3：多场景抽卡推荐（即时 / 沉浸 + 贝叶斯先验 + UCB + MMR + 冷却 + 6 维筛选）
// ---------------------------------------------------------------------------

/// 抽卡引擎选项（正式命令走默认值；单测与离线基准可固定 seed、关闭 MMR 做消融）
#[derive(Debug, Clone, Copy)]
pub struct DrawOptions {
    pub seed: Option<u64>,
    pub enable_mmr: bool,
}

impl Default for DrawOptions {
    fn default() -> Self {
        Self {
            seed: None,
            enable_mmr: true,
        }
    }
}

/// XorShift64 轻量 PRNG（标准库手写，不改 Cargo 依赖）
struct RecommendRng {
    state: u64,
}

impl RecommendRng {
    /// SplitMix64 搅拌种子，避免低熵时间种子产生相似序列
    fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self {
            state: if z == 0 { 0x9E37_79B9_7F4A_7C15 } else { z },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// [0, 1)
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// [0, 0.14] 随机扰动
    fn noise(&mut self) -> f64 {
        self.unit() * RECOMMEND_NOISE_MAX
    }
}

/// 正式调用种子：时间纳秒 + 原子计数
fn production_seed() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn normalize_recommend_mode(mode: &str) -> AppResult<&'static str> {
    match mode {
        "instant" => Ok("instant"),
        "immersive" => Ok("immersive"),
        other => Err(AppError::InvalidInput(format!(
            "未知推荐模式：{other}（应为 instant / immersive）"
        ))),
    }
}

fn recommend_model_key(mode: &str) -> &'static str {
    match mode {
        "immersive" => RECOMMEND_MODEL_IMMERSIVE,
        _ => RECOMMEND_MODEL_INSTANT,
    }
}

/// 读取抽卡模式对应的在线权重；缺失时回退拍板默认 β
pub fn load_recommend_weights(conn: &Connection, mode: &str) -> AppResult<[f64; 5]> {
    let (key, default) = match mode {
        "immersive" => (RECOMMEND_MODEL_IMMERSIVE, RECOMMEND_BETA_IMMERSIVE),
        _ => (RECOMMEND_MODEL_INSTANT, RECOMMEND_BETA_INSTANT),
    };
    load_model_weights(conn, key, default)
}

/// 全库有效游戏（推荐卡片数据源，内部结构）
#[derive(Debug, Clone)]
struct RecommendGame {
    game_id: i64,
    display_name: String,
    cover_path: Option<String>,
    maker_name: Option<String>,
    maker_id: Option<String>,
    series_name: Option<String>,
    work_type: Option<String>,
    age_category: Option<String>,
    release_year: Option<i32>,
    languages: Vec<String>,
    tags: Vec<String>,
    rating: Option<f64>,
    user_rating: Option<f64>,
    storage_kind: &'static str,
    repo_id: i64,
    repo_name: String,
    size_bytes: i64,
    selected_version_id: Option<i64>,
    total_play_count: i64,
    total_duration_secs: i64,
    last_played_ts: Option<i64>,
}

impl RecommendGame {
    fn effective_rating(&self) -> Option<f64> {
        self.user_rating.or(self.rating)
    }

    fn is_user_rating(&self) -> bool {
        self.user_rating.is_some()
    }
}

fn normalize_work_type(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    let catalog = crate::catalog::catalog();
    if catalog.is_work_type_name(value) {
        return Some(value.to_string());
    }
    if let Some(wt) = catalog.work_type_by_code(value) {
        return Some(wt.name.clone());
    }
    Some("其他/未分类".to_string())
}

fn normalize_age(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    if crate::catalog::catalog().is_age_category(value) {
        Some(value.to_string())
    } else {
        Some("其他/未分类".to_string())
    }
}

fn load_recommend_library(conn: &Connection) -> AppResult<Vec<RecommendGame>> {
    let mut cached_versions: HashSet<i64> = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT version_id FROM cache_entries WHERE status='ok'")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        for row in rows {
            cached_versions.insert(row?);
        }
    }

    struct VerAgg {
        folder_versions: Vec<(i64, i64)>,
        languages: Vec<String>,
        total_play_count: i64,
        total_duration_secs: i64,
        last_played_ts: Option<i64>,
        cached_any: bool,
    }
    let mut aggs: HashMap<i64, VerAgg> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, game_id, game_type, size_bytes, languages_json, play_count,
                    play_duration_secs, last_played_at, updated_at, created_at
             FROM game_versions WHERE status = 'ok' ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        for row in rows {
            let (
                vid,
                gid,
                game_type,
                size_bytes,
                languages_json,
                play_count,
                duration,
                last_played_at,
                updated_at,
                created_at,
            ) = row?;
            let agg = aggs.entry(gid).or_insert_with(|| VerAgg {
                folder_versions: Vec::new(),
                languages: Vec::new(),
                total_play_count: 0,
                total_duration_secs: 0,
                last_played_ts: None,
                cached_any: false,
            });
            if game_type == "folder" {
                agg.folder_versions.push((vid, size_bytes.max(0)));
            }
            agg.total_play_count += play_count.max(0);
            agg.total_duration_secs += duration.max(0);
            let has_stats = play_count > 0 || duration > 0;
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
                agg.last_played_ts =
                    Some(agg.last_played_ts.map_or(ts, |cur| cur.max(ts)));
            }
            for lang in parse_tags(&languages_json) {
                if !agg.languages.contains(&lang) {
                    agg.languages.push(lang);
                }
            }
            if cached_versions.contains(&vid) {
                agg.cached_any = true;
            }
        }
    }

    let mut library: Vec<RecommendGame> = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT g.id, g.display_name, g.cover_path, g.selected_version_id,
                g.repository_id, r.name, r.storage_type,
                gm.maker_name, gm.maker_id, gm.series_name, gm.work_type, gm.age_category,
                gm.release_date, gm.rating, g.user_rating, gm.tags_json, gm.cover_local
         FROM games g
         JOIN repositories r ON r.id = g.repository_id
         LEFT JOIN game_metadata gm ON gm.game_id = g.id
         WHERE g.status = 'ok'
         ORDER BY g.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, Option<String>>(11)?,
            r.get::<_, Option<String>>(12)?,
            r.get::<_, Option<f64>>(13)?,
            r.get::<_, Option<f64>>(14)?,
            r.get::<_, Option<String>>(15)?,
            r.get::<_, Option<String>>(16)?,
        ))
    })?;
    for row in rows {
        let (
            gid,
            display_name,
            cover_path,
            selected_version_id,
            repo_id,
            repo_name,
            storage_type,
            maker_name,
            maker_id,
            series_name,
            work_type,
            age_category,
            release_date,
            rating,
            user_rating,
            tags_json,
            meta_cover_local,
        ) = row?;
        let Some(agg) = aggs.get(&gid) else {
            continue;
        };
        // 没有任何可启动的文件夹版本（如全压缩包）→ 不可推荐
        if agg.folder_versions.is_empty() {
            continue;
        }
        let selected = selected_version_id
            .filter(|id| agg.folder_versions.iter().any(|(vid, _)| vid == id))
            .or_else(|| agg.folder_versions.first().map(|(vid, _)| *vid));
        let Some(selected) = selected else {
            continue;
        };
        let size_bytes = agg
            .folder_versions
            .iter()
            .find(|(vid, _)| *vid == selected)
            .map(|(_, size)| *size)
            .unwrap_or(0);
        let storage_kind = if storage_type == "ssd" {
            "ssd_local"
        } else if agg.cached_any {
            "hdd_cached"
        } else {
            "hdd_cold"
        };
        let tags = tags_json.as_deref().map(parse_tags).unwrap_or_default();
        library.push(RecommendGame {
            game_id: gid,
            display_name,
            cover_path: meta_cover_local
                .filter(|s| !s.trim().is_empty())
                .or(cover_path),
            maker_name,
            maker_id: maker_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            series_name: series_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            work_type: normalize_work_type(work_type.as_deref()),
            age_category: normalize_age(age_category.as_deref()),
            release_year: crate::commands::parse_release_year(release_date.as_deref()),
            languages: agg.languages.clone(),
            tags,
            rating,
            user_rating,
            storage_kind,
            repo_id,
            repo_name,
            size_bytes,
            selected_version_id: Some(selected),
            total_play_count: agg.total_play_count,
            total_duration_secs: agg.total_duration_secs,
            last_played_ts: agg.last_played_ts,
        });
    }
    Ok(library)
}

fn matches_recommend_filter(g: &RecommendGame, f: &RecommendFilter) -> bool {
    // 作品类型：+ 组内 OR，- 排除
    if !f.include_work_types.is_empty() {
        match g.work_type.as_deref() {
            Some(wt) if f.include_work_types.iter().any(|x| x == wt) => {}
            _ => return false,
        }
    }
    if let Some(wt) = g.work_type.as_deref() {
        if f.exclude_work_types.iter().any(|x| x == wt) {
            return false;
        }
    }
    // 年份：+ 组内 OR（字符串），- 排除
    if let Some(year) = g.release_year {
        let year_key = year.to_string();
        if !f.include_years.is_empty() && !f.include_years.iter().any(|x| x == &year_key) {
            return false;
        }
        if f.exclude_years.iter().any(|x| x == &year_key) {
            return false;
        }
    } else if !f.include_years.is_empty() {
        return false;
    }
    // 年龄标签：+ 组内 OR
    if !f.ages.is_empty() {
        match g.age_category.as_deref() {
            Some(age) if f.ages.iter().any(|x| x == age) => {}
            _ => return false,
        }
    }
    // 标签：+ 组内 AND，- 命中即排除
    for tag in &f.include_tags {
        if !g.tags.iter().any(|t| t == tag) {
            return false;
        }
    }
    for tag in &f.exclude_tags {
        if g.tags.iter().any(|t| t == tag) {
            return false;
        }
    }
    // 版本语言：+ 组内 OR（含「未配置语言」哨兵），- 命中即排除
    let lang_match = |token: &str| -> bool {
        if token == RECOMMEND_UNCONFIGURED_LANGUAGE {
            g.languages.is_empty()
        } else {
            g.languages.iter().any(|l| l == token)
        }
    };
    if !f.include_languages.is_empty()
        && !f.include_languages.iter().any(|token| lang_match(token))
    {
        return false;
    }
    if f.exclude_languages.iter().any(|token| lang_match(token)) {
        return false;
    }
    // 仓库：+ 组内 OR，- 命中即排除
    let repo_match = |key: &str| -> bool {
        match key {
            "local" => g.storage_kind == "ssd_local",
            "cache" => g.storage_kind == "hdd_cached",
            _ => key
                .strip_prefix("repo:")
                .and_then(|id| id.trim().parse::<i64>().ok())
                .is_some_and(|rid| rid == g.repo_id),
        }
    };
    if !f.include_repos.is_empty() && !f.include_repos.iter().any(|key| repo_match(key)) {
        return false;
    }
    if f.exclude_repos.iter().any(|key| repo_match(key)) {
        return false;
    }
    true
}

struct RecommendPool {
    library: Vec<RecommendGame>,
    pool_indices: Vec<usize>,
    library_total: usize,
    cooldown_count: usize,
}

fn load_recommend_feedback_stats(
    conn: &Connection,
    now_ts: i64,
) -> AppResult<(HashMap<i64, i64>, HashSet<i64>)> {
    let mut shown: HashMap<i64, i64> = HashMap::new();
    let mut cooldown: HashSet<i64> = HashSet::new();
    let mut stmt = conn.prepare("SELECT game_id, action, cooldown_until FROM recommend_feedback")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (game_id, action, cooldown_until) = row?;
        if action == "shown" {
            *shown.entry(game_id).or_insert(0) += 1;
        }
        if let Some(until) = cooldown_until.as_deref().and_then(parse_ts) {
            if until > now_ts {
                cooldown.insert(game_id);
            }
        }
    }
    Ok((shown, cooldown))
}

fn build_recommend_pool(
    conn: &Connection,
    filter: &RecommendFilter,
    now_ts: i64,
) -> AppResult<RecommendPool> {
    let library = load_recommend_library(conn)?;
    let (_, cooldown_games) = load_recommend_feedback_stats(conn, now_ts)?;
    let library_total = library.len();
    let mut pool_indices = Vec::new();
    let mut cooldown_count = 0usize;
    for (i, game) in library.iter().enumerate() {
        if !matches_recommend_filter(game, filter) {
            continue;
        }
        if cooldown_games.contains(&game.game_id) {
            cooldown_count += 1;
            continue;
        }
        pool_indices.push(i);
    }
    Ok(RecommendPool {
        library,
        pool_indices,
        library_total,
        cooldown_count,
    })
}

/// 候选池计数：只做过滤与冷却统计，不写 shown 曝光
pub fn count_recommend_pool(
    conn: &Connection,
    filter: &RecommendFilter,
    now_ts: i64,
) -> AppResult<RecommendPoolCount> {
    let pool = build_recommend_pool(conn, filter, now_ts)?;
    Ok(RecommendPoolCount {
        pool_total: pool.pool_indices.len(),
        library_total: pool.library_total,
        cooldown_count: pool.cooldown_count,
    })
}

fn load_draw_count(conn: &Connection) -> AppResult<i64> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM settings WHERE key=?1",
            params![RECOMMEND_DRAW_COUNT_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0))
}

fn save_draw_count(conn: &Connection, value: i64) -> AppResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
        params![RECOMMEND_DRAW_COUNT_KEY, value.to_string()],
    )?;
    Ok(())
}

fn rating_normalized(rating: Option<f64>) -> Option<f64> {
    rating.map(|r| (r / 5.0).clamp(0.0, 1.0))
}

fn library_rating_mean(library: &[RecommendGame]) -> f64 {
    let mut sum = 0.0;
    let mut n = 0usize;
    for g in library {
        if let Some(r) = rating_normalized(g.effective_rating()) {
            sum += r;
            n += 1;
        }
    }
    if n > 0 {
        sum / n as f64
    } else {
        RECOMMEND_RATING_FALLBACK
    }
}

/// 贝叶斯平滑评分先验：`(v_j·R_j + m0·R̄) / (v_j + m0)`。
/// 表内不存评分样本数，取 v_j = 有评分 ? 1 : 0；评分缺失 / 全库无分回退到均值（再回退 0.5）。
fn bayesian_q_hat(rating: Option<f64>, rating_mean: f64) -> f64 {
    let v = if rating.is_some() { 1.0 } else { 0.0 };
    let r = rating_normalized(rating).unwrap_or(rating_mean);
    (v * r + RECOMMEND_BAYES_M0 * rating_mean) / (v + RECOMMEND_BAYES_M0)
}

fn recommend_ready(g: &RecommendGame) -> f64 {
    match g.storage_kind {
        "ssd_local" | "hdd_cached" => 1.0,
        _ => 0.0,
    }
}

/// 未缓存 HDD 的搬运代价：`ln(1 + size) / ln(1 + 30 GiB)`；SSD / 已缓存为 0
fn recommend_cost(g: &RecommendGame) -> f64 {
    if recommend_ready(g) > 0.0 {
        return 0.0;
    }
    let size = g.size_bytes.max(0) as f64;
    let ref_size = RECOMMEND_COST_REF_BYTES as f64;
    (1.0 + size).ln() / (1.0 + ref_size).ln()
}

/// UCB 未玩探索奖励（N_draw = 累计抽卡次数，n_shown = 该游戏累计曝光次数）
fn recommend_explore(total_play_count: i64, n_shown: i64, n_draw: i64) -> f64 {
    if total_play_count != 0 {
        return 0.0;
    }
    let num = (n_draw.max(0) as f64 + 2.0).ln();
    let den = n_shown.max(0) as f64 + 1.0;
    (num / den).max(0.0).sqrt()
}

/// 打分特征 `[Sim, Q_hat, Ready, -Cost, Explore]`（与拍板 β 顺序一致）
fn recommend_feature_vector(
    g: &RecommendGame,
    profile: &UserProfile,
    rating_mean: f64,
    n_draw: i64,
    n_shown: i64,
) -> [f64; 5] {
    let sim = profile.similarity(g.game_id).clamp(0.0, 1.0);
    let q_hat = bayesian_q_hat(g.effective_rating(), rating_mean);
    let ready = recommend_ready(g);
    let cost = recommend_cost(g);
    let explore = recommend_explore(g.total_play_count, n_shown, n_draw);
    [sim, q_hat, ready, -cost, explore]
}

fn build_recommend_reasons(
    g: &RecommendGame,
    mode: &str,
    features: &[f64; 5],
    profile_ready: bool,
    now_ts: i64,
) -> Vec<EvictionReasonChip> {
    let mut chips: Vec<EvictionReasonChip> = Vec::new();
    let (label, tone) = match g.storage_kind {
        "ssd_local" => ("本机即玩 · 零搬运".to_string(), "pos"),
        "hdd_cached" => ("已在缓存池 · 即玩".to_string(), "pos"),
        _ => (
            format!("需从 HDD 搬运 · 约 {}", format_size(g.size_bytes)),
            "neg",
        ),
    };
    chips.push(EvictionReasonChip {
        label,
        tone: tone.to_string(),
    });

    if profile_ready && features[0] >= RECOMMEND_SIM_CHIP_THRESHOLD {
        chips.push(EvictionReasonChip {
            label: "契合常玩标签".to_string(),
            tone: "pos".to_string(),
        });
    }
    if mode == "immersive" {
        if let Some(rating) = g.effective_rating() {
            if rating >= RECOMMEND_HIGH_RATING {
                let label = if g.is_user_rating() {
                    format!("个人高分 {rating:.1}")
                } else {
                    format!("高口碑先验 {rating:.1}")
                };
                chips.push(EvictionReasonChip {
                    label,
                    tone: "pos".to_string(),
                });
            }
        }
    }
    if g.total_play_count == 0 {
        chips.push(EvictionReasonChip {
            label: "吃灰未玩探索".to_string(),
            tone: "pos".to_string(),
        });
    } else if g
        .last_played_ts
        .is_some_and(|ts| now_ts - ts <= RECOMMEND_REVISIT_DAYS * 86_400)
    {
        chips.push(EvictionReasonChip {
            label: "近期复访偏好".to_string(),
            tone: "pos".to_string(),
        });
    } else if g.total_duration_secs >= 3600 {
        chips.push(EvictionReasonChip {
            label: format!("累计游玩 {:.1} 小时", g.total_duration_secs as f64 / 3600.0),
            tone: "pos".to_string(),
        });
    } else {
        chips.push(EvictionReasonChip {
            label: "曾游玩过".to_string(),
            tone: "pos".to_string(),
        });
    }
    chips.truncate(3);
    chips
}

fn tag_cosine(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.iter().filter(|t| b.iter().any(|x| x == *t)).count() as f64;
    let denom = (a.len() as f64 * b.len() as f64).sqrt();
    if denom > 0.0 {
        (inter / denom).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// MMR 的条目相似度：标签余弦 + 同社团 / 同系列惩罚
fn item_similarity(a: &RecommendGame, b: &RecommendGame) -> f64 {
    let mut sim = tag_cosine(&a.tags, &b.tags);
    if a.maker_id.is_some() && a.maker_id == b.maker_id {
        sim += RECOMMEND_MMR_SAME_MAKER;
    }
    if a.series_name.is_some() && a.series_name == b.series_name {
        sim += RECOMMEND_MMR_SAME_SERIES;
    }
    sim.clamp(0.0, 1.0)
}

#[derive(Debug, Clone)]
struct ScoredGame {
    /// 在 `RecommendPool.library` 中的下标
    idx: usize,
    score: f64,
    features: [f64; 5],
}

fn compare_scored(a: &ScoredGame, b: &ScoredGame, library: &[RecommendGame]) -> std::cmp::Ordering {
    b.score
        .partial_cmp(&a.score)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| library[a.idx].game_id.cmp(&library[b.idx].game_id))
}

/// MMR 多样性重排：返回 `cands` 中被选中项的下标（按选择顺序）
fn mmr_select(
    cands: &[ScoredGame],
    library: &[RecommendGame],
    k: usize,
    enable_mmr: bool,
) -> Vec<usize> {
    let mut picked: Vec<usize> = Vec::new();
    let mut remaining: Vec<usize> = (0..cands.len()).collect();
    while picked.len() < k && !remaining.is_empty() {
        let mut best_pos: Option<usize> = None;
        let mut best_val = f64::NEG_INFINITY;
        let mut best_score = f64::NEG_INFINITY;
        let mut best_gid = i64::MAX;
        for (pos, &ci) in remaining.iter().enumerate() {
            let c = &cands[ci];
            let val = if !enable_mmr || picked.is_empty() {
                c.score
            } else {
                let mut max_sim = 0.0f64;
                for &pi in &picked {
                    let p = &cands[pi];
                    let sim = item_similarity(&library[c.idx], &library[p.idx]);
                    if sim > max_sim {
                        max_sim = sim;
                    }
                }
                RECOMMEND_MMR_LAMBDA * c.score - (1.0 - RECOMMEND_MMR_LAMBDA) * max_sim
            };
            let gid = library[c.idx].game_id;
            let better = match best_pos {
                None => true,
                Some(_) => {
                    if val > best_val + 1e-9 {
                        true
                    } else if (val - best_val).abs() <= 1e-9 {
                        if c.score > best_score + 1e-9 {
                            true
                        } else {
                            (c.score - best_score).abs() <= 1e-9 && gid < best_gid
                        }
                    } else {
                        false
                    }
                }
            };
            if better {
                best_pos = Some(pos);
                best_val = val;
                best_score = c.score;
                best_gid = gid;
            }
        }
        match best_pos {
            Some(pos) => {
                let ci = remaining.remove(pos);
                picked.push(ci);
            }
            None => break,
        }
    }
    picked
}

/// 抽卡推荐：过滤 → 冷却剔除 → 模式打分（含随机噪声）→ 避开上一批 → Top-M → MMR → 记录 shown。
///
/// `options.seed = None` 时用时间纳秒 + 原子计数作为种子；`options.enable_mmr = false` 仅用于消融实验。
pub fn draw_recommendations(
    conn: &Connection,
    req: &DrawRecommendRequest,
    now_ts: i64,
    options: DrawOptions,
) -> AppResult<DrawRecommendResult> {
    let mode = normalize_recommend_mode(&req.mode)?;
    if req.count == 0 || req.count > 10 {
        return Err(AppError::InvalidInput("推荐数量需在 1~10 之间".into()));
    }
    let pool = build_recommend_pool(conn, &req.filter, now_ts)?;
    let pool_total = pool.pool_indices.len();
    let library_total = pool.library_total;
    let cooldown_count = pool.cooldown_count;

    let profile = build_library_profile(conn, now_ts)?;
    let profile_ready = !profile.interaction_weights.is_empty();
    let (shown_counts, _) = load_recommend_feedback_stats(conn, now_ts)?;
    let n_draw = load_draw_count(conn)?;
    let rating_mean = library_rating_mean(&pool.library);
    let weights = load_recommend_weights(conn, mode)?;
    let mut rng = RecommendRng::new(options.seed.unwrap_or_else(production_seed));

    let mut scored: Vec<ScoredGame> = Vec::with_capacity(pool_total);
    for &idx in &pool.pool_indices {
        let g = &pool.library[idx];
        let features = recommend_feature_vector(
            g,
            &profile,
            rating_mean,
            n_draw,
            shown_counts.get(&g.game_id).copied().unwrap_or(0),
        );
        let mut score = 0.0;
        for k in 0..5 {
            score += weights[k] * features[k];
        }
        score += rng.noise();
        scored.push(ScoredGame {
            idx,
            score,
            features,
        });
    }

    // 「换一批」优先避开上一批展示过的游戏：主池足够时完全不从排除池补
    let exclude: HashSet<i64> = req.exclude_game_ids.iter().copied().collect();
    let mut primary: Vec<ScoredGame> = Vec::new();
    let mut excluded: Vec<ScoredGame> = Vec::new();
    for s in scored {
        if exclude.contains(&pool.library[s.idx].game_id) {
            excluded.push(s);
        } else {
            primary.push(s);
        }
    }
    primary.sort_by(|a, b| compare_scored(a, b, &pool.library));
    excluded.sort_by(|a, b| compare_scored(a, b, &pool.library));
    let mut ranked = primary;
    if ranked.len() < req.count {
        ranked.extend(excluded);
    }
    ranked.truncate(RECOMMEND_MMR_TOP_M.max(req.count));

    let picked = mmr_select(&ranked, &pool.library, req.count, options.enable_mmr);
    let mut items: Vec<RecommendCardItem> = Vec::with_capacity(picked.len());
    for ci in picked {
        let c = &ranked[ci];
        let g = &pool.library[c.idx];
        items.push(RecommendCardItem {
            game_id: g.game_id,
            display_name: g.display_name.clone(),
            cover_path: g.cover_path.clone(),
            maker_name: g.maker_name.clone(),
            work_type: g.work_type.clone(),
            release_year: g.release_year,
            age_category: g.age_category.clone(),
            languages: g.languages.clone(),
            tags: g.tags.clone(),
            rating: g.effective_rating(),
            rating_is_user: g.is_user_rating(),
            storage_kind: g.storage_kind.to_string(),
            repo_name: g.repo_name.clone(),
            size_bytes: g.size_bytes,
            selected_version_id: g.selected_version_id,
            reasons: build_recommend_reasons(g, mode, &c.features, profile_ready, now_ts),
            score: c.score,
        });
    }

    // 曝光写入 + 累计抽卡计数（N_draw）
    let created_at = rfc3339_from_ts(now_ts);
    let tx = conn.unchecked_transaction()?;
    for item in &items {
        tx.execute(
            "INSERT INTO recommend_feedback(game_id, mode, action, cooldown_until, created_at)
             VALUES(?1, ?2, 'shown', NULL, ?3)",
            params![item.game_id, mode, created_at],
        )?;
    }
    save_draw_count(&tx, n_draw + 1)?;
    tx.commit()?;

    Ok(DrawRecommendResult {
        pool_total,
        library_total,
        cooldown_count,
        items,
    })
}

/// 记录抽卡反馈（shown / clicked / launched / dismissed）。
/// 仅 `dismissed` 写入 7 天冷却，并对对应模式的在线权重做一次温和负向微调。
pub fn record_recommend_feedback(
    conn: &Connection,
    game_id: i64,
    mode: &str,
    action: &str,
    now_ts: i64,
) -> AppResult<()> {
    let mode = normalize_recommend_mode(mode)?;
    if !matches!(action, "shown" | "clicked" | "launched" | "dismissed") {
        return Err(AppError::InvalidInput(format!(
            "未知推荐反馈动作：{action}"
        )));
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM games WHERE id=?1",
            params![game_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(AppError::GameNotFound(game_id));
    }

    let cooldown_until = if action == "dismissed" {
        // 温和负向微调：对「该游戏的打分特征方向」做一步梯度下降（clip [0.05,0.60] 后归一化）
        let library = load_recommend_library(conn)?;
        if let Some(g) = library.iter().find(|g| g.game_id == game_id) {
            let profile = build_library_profile(conn, now_ts)?;
            let (shown_counts, _) = load_recommend_feedback_stats(conn, now_ts)?;
            let n_draw = load_draw_count(conn)?;
            let rating_mean = library_rating_mean(&library);
            let features = recommend_feature_vector(
                g,
                &profile,
                rating_mean,
                n_draw,
                shown_counts.get(&game_id).copied().unwrap_or(0),
            );
            let mut weights = load_recommend_weights(conn, mode)?;
            for k in 0..5 {
                weights[k] -= RECOMMEND_FEEDBACK_ETA * features[k];
            }
            clip_normalize_weights(&mut weights);
            let tx = conn.unchecked_transaction()?;
            save_model_weights(&tx, recommend_model_key(mode), &weights, now_ts)?;
            tx.commit()?;
        }
        Some(rfc3339_from_ts(
            now_ts + RECOMMEND_COOLDOWN_DAYS * 86_400,
        ))
    } else {
        None
    };

    conn.execute(
        "INSERT INTO recommend_feedback(game_id, mode, action, cooldown_until, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5)",
        params![
            game_id,
            mode,
            action,
            cooldown_until,
            rfc3339_from_ts(now_ts)
        ],
    )?;
    Ok(())
}

/// 清空全部推荐冷却（把 `cooldown_until` 置空），返回被清除的记录数
pub fn clear_recommend_cooldown(conn: &Connection) -> AppResult<usize> {
    let n = conn.execute(
        "UPDATE recommend_feedback SET cooldown_until = NULL WHERE cooldown_until IS NOT NULL",
        [],
    )?;
    Ok(n)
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

    // -----------------------------------------------------------------------
    // Phase 3 测试：抽卡推荐（筛选 / 冷却 / 打分 / MMR / 复现）
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn update_game_meta(
        db: &Db,
        game_id: i64,
        work_type: Option<&str>,
        age: Option<&str>,
        release_date: Option<&str>,
        maker_id: Option<&str>,
        series_name: Option<&str>,
        rating: Option<f64>,
    ) {
        db.with(|c| {
            c.execute(
                "UPDATE game_metadata
                 SET work_type=?1, age_category=?2, release_date=?3, maker_id=?4,
                     series_name=?5, rating=?6
                 WHERE game_id=?7",
                params![work_type, age, release_date, maker_id, series_name, rating, game_id],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn set_version_languages(db: &Db, game_id: i64, langs: &[&str]) {
        let json = serde_json::to_string(langs).unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET languages_json=?1 WHERE game_id=?2",
                params![json, game_id],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn set_version_size(db: &Db, game_id: i64, size: i64) {
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET size_bytes=?1 WHERE game_id=?2",
                params![size, game_id],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn add_repo(db: &Db, id: i64, name: &str, storage: &str) {
        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(id, name, relative_root, created_at, storage_type)
                 VALUES(?1, ?2, 'x', 'x', ?3)",
                params![id, name, storage],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn count_filter(db: &Db, filter: &RecommendFilter) -> usize {
        db.with(|c| count_recommend_pool(c, filter, NOW))
            .unwrap()
            .pool_total
    }

    fn count_feedback_rows(db: &Db) -> i64 {
        db.with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM recommend_feedback", [], |r| r.get(0))?)
        })
        .unwrap()
    }

    fn rec_game_for_test(id: i64, maker: &str, tags: &[&str]) -> RecommendGame {
        RecommendGame {
            game_id: id,
            display_name: format!("G{id}"),
            cover_path: None,
            maker_name: None,
            maker_id: Some(maker.to_string()),
            series_name: None,
            work_type: None,
            age_category: None,
            release_year: None,
            languages: Vec::new(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
            rating: None,
            user_rating: None,
            storage_kind: "hdd_cached",
            repo_id: 1,
            repo_name: "R".to_string(),
            size_bytes: 1,
            selected_version_id: Some(id),
            total_play_count: 0,
            total_duration_secs: 0,
            last_played_ts: None,
        }
    }

    /// 6 维筛选语义与主页一致：标签 + AND / 语言 + OR / 仓库 + OR / - 排除 / 短码归一
    #[test]
    fn recommend_filter_semantics_match_homepage() {
        let (db, dir) = temp_db("rec_filter");
        add_repo(&db, 2, "SSDRepo", "ssd");
        insert_game(&db, &GameSpec::unplayed(1, &["T1", "T2"]));
        insert_game(&db, &GameSpec::unplayed(2, &["T1"]));
        insert_game(&db, &GameSpec::unplayed(3, &["T1", "T2"]));
        insert_game(&db, &GameSpec::unplayed(4, &["T3"]));
        insert_game(&db, &GameSpec::unplayed(5, &["T2"]));
        update_game_meta(&db, 1, Some("角色扮演"), Some("全年龄"), Some("2024-01-01"), None, None, None);
        update_game_meta(&db, 2, Some("ADV"), Some("R15"), Some("2023-05-01"), None, None, None);
        update_game_meta(&db, 3, Some("角色扮演"), Some("R18"), Some("2024-06-01"), None, None, None);
        update_game_meta(&db, 4, Some("模拟"), Some("全年龄"), Some("2022"), None, None, None);
        update_game_meta(&db, 5, Some("角色扮演"), Some("全年龄"), Some("2024"), None, None, None);
        set_version_languages(&db, 1, &["官中"]);
        set_version_languages(&db, 2, &["汉化"]);
        set_version_languages(&db, 3, &["汉化"]);
        set_version_languages(&db, 4, &[]);
        set_version_languages(&db, 5, &["官中", "汉化"]);
        db.with(|c| {
            c.execute("UPDATE games SET repository_id=2 WHERE id=3", [])?;
            Ok(())
        })
        .unwrap();
        insert_cache_entry(&db, 4, version_id_of(&db, 4), GIB, &ts_days_ago(1));
        insert_cache_entry(&db, 5, version_id_of(&db, 5), GIB, &ts_days_ago(1));

        let mut f = RecommendFilter::default();
        f.include_tags = vec!["T1".into(), "T2".into()];
        assert_eq!(count_filter(&db, &f), 2, "标签 + 为 AND（g1、g3）");

        let mut f = RecommendFilter::default();
        f.exclude_tags = vec!["T1".into()];
        assert_eq!(count_filter(&db, &f), 2, "标签 - 排除（g4、g5）");

        let mut f = RecommendFilter::default();
        f.include_languages = vec!["官中".into()];
        assert_eq!(count_filter(&db, &f), 2, "语言 + 组内 OR（g1、g5）");

        let mut f = RecommendFilter::default();
        f.include_languages = vec![RECOMMEND_UNCONFIGURED_LANGUAGE.into()];
        assert_eq!(count_filter(&db, &f), 1, "未配置语言哨兵匹配 g4");

        let mut f = RecommendFilter::default();
        f.include_languages = vec!["官中".into(), "汉化".into()];
        assert_eq!(count_filter(&db, &f), 4, "语言 + OR（g1、g2、g3、g5）");

        let mut f = RecommendFilter::default();
        f.exclude_languages = vec!["官中".into()];
        assert_eq!(count_filter(&db, &f), 3, "语言 - 排除（g2、g3、g4）");

        let mut f = RecommendFilter::default();
        f.include_repos = vec!["local".into(), "cache".into()];
        assert_eq!(count_filter(&db, &f), 3, "仓库 + OR：本机 SSD + 缓存池（g3、g4、g5）");

        let mut f = RecommendFilter::default();
        f.include_repos = vec!["repo:2".into()];
        assert_eq!(count_filter(&db, &f), 1, "repo:<id> 精确匹配（g3）");

        let mut f = RecommendFilter::default();
        f.exclude_repos = vec!["local".into()];
        assert_eq!(count_filter(&db, &f), 4, "仓库 - 排除本机 SSD（去掉 g3）");

        let mut f = RecommendFilter::default();
        f.include_work_types = vec!["角色扮演".into()];
        assert_eq!(count_filter(&db, &f), 3, "作品类型 +（g1、g3、g5）");

        let mut f = RecommendFilter::default();
        f.include_work_types = vec!["冒险".into()];
        assert_eq!(count_filter(&db, &f), 1, "作品类型短码 ADV 应归一为「冒险」再匹配 g2");

        let mut f = RecommendFilter::default();
        f.exclude_work_types = vec!["冒险".into()];
        assert_eq!(count_filter(&db, &f), 4, "作品类型 - 归一后排除 g2");

        let mut f = RecommendFilter::default();
        f.include_years = vec!["2024".into()];
        assert_eq!(count_filter(&db, &f), 3, "年份 +（g1、g3、g5）");

        let mut f = RecommendFilter::default();
        f.exclude_years = vec!["2023".into()];
        assert_eq!(count_filter(&db, &f), 4, "年份 - 排除 g2");

        let mut f = RecommendFilter::default();
        f.ages = vec!["全年龄".into()];
        assert_eq!(count_filter(&db, &f), 3, "年龄 OR（g1、g4、g5）");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 即时模式：同条件下 SSD / 已缓存（Cost=0）显著优于未缓存大作
    #[test]
    fn draw_prefers_ready_over_cold_big_game_in_instant_mode() {
        let (db, dir) = temp_db("rec_ready");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_game(&db, &GameSpec::unplayed(2, &["RPG"]));
        set_version_size(&db, 1, GIB);
        set_version_size(&db, 2, 20 * GIB);
        insert_cache_entry(&db, 1, version_id_of(&db, 1), GIB, &ts_days_ago(1));

        // 同条件（同标签 / 同评分 / 同游玩统计）下仅存储状态不同
        let (library, profile) = db
            .with(|c| {
                Ok((load_recommend_library(c)?, build_library_profile(c, NOW)?))
            })
            .unwrap();
        let mean = library_rating_mean(&library);
        let g1 = library.iter().find(|g| g.game_id == 1).unwrap();
        let g2 = library.iter().find(|g| g.game_id == 2).unwrap();
        let f1 = recommend_feature_vector(g1, &profile, mean, 0, 0);
        let f2 = recommend_feature_vector(g2, &profile, mean, 0, 0);
        let mut s1 = 0.0;
        let mut s2 = 0.0;
        for k in 0..5 {
            s1 += RECOMMEND_BETA_INSTANT[k] * f1[k];
            s2 += RECOMMEND_BETA_INSTANT[k] * f2[k];
        }
        assert_eq!(f1[2], 1.0, "已缓存 Ready=1");
        assert_eq!(f1[3], 0.0, "已缓存 Cost=0");
        assert_eq!(f2[2], 0.0, "未缓存 HDD Ready=0");
        assert!(f2[3] < 0.0, "未缓存 HDD Cost>0");
        assert!(
            s1 - s2 > RECOMMEND_NOISE_MAX,
            "即时模式下就绪小游戏应显著优于未缓存 20GB 大作: {s1} vs {s2}"
        );

        let req = DrawRecommendRequest {
            mode: "instant".into(),
            count: 1,
            filter: RecommendFilter::default(),
            exclude_game_ids: vec![],
        };
        let res = db
            .with(|c| {
                draw_recommendations(
                    c,
                    &req,
                    NOW,
                    DrawOptions {
                        seed: Some(42),
                        enable_mmr: true,
                    },
                )
            })
            .unwrap();
        assert_eq!(res.items.len(), 1);
        assert_eq!(res.items[0].game_id, 1, "应优先抽中已缓存即玩的游戏");
        assert_eq!(res.items[0].storage_kind, "hdd_cached");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// dismissed 写 7 天冷却且冷却中不再被抽出；clicked 不写冷却；清空与到期恢复
    #[test]
    fn dismissed_cooldown_blocks_reselection_then_clears_or_expires() {
        let (db, dir) = temp_db("rec_cooldown");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_game(&db, &GameSpec::unplayed(2, &["RPG"]));
        db.with(|c| record_recommend_feedback(c, 1, "instant", "dismissed", NOW))
            .unwrap();

        let cu: String = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT cooldown_until FROM recommend_feedback
                     WHERE game_id=1 AND action='dismissed'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let until = chrono::DateTime::parse_from_rfc3339(&cu).unwrap().timestamp();
        assert_eq!(until, NOW + RECOMMEND_COOLDOWN_DAYS * 86_400);

        let counts = db
            .with(|c| count_recommend_pool(c, &RecommendFilter::default(), NOW))
            .unwrap();
        assert_eq!((counts.pool_total, counts.library_total, counts.cooldown_count), (1, 2, 1));

        let req = DrawRecommendRequest {
            mode: "instant".into(),
            count: 1,
            filter: RecommendFilter::default(),
            exclude_game_ids: vec![],
        };
        for seed in 0..4u64 {
            let res = db
                .with(|c| {
                    draw_recommendations(
                        c,
                        &req,
                        NOW,
                        DrawOptions {
                            seed: Some(seed),
                            enable_mmr: true,
                        },
                    )
                })
                .unwrap();
            assert_eq!(res.items.len(), 1);
            assert_eq!(res.items[0].game_id, 2, "冷却中的游戏不得被抽出（seed={seed}）");
        }

        // clicked 不写冷却
        db.with(|c| record_recommend_feedback(c, 2, "instant", "clicked", NOW))
            .unwrap();
        db.with(|c| {
            let cu: Option<String> = c.query_row(
                "SELECT cooldown_until FROM recommend_feedback
                 WHERE game_id=2 AND action='clicked'",
                [],
                |r| r.get(0),
            )?;
            assert!(cu.is_none(), "clicked 不写 cooldown_until");
            Ok(())
        })
        .unwrap();

        let cleared = db.with(|c| clear_recommend_cooldown(c)).unwrap();
        assert_eq!(cleared, 1, "应清除 1 条冷却");
        let counts = db
            .with(|c| count_recommend_pool(c, &RecommendFilter::default(), NOW))
            .unwrap();
        assert_eq!((counts.pool_total, counts.cooldown_count), (2, 0));

        // 7 天后冷却自动到期
        db.with(|c| record_recommend_feedback(c, 1, "instant", "dismissed", NOW))
            .unwrap();
        let later = NOW + (RECOMMEND_COOLDOWN_DAYS + 1) * 86_400;
        let counts = db
            .with(|c| count_recommend_pool(c, &RecommendFilter::default(), later))
            .unwrap();
        assert_eq!((counts.pool_total, counts.cooldown_count), (2, 0), "冷却到期后应恢复候选");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// dismissed 做温和负向在线微调，clicked 不改权重；模式权重互相独立
    #[test]
    fn dismissed_does_gentle_negative_weight_update_only_on_dismissed() {
        let (db, dir) = temp_db("rec_feedback_w");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_cache_entry(&db, 1, version_id_of(&db, 1), GIB, &ts_days_ago(1));

        db.with(|c| record_recommend_feedback(c, 1, "instant", "clicked", NOW))
            .unwrap();
        let w_clicked = db.with(|c| load_recommend_weights(c, "instant")).unwrap();
        assert_eq!(w_clicked, RECOMMEND_BETA_INSTANT, "clicked 不改权重");

        db.with(|c| record_recommend_feedback(c, 1, "instant", "dismissed", NOW))
            .unwrap();
        let w = db.with(|c| load_recommend_weights(c, "instant")).unwrap();
        assert_ne!(w, RECOMMEND_BETA_INSTANT, "dismissed 应微调权重");
        assert!((w.iter().sum::<f64>() - 1.0).abs() < 1e-9, "归一化后和为 1");
        let share_before: f64 =
            RECOMMEND_BETA_INSTANT[2] / RECOMMEND_BETA_INSTANT.iter().sum::<f64>();
        let share_after = w[2] / w.iter().sum::<f64>();
        assert!(
            share_after < share_before,
            "dismissed 该游戏的 Ready 高分特征占比应下降: {w:?}"
        );
        let w_imm = db.with(|c| load_recommend_weights(c, "immersive")).unwrap();
        assert_eq!(w_imm, RECOMMEND_BETA_IMMERSIVE, "沉浸权重不受即时反馈影响");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MMR 抑制同社团扎堆：关闭 MMR 会连续推同社团，开启后混入异社团
    #[test]
    fn mmr_suppresses_same_maker_clustering() {
        let library = vec![
            rec_game_for_test(1, "MA", &["A1"]),
            rec_game_for_test(2, "MA", &["A1"]),
            rec_game_for_test(3, "MA", &["A1"]),
            rec_game_for_test(4, "MB", &["B1"]),
            rec_game_for_test(5, "MB", &["B1"]),
        ];
        let mut cands: Vec<ScoredGame> = library
            .iter()
            .enumerate()
            .map(|(i, g)| ScoredGame {
                idx: i,
                score: if g.maker_id.as_deref() == Some("MA") { 1.0 } else { 0.8 },
                features: [0.0; 5],
            })
            .collect();
        cands.sort_by(|a, b| compare_scored(a, b, &library));

        let picked_plain = mmr_select(&cands, &library, 3, false);
        let makers_plain: HashSet<String> = picked_plain
            .iter()
            .map(|&ci| library[cands[ci].idx].maker_id.clone().unwrap())
            .collect();
        assert_eq!(makers_plain.len(), 1, "关闭 MMR 会连续推同社团: {makers_plain:?}");

        let picked_mmr = mmr_select(&cands, &library, 3, true);
        let makers_mmr: HashSet<String> = picked_mmr
            .iter()
            .map(|&ci| library[cands[ci].idx].maker_id.clone().unwrap())
            .collect();
        assert!(makers_mmr.len() >= 2, "MMR 应抑制同社团扎堆: {makers_mmr:?}");

        assert!((item_similarity(&library[0], &library[1]) - 1.0).abs() < 1e-9);
        assert_eq!(item_similarity(&library[0], &library[3]), 0.0);
    }

    /// 计数命令不写 shown；抽卡为每张卡片写 shown 并推进 N_draw
    #[test]
    fn pool_count_never_writes_shown_but_draw_does() {
        let (db, dir) = temp_db("rec_count");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG", "Story"]));
        insert_game(&db, &GameSpec::unplayed(2, &["RPG"]));
        let counts = db
            .with(|c| count_recommend_pool(c, &RecommendFilter::default(), NOW))
            .unwrap();
        assert_eq!(
            (counts.pool_total, counts.library_total, counts.cooldown_count),
            (2, 2, 0)
        );
        assert_eq!(count_feedback_rows(&db), 0, "count_recommend_pool 不写 shown");

        let req = DrawRecommendRequest {
            mode: "immersive".into(),
            count: 2,
            filter: RecommendFilter::default(),
            exclude_game_ids: vec![],
        };
        let res = db
            .with(|c| {
                draw_recommendations(
                    c,
                    &req,
                    NOW,
                    DrawOptions {
                        seed: Some(7),
                        enable_mmr: true,
                    },
                )
            })
            .unwrap();
        assert_eq!(res.items.len(), 2);
        assert_eq!(res.pool_total, 2);
        assert_eq!(res.library_total, 2);
        assert!(
            res.items.iter().all(|i| i.reasons.len() >= 2 && i.reasons.len() <= 3),
            "每张卡片应带 2~3 条理由胶囊: {:?}",
            res.items.iter().map(|i| &i.reasons).collect::<Vec<_>>()
        );
        assert_eq!(count_feedback_rows(&db), 2, "draw 应写 2 条 shown");
        let _ = db.with(|c| count_recommend_pool(c, &RecommendFilter::default(), NOW)).unwrap();
        assert_eq!(count_feedback_rows(&db), 2, "再次 count 不新增 shown");
        assert_eq!(db.with(|c| load_draw_count(c)).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 「换一批」传 exclude_game_ids 优先避开上一批；全部排除时兜底补足
    #[test]
    fn exclude_game_ids_prefers_avoiding_previous_batch() {
        let (db, dir) = temp_db("rec_exclude");
        for id in 1..=3 {
            insert_game(&db, &GameSpec::unplayed(id, &["RPG"]));
        }
        let mk = |exclude: Vec<i64>, count: usize| DrawRecommendRequest {
            mode: "instant".into(),
            count,
            filter: RecommendFilter::default(),
            exclude_game_ids: exclude,
        };
        let opts = DrawOptions {
            seed: Some(9),
            enable_mmr: true,
        };
        let res = db
            .with(|c| draw_recommendations(c, &mk(vec![], 1), NOW, opts))
            .unwrap();
        let first = res.items[0].game_id;
        let res2 = db
            .with(|c| draw_recommendations(c, &mk(vec![first], 1), NOW, opts))
            .unwrap();
        assert_ne!(res2.items[0].game_id, first, "应优先避开上一批展示过的游戏");

        let res3 = db
            .with(|c| draw_recommendations(c, &mk(vec![1, 2, 3], 2), NOW, opts))
            .unwrap();
        assert_eq!(res3.items.len(), 2, "全部被排除时仍从排除池兜底补足");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 固定 seed 下抽卡结果与分数可复现
    #[test]
    fn draw_with_fixed_seed_is_reproducible() {
        let build = |tag: &str| -> (Db, PathBuf) {
            let (db, dir) = temp_db(tag);
            for id in 1..=5 {
                insert_game(&db, &GameSpec::unplayed(id, &["RPG"]));
            }
            (db, dir)
        };
        let (db1, dir1) = build("rec_seed_a");
        let (db2, dir2) = build("rec_seed_b");
        let req = DrawRecommendRequest {
            mode: "instant".into(),
            count: 3,
            filter: RecommendFilter::default(),
            exclude_game_ids: vec![],
        };
        let opts = DrawOptions {
            seed: Some(2025),
            enable_mmr: true,
        };
        let r1 = db1
            .with(|c| draw_recommendations(c, &req, NOW, opts))
            .unwrap();
        let r2 = db2
            .with(|c| draw_recommendations(c, &req, NOW, opts))
            .unwrap();
        let ids1: Vec<i64> = r1.items.iter().map(|i| i.game_id).collect();
        let ids2: Vec<i64> = r2.items.iter().map(|i| i.game_id).collect();
        assert_eq!(ids1, ids2, "固定 seed 下抽卡结果应可复现");
        let s1: Vec<String> = r1.items.iter().map(|i| format!("{:.9}", i.score)).collect();
        let s2: Vec<String> = r2.items.iter().map(|i| format!("{:.9}", i.score)).collect();
        assert_eq!(s1, s2, "固定 seed 下分数应一致");
        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn rng_noise_is_seeded_and_bounded() {
        let mut a = RecommendRng::new(123);
        let mut b = RecommendRng::new(123);
        for _ in 0..200 {
            let x = a.noise();
            assert_eq!(x, b.noise(), "相同 seed 的噪声序列应一致");
            assert!(
                (0.0..=RECOMMEND_NOISE_MAX + 1e-12).contains(&x),
                "噪声应在 [0, 0.14]: {x}"
            );
        }
    }

    #[test]
    fn bayesian_rating_uses_mean_and_fallbacks() {
        assert!(
            (bayesian_q_hat(None, 0.8) - 0.8).abs() < 1e-12,
            "缺失评分回退全库均值"
        );
        let q = bayesian_q_hat(Some(5.0), 0.5);
        assert!(
            (q - (1.0 * 1.0 + 5.0 * 0.5) / 6.0).abs() < 1e-12,
            "v=1, m0=5 时应为 (1*1+5*0.5)/6: {q}"
        );
        assert_eq!(library_rating_mean(&[]), RECOMMEND_RATING_FALLBACK);
        assert_eq!(RECOMMEND_RATING_FALLBACK, 0.5);
    }

    #[test]
    fn draw_validates_mode_and_count() {
        let (db, dir) = temp_db("rec_validate");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        let run = |mode: &str, count: usize| {
            let req = DrawRecommendRequest {
                mode: mode.into(),
                count,
                filter: RecommendFilter::default(),
                exclude_game_ids: vec![],
            };
            db.with(|c| {
                draw_recommendations(
                    c,
                    &req,
                    NOW,
                    DrawOptions {
                        seed: Some(1),
                        enable_mmr: true,
                    },
                )
            })
        };
        assert!(matches!(run("turbo", 3), Err(AppError::InvalidInput(_))));
        assert!(matches!(run("instant", 0), Err(AppError::InvalidInput(_))));
        assert!(matches!(run("instant", 11), Err(AppError::InvalidInput(_))));
        assert!(run("instant", 3).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_rating_overrides_community_rating_in_recommend() {
        let (db, dir) = temp_db("rec_user_rating");
        insert_game(&db, &GameSpec::unplayed(1, &["RPG"]));
        insert_game(&db, &GameSpec::unplayed(2, &["RPG"]));
        db.with(|c| {
            c.execute("UPDATE game_metadata SET rating = 4.9 WHERE game_id = 1", [])?;
            c.execute("UPDATE game_metadata SET rating = 2.0 WHERE game_id = 2", [])?;
            c.execute("UPDATE games SET user_rating = 1.2 WHERE id = 1", [])?;
            c.execute("UPDATE games SET user_rating = 4.8 WHERE id = 2", [])?;
            Ok(())
        })
        .unwrap();

        let res = db
            .with(|c| {
                draw_recommendations(
                    c,
                    &DrawRecommendRequest {
                        mode: "immersive".into(),
                        count: 2,
                        filter: RecommendFilter::default(),
                        exclude_game_ids: vec![],
                    },
                    NOW,
                    DrawOptions {
                        seed: Some(1),
                        enable_mmr: false,
                    },
                )
            })
            .unwrap();
        let g1 = res.items.iter().find(|i| i.game_id == 1).unwrap();
        let g2 = res.items.iter().find(|i| i.game_id == 2).unwrap();
        assert_eq!(g1.rating, Some(1.2));
        assert!(g1.rating_is_user);
        assert!(
            !g1.reasons.iter().any(|r| r.label.contains("高口碑先验")),
            "用户低分覆盖后不应再触发高口碑先验"
        );
        assert_eq!(g2.rating, Some(4.8));
        assert!(g2.rating_is_user);
        assert!(
            g2.reasons.iter().any(|r| r.label == "个人高分 4.8"),
            "用户高分应触发个人高分理由胶囊: {:?}",
            g2.reasons
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
