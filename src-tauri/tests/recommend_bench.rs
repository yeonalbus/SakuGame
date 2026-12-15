//! v0.9.0 毕设离线仿真基准（默认 `#[ignore]`，不拖慢日常 `cargo test`）。
//!
//! 手动运行：
//! ```text
//! cargo test --manifest-path src-tauri/Cargo.toml --test recommend_bench -- --ignored --nocapture
//! ```
//!
//! 内容：合成个人游戏库与游玩请求序列，在同一随机种子下比较
//! FIFO / LRU / LFU / 静态贪心 与 v0.9.0 完整方案（+ 4 组消融）的
//! 缓存命中率、累计重复搬运字节数、过度淘汰率、后悔率；
//! 另做 MMR 多样性消融（社团数 / 标签覆盖）。CSV 导出到系统临时目录
//! `sakugame_recommend_bench.csv`。

use std::collections::HashSet;
use std::path::PathBuf;

use rusqlite::params;
use sakugame_lib::db::Db;
use sakugame_lib::models::{DrawRecommendRequest, EvictionFeedbackPayload, RecommendFilter};
use sakugame_lib::recommend::{
    build_eviction_plan, draw_recommendations, on_version_recached, submit_eviction_feedback,
    DrawOptions, EvictionPlanInput,
};

const GIB: i64 = 1024 * 1024 * 1024;
const N_GAMES: usize = 30;
const N_REQUESTS: usize = 120;
const HORIZON_DAYS: f64 = 90.0;
const QUOTA_BYTES: i64 = 40 * GIB;
const BASE_TS: i64 = 1_800_000_000;
const BENCH_SEED: u64 = 0x5A4B_5500_0900_0001;

struct BenchRng {
    state: u64,
}

impl BenchRng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        }
    }

    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Clone)]
struct BenchGame {
    tags: Vec<String>,
    maker_id: String,
    series: Option<String>,
    rating: Option<f64>,
    size_bytes: i64,
}

fn build_library() -> Vec<BenchGame> {
    let mut rng = BenchRng::new(BENCH_SEED);
    let mut games = Vec::with_capacity(N_GAMES);
    for _ in 0..N_GAMES {
        let mut tags: Vec<String> = Vec::new();
        // 前两个标签偏向「常玩题材」T0 / T1（模拟稀疏偏好）
        let first = if rng.unit() < 0.55 {
            rng.below(2)
        } else {
            rng.below(12)
        };
        tags.push(format!("T{first}"));
        let second = rng.below(12);
        let t = format!("T{second}");
        if !tags.contains(&t) {
            tags.push(t);
        }
        let third = rng.below(12);
        let t = format!("T{third}");
        if !tags.contains(&t) {
            tags.push(t);
        }
        let maker_id = format!("M{}", rng.below(5));
        let series = if rng.unit() < 0.35 {
            Some(format!("S{}", rng.below(4)))
        } else {
            None
        };
        let rating = if rng.unit() < 0.85 {
            Some(3.0 + rng.unit() * 2.0)
        } else {
            None
        };
        let size_gb = 1 + rng.below(12) as i64;
        games.push(BenchGame {
            tags,
            maker_id,
            series,
            rating,
            size_bytes: size_gb * GIB,
        });
    }
    games
}

/// 返回 `(Unix 秒, 游戏下标)` 的游玩请求序列
fn build_requests(library: &[BenchGame]) -> Vec<(i64, usize)> {
    let mut rng = BenchRng::new(BENCH_SEED ^ 0xABCD_1234);
    let taste: Vec<usize> = (0..library.len())
        .filter(|&i| library[i].tags.iter().any(|t| t == "T0" || t == "T1"))
        .collect();
    let mut requests = Vec::with_capacity(N_REQUESTS);
    for i in 0..N_REQUESTS {
        let day = HORIZON_DAYS * i as f64 / N_REQUESTS as f64;
        let ts = BASE_TS + (day * 86_400.0) as i64;
        let g = if !taste.is_empty() && rng.unit() < 0.7 {
            taste[rng.below(taste.len())]
        } else {
            rng.below(library.len())
        };
        requests.push((ts, g));
    }
    requests
}

