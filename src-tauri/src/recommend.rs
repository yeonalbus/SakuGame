//! v0.9.0 Phase 1：统一用户兴趣画像引擎（全库 TF-IDF + 时间衰减）。
//!
//! 依据 `DSPlans/plans/0.9.0/v0.9.0-implementation-plan.md` Phase 1 与
//! `YeonPlans/版本规划/0.9.0/0.9.0智能推荐与缓存淘汰算法设计_gemini.md` 第二章。
//! Phase 2 / 3 的淘汰推荐与抽卡推荐引擎将在此基础上扩展。

use std::collections::{BTreeSet, HashMap};

use rusqlite::Connection;

use crate::error::AppResult;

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
}