fn rfc3339(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .unwrap()
        .to_rfc3339()
}

fn setup_db(library: &[BenchGame], tag: &str) -> (Db, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "sakugame_bench_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Db::open(&dir.join("bench.db")).unwrap();
    db.with(|c| {
        c.execute(
            "INSERT INTO repositories(id, name, relative_root, created_at, storage_type)
             VALUES(1,'HDD','x','x','hdd')",
            [],
        )?;
        for (i, g) in library.iter().enumerate() {
            let id = i as i64 + 1;
            c.execute(
                "INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at)
                 VALUES(?1, 1, ?2, 'standard', ?3, ?4, 'ok', 'x', 'x')",
                params![id, format!("G{id}"), format!("Game{id}"), g.size_bytes],
            )?;
            c.execute(
                "INSERT INTO game_metadata(game_id, tags_json, maker_id, maker_name,
                    series_name, work_type, rating, updated_at)
                 VALUES(?1, ?2, ?3, ?3, ?4, 'RPG', ?5, 'x')",
                params![
                    id,
                    serde_json::to_string(&g.tags).unwrap(),
                    g.maker_id,
                    g.series,
                    g.rating,
                ],
            )?;
            c.execute(
                "INSERT INTO game_versions(id, game_id, relative_path, version_label,
                    display_name, game_type, size_bytes, source, status, created_at,
                    updated_at, languages_json)
                 VALUES(?1, ?2, ?3, 'v1', ?3, 'folder', ?4, 'scan', 'ok', 'x', 'x', '[\"官中\"]')",
                params![id, id, format!("v{id}"), g.size_bytes],
            )?;
        }
        Ok(())
    })
    .unwrap();
    (db, dir)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Policy {
    Fifo,
    Lru,
    Lfu,
    StaticGreedy,
    Full,
    NoOnlineLearning,
    NoKnapsack,
    NoUserProfile,
}

impl Policy {
    fn label(self) -> &'static str {
        match self {
            Policy::Fifo => "FIFO",
            Policy::Lru => "LRU",
            Policy::Lfu => "LFU",
            Policy::StaticGreedy => "静态贪心",
            Policy::Full => "完整方案(v0.9.0)",
            Policy::NoOnlineLearning => "消融-w/o Online Learning",
            Policy::NoKnapsack => "消融-w/o 0-1 Knapsack",
            Policy::NoUserProfile => "消融-w/o User Profile",
        }
    }

    fn has_online_learning(self) -> bool {
        matches!(
            self,
            Policy::Full | Policy::NoKnapsack | Policy::NoUserProfile
        )
    }
}

#[derive(Default)]
struct Metrics {
    requests: usize,
    hits: usize,
    total_pull_bytes: i64,
    reload_bytes: i64,
    evict_gap_bytes: i64,
    evict_freed_bytes: i64,
    evictions: usize,
    regrets: usize,
}

impl Metrics {
    fn hit_rate(&self) -> f64 {
        self.hits as f64 / self.requests.max(1) as f64
    }
    fn reload_gib(&self) -> f64 {
        self.reload_bytes as f64 / GIB as f64
    }
    fn pull_gib(&self) -> f64 {
        self.total_pull_bytes as f64 / GIB as f64
    }
    fn over_eviction_ratio(&self) -> f64 {
        if self.evict_gap_bytes > 0 {
            (self.evict_freed_bytes - self.evict_gap_bytes) as f64 / self.evict_gap_bytes as f64
        } else {
            0.0
        }
    }
    fn regret_rate(&self) -> f64 {
        if self.evictions > 0 {
            self.regrets as f64 / self.evictions as f64
        } else {
            0.0
        }
    }
}

fn pick_until(order: impl IntoIterator<Item = usize>, library: &[BenchGame], gap: i64) -> Vec<usize> {
    let mut freed = 0i64;
    let mut out = Vec::new();
    for i in order {
        if freed >= gap {
            break;
        }
        out.push(i);
        freed += library[i].size_bytes;
    }
    out
}

fn simulate(policy: Policy, library: &[BenchGame], requests: &[(i64, usize)]) -> Metrics {
    let (db, dir) = setup_db(library, &format!("{policy:?}"));
    if policy == Policy::NoUserProfile {
        db.with(|c| {
            c.execute(
                "UPDATE game_metadata SET tags_json='[]', maker_id=NULL, series_name=NULL,
                    work_type=NULL",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let n = library.len();
    let mut cached = vec![false; n];
    let mut cache_time = vec![0i64; n];
    let mut last_played = vec![0i64; n];
    let mut plays = vec![0i64; n];
    let mut evicted_at: Vec<Option<i64>> = vec![None; n];
    let mut evicted_once = vec![false; n];
    let mut used = 0i64;
    let mut m = Metrics::default();
    let no_busy = |_: i64| None::<String>;

    for &(ts, g) in requests {
        m.requests += 1;
        let size = library[g].size_bytes;
        if cached[g] {
            m.hits += 1;
        } else {
            // 后悔率指标：移出后 7 天内又被请求
            if let Some(t0) = evicted_at[g] {
                if ts - t0 <= 7 * 86_400 {
                    m.regrets += 1;
                }
                evicted_at[g] = None;
            }
            if used + size > QUOTA_BYTES {
                let gap = used + size - QUOTA_BYTES;
                let victims: Vec<usize> = if matches!(
                    policy,
                    Policy::Fifo | Policy::Lru | Policy::Lfu
                ) {
                    let mut pool: Vec<usize> = (0..n).filter(|&i| cached[i]).collect();
                    match policy {
                        Policy::Fifo => pool.sort_by_key(|&i| (cache_time[i], i)),
                        Policy::Lru => pool.sort_by_key(|&i| (last_played[i].max(cache_time[i]), i)),
                        Policy::Lfu => {
                            pool.sort_by_key(|&i| (plays[i], last_played[i], i));
                        }
                        _ => unreachable!(),
                    }
                    pick_until(pool, library, gap)
                } else {
                    let input = EvictionPlanInput {
                        target_game_name: "bench",
                        target_version_label: "v1",
                        need_bytes: size,
                        avail_bytes: QUOTA_BYTES - used,
                        cache_cap_bytes: QUOTA_BYTES,
                        disk_free_bytes: 1_000 * GIB,
                        now_ts: ts,
                        busy_reason: &no_busy,
                    };
                    let (recommended_ids, victims, features) = {
                        let conn = db.conn.lock().unwrap();
                        let plan = build_eviction_plan(&conn, &input).unwrap();
                        let recommended_ids: Vec<i64> = plan
                            .candidates
                            .iter()
                            .filter(|c| c.recommended)
                            .map(|c| c.version_id)
                            .collect();
                        let features: Vec<(i64, Vec<f64>)> = plan
                            .candidates
                            .iter()
                            .map(|c| (c.version_id, c.features.to_vec()))
                            .collect();
                        let victims: Vec<usize> = match policy {
                            Policy::NoKnapsack | Policy::StaticGreedy => {
                                // 关闭 0-1 背包：按价值密度贪心
                                let mut cands: Vec<(i64, i64, f64)> = plan
                                    .candidates
                                    .iter()
                                    .filter(|c| c.busy_reason.is_none())
                                    .map(|c| (c.version_id, c.size_bytes, c.retention_score))
                                    .collect();
                                cands.sort_by(|a, b| {
                                    let da = a.2 / a.1.max(1) as f64;
                                    let db_ = b.2 / b.1.max(1) as f64;
                                    da.partial_cmp(&db_)
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                        .then_with(|| b.1.cmp(&a.1))
                                        .then_with(|| a.0.cmp(&b.0))
                                });
                                let mut freed = 0i64;
                                let mut out = Vec::new();
                                for (vid, size_b, _) in cands {
                                    if freed >= gap {
                                        break;
                                    }
                                    out.push((vid - 1) as usize);
                                    freed += size_b;
                                }
                                out
                            }
                            _ => recommended_ids
                                .iter()
                                .map(|&vid| (vid - 1) as usize)
                                .collect(),
                        };
                        (recommended_ids, victims, features)
                    };
                    if policy.has_online_learning() {
                        let payload = EvictionFeedbackPayload {
                            recommended_ids,
                            selected_ids: victims.iter().map(|&i| i as i64 + 1).collect(),
                            candidate_features: features,
                        };
                        let conn = db.conn.lock().unwrap();
                        let _ = submit_eviction_feedback(&conn, &payload, ts);
                    }
                    victims
                };
                let mut freed = 0i64;
                for &v in &victims {
                    let vid = v as i64 + 1;
                    db.with(|c| {
                        c.execute(
                            "DELETE FROM cache_entries WHERE version_id=?1",
                            params![vid],
                        )?;
                        Ok(())
                    })
                    .unwrap();
                    cached[v] = false;
                    used -= library[v].size_bytes;
                    freed += library[v].size_bytes;
                    evicted_once[v] = true;
                    evicted_at[v] = Some(ts);
                    m.evictions += 1;
                }
                m.evict_gap_bytes += gap;
                m.evict_freed_bytes += freed;
            }
            // 入队缓存
            let vid = g as i64 + 1;
            db.with(|c| {
                c.execute(
                    "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no,
                        dest_rel, size_bytes, file_count, status, created_at)
                     VALUES(1, ?1, ?2, 'R01', ?3, ?4, 1, 'ok', ?5)",
                    params![vid, vid, format!("R01/G{vid}"), size, rfc3339(ts)],
                )?;
                Ok(())
            })
            .unwrap();
            cached[g] = true;
            cache_time[g] = ts;
            used += size;
            m.total_pull_bytes += size;
            if evicted_once[g] {
                m.reload_bytes += size;
            }
            if policy.has_online_learning() {
                let _ = on_version_recached(&db, vid, ts);
            }
        }
        plays[g] += 1;
        last_played[g] = ts;
        let vid = g as i64 + 1;
        let now_str = rfc3339(ts);
        db.with(|c| {
            c.execute(
                "UPDATE game_versions
                 SET play_count = play_count + 1, play_duration_secs = play_duration_secs + 1800,
                     last_played_at = ?1
                 WHERE id = ?2",
                params![now_str, vid],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    m
}

/// MMR 多样性消融：统计一次抽 5 个结果的社团数与标签覆盖
fn mmr_diversity_experiment(library: &[BenchGame], enable_mmr: bool) -> (usize, usize, usize) {
    let (db, dir) = setup_db(library, if enable_mmr { "mmr_on" } else { "mmr_off" });
    // 暖库：部分游戏有游玩记录并已缓存，让打分有实质差异
    db.with(|c| {
        for (i, g) in library.iter().enumerate() {
            let id = i as i64 + 1;
            if i % 4 == 0 {
                c.execute(
                    "UPDATE game_versions SET play_count=3, play_duration_secs=3600,
                        last_played_at=?1 WHERE id=?2",
                    params![rfc3339(BASE_TS), id],
                )?;
                c.execute(
                    "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no,
                        dest_rel, size_bytes, file_count, status, created_at)
                     VALUES(1, ?1, ?2, 'R01', ?3, ?4, 1, 'ok', ?5)",
                    params![id, id, format!("R01/G{id}"), g.size_bytes, rfc3339(BASE_TS)],
                )?;
            }
        }
        Ok(())
    })
    .unwrap();
    let req = DrawRecommendRequest {
        mode: "instant".into(),
        count: 5,
        filter: RecommendFilter::default(),
        exclude_game_ids: vec![],
    };
    let res = db
        .with(|c| {
            draw_recommendations(
                c,
                &req,
                BASE_TS,
                DrawOptions {
                    seed: Some(2025),
                    enable_mmr,
                },
            )
        })
        .unwrap();
    let makers: HashSet<&str> = res
        .items
        .iter()
        .filter_map(|i| i.maker_name.as_deref())
        .collect();
    let tags: HashSet<&str> = res
        .items
        .iter()
        .flat_map(|i| i.tags.iter().map(|s| s.as_str()))
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    (res.items.len(), makers.len(), tags.len())
}

#[test]
#[ignore = "离线仿真基准；手动运行 cargo test --test recommend_bench -- --ignored --nocapture"]
fn recommend_bench_simulation() {
    let library = build_library();
    let requests = build_requests(&library);

    let policies = [
        Policy::Fifo,
        Policy::Lru,
        Policy::Lfu,
        Policy::StaticGreedy,
        Policy::Full,
        Policy::NoOnlineLearning,
        Policy::NoKnapsack,
        Policy::NoUserProfile,
    ];
    let mut rows: Vec<(String, Metrics)> = Vec::new();
    println!(
        "{:<28} {:>9} {:>12} {:>12} {:>14} {:>9}",
        "策略", "命中率", "搬运GiB", "重搬GiB", "过度淘汰率", "后悔率"
    );
    for &p in &policies {
        let m = simulate(p, &library, &requests);
        println!(
            "{:<28} {:>8.1}% {:>12.1} {:>12.1} {:>13.1}% {:>8.1}%",
            p.label(),
            m.hit_rate() * 100.0,
            m.pull_gib(),
            m.reload_gib(),
            m.over_eviction_ratio() * 100.0,
            m.regret_rate() * 100.0
        );
        rows.push((p.label().to_string(), m));
    }

    let mut csv = String::from("policy,hit_rate,reload_gib,pull_gib,over_eviction_ratio,regret_rate\n");
    for (label, m) in &rows {
        csv.push_str(&format!(
            "{},{:.4},{:.3},{:.3},{:.4},{:.4}\n",
            label,
            m.hit_rate(),
            m.reload_gib(),
            m.pull_gib(),
            m.over_eviction_ratio(),
            m.regret_rate()
        ));
    }

    // MMR 多样性消融（w/o MMR vs 完整）
    let (on_items, on_makers, on_tags) = mmr_diversity_experiment(&library, true);
    let (off_items, off_makers, off_tags) = mmr_diversity_experiment(&library, false);
    println!();
    println!(
        "MMR 多样性消融（抽 5 个）：MMR 开 => 社团 {}/{}，标签 {}；MMR 关 => 社团 {}/{}，标签 {}",
        on_makers, on_items, on_tags, off_makers, off_items, off_tags
    );
    csv.push_str(&format!(
        "MMR_on,{:.4},{:.3},{:.3},{:.4},{:.4}\n",
        on_makers as f64 / on_items.max(1) as f64,
        on_tags as f64,
        0.0,
        0.0,
        0.0
    ));
    csv.push_str(&format!(
        "MMR_off,{:.4},{:.3},{:.3},{:.4},{:.4}\n",
        off_makers as f64 / off_items.max(1) as f64,
        off_tags as f64,
        0.0,
        0.0,
        0.0
    ));

    let csv_path = std::env::temp_dir().join("sakugame_recommend_bench.csv");
    std::fs::write(&csv_path, csv).unwrap();
    println!();
    println!("CSV 已导出：{}", csv_path.display());

    // 简单健全性断言：完整方案应优于最简 FIFO 的命中率（同一请求序列）
    let fifo_hit = rows.iter().find(|(l, _)| l == "FIFO").unwrap().1.hit_rate();
    let full_hit = rows
        .iter()
        .find(|(l, _)| l == "完整方案(v0.9.0)")
        .unwrap()
        .1
        .hit_rate();
    assert!(
        full_hit >= fifo_hit,
        "完整方案命中率不应低于 FIFO（fifo={fifo_hit:.3} full={full_hit:.3}）"
    );
}
