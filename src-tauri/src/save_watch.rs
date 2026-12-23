//! 游玩期用户目录变更监听（路线一并入主线）：
//!
//! - 仅在版本的 `user_path` 为空且通过 SakuGame 启动游玩时自动开启；
//! - 使用 Windows 原生 `ReadDirectoryChangesW` 异步监听常见 6 个用户目录，无管理员权限要求；
//! - 支持顶层目录黑名单（含结尾 `*` 前缀通配），支持多会话共享一套监听线程并在无会话时自动回收；
//! - 游戏退出后按根目录特征与父子折叠归约候选路径，标注纯日志目录，暂存到 `game_versions.detected_user_paths_json`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rusqlite::{params, OptionalExtension};

use crate::cache;
use crate::db::{Db, DEFAULT_SAVE_WATCH_BLACKLIST};
use crate::error::{AppError, AppResult};
use crate::locator;
use crate::models::{
    DetectedSubdir, DetectedUserPathCandidate, RepositoryLocator, SaveWatchBlacklistEntry,
    UserPathProbeResult, VersionDetectedUserPaths,
};
use crate::plugins::{has_active_save_detectors, run_save_detectors, SaveDetectorOutcome};

const IGNORED_ROOT_FILES: [&str; 4] = ["desktop.ini", "thumbs.db", "ntuser.dat", "ntuser.ini"];

// ---------------------------------------------------------------------------
// 黑名单读写与匹配
// ---------------------------------------------------------------------------

pub fn default_blacklist() -> Vec<String> {
    serde_json::from_str::<Vec<String>>(DEFAULT_SAVE_WATCH_BLACKLIST).unwrap_or_default()
}

pub fn default_blacklist_entries(now: &str) -> Vec<SaveWatchBlacklistEntry> {
    default_blacklist()
        .into_iter()
        .map(|pattern| SaveWatchBlacklistEntry {
            pattern,
            source: "default".to_string(),
            added_at: now.to_string(),
        })
        .collect()
}

fn default_pattern_set() -> HashSet<String> {
    default_blacklist()
        .into_iter()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

fn normalize_blacklist_entries(
    entries: &[SaveWatchBlacklistEntry],
    fallback_now: &str,
    default_set: &HashSet<String>,
) -> (Vec<SaveWatchBlacklistEntry>, bool) {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    let mut changed = false;

    for raw in entries {
        let trimmed = raw.pattern.trim();
        if trimmed.is_empty() {
            changed = true;
            continue;
        }
        let key = trimmed.to_lowercase();
        if !seen.insert(key.clone()) {
            changed = true;
            continue;
        }
        let source = match raw.source.as_str() {
            "default" | "user" => raw.source.clone(),
            _ => {
                changed = true;
                if default_set.contains(&key) {
                    "default".to_string()
                } else {
                    "user".to_string()
                }
            }
        };
        let added_at = if raw.added_at.trim().is_empty() {
            changed = true;
            fallback_now.to_string()
        } else {
            raw.added_at.trim().to_string()
        };
        if trimmed != raw.pattern || added_at != raw.added_at {
            changed = true;
        }
        out.push(SaveWatchBlacklistEntry {
            pattern: trimmed.to_string(),
            source,
            added_at,
        });
    }

    (out, changed)
}

pub fn load_blacklist_entries(db: &Db) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let now = Db::now();
    let default_set = default_pattern_set();
    let raw = db.get_setting("save_watch_blacklist")?;
    let Some(s) = raw else {
        let defaults = default_blacklist_entries(&now);
        save_blacklist_entries(db, &defaults)?;
        return Ok(defaults);
    };

    if let Ok(entries) = serde_json::from_str::<Vec<SaveWatchBlacklistEntry>>(&s) {
        let (normalized, changed) = normalize_blacklist_entries(&entries, &now, &default_set);
        if changed {
            return save_blacklist_entries(db, &normalized);
        }
        return Ok(normalized);
    }

    // 向下兼容旧版 Vec<String>：在默认集合中的标为 default，其余标为 user，统一回填当前时间
    if let Ok(legacy_list) = serde_json::from_str::<Vec<String>>(&s) {
        let normalized_patterns = normalize_patterns(&legacy_list);
        let migrated: Vec<SaveWatchBlacklistEntry> = normalized_patterns
            .into_iter()
            .map(|pattern| {
                let source = if default_set.contains(&pattern.to_lowercase()) {
                    "default".to_string()
                } else {
                    "user".to_string()
                };
                SaveWatchBlacklistEntry {
                    pattern,
                    source,
                    added_at: now.clone(),
                }
            })
            .collect();
        return save_blacklist_entries(db, &migrated);
    }

    let defaults = default_blacklist_entries(&now);
    save_blacklist_entries(db, &defaults)
}

pub fn save_blacklist_entries(
    db: &Db,
    entries: &[SaveWatchBlacklistEntry],
) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let now = Db::now();
    let default_set = default_pattern_set();
    let (normalized, _) = normalize_blacklist_entries(entries, &now, &default_set);
    let json = serde_json::to_string(&normalized)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    db.set_setting("save_watch_blacklist", &json)?;
    Ok(normalized)
}

pub fn add_blacklist_pattern(db: &Db, raw: &str) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput("规则不能为空".into()));
    }
    let mut entries = load_blacklist_entries(db)?;
    let key = trimmed.to_lowercase();
    if entries.iter().any(|e| e.pattern.to_lowercase() == key) {
        return Err(AppError::InvalidInput(format!("规则「{trimmed}」已存在")));
    }
    entries.push(SaveWatchBlacklistEntry {
        pattern: trimmed.to_string(),
        source: "user".to_string(),
        added_at: Db::now(),
    });
    save_blacklist_entries(db, &entries)
}

pub fn remove_blacklist_pattern(db: &Db, pattern: &str) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let key = pattern.trim().to_lowercase();
    let mut entries = load_blacklist_entries(db)?;
    entries.retain(|e| e.pattern.to_lowercase() != key);
    save_blacklist_entries(db, &entries)
}

pub fn reset_blacklist_entries(db: &Db) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let defaults = default_blacklist_entries(&Db::now());
    save_blacklist_entries(db, &defaults)
}

pub fn ensure_blacklist_pattern_user(
    db: &Db,
    raw: &str,
) -> AppResult<Vec<SaveWatchBlacklistEntry>> {
    let trimmed = raw.trim();
    let mut entries = load_blacklist_entries(db)?;
    if trimmed.is_empty() {
        return Ok(entries);
    }
    let key = trimmed.to_lowercase();
    if entries.iter().any(|e| e.pattern.to_lowercase() == key) {
        return Ok(entries);
    }
    entries.push(SaveWatchBlacklistEntry {
        pattern: trimmed.to_string(),
        source: "user".to_string(),
        added_at: Db::now(),
    });
    save_blacklist_entries(db, &entries)
}

pub fn load_blacklist(db: &Db) -> AppResult<Vec<String>> {
    Ok(load_blacklist_entries(db)?
        .into_iter()
        .map(|e| e.pattern)
        .collect())
}

pub fn save_blacklist(db: &Db, patterns: &[String]) -> AppResult<Vec<String>> {
    let now = Db::now();
    let default_set = default_pattern_set();
    let existing = load_blacklist_entries(db).unwrap_or_default();
    let existing_map: HashMap<String, SaveWatchBlacklistEntry> = existing
        .into_iter()
        .map(|e| (e.pattern.to_lowercase(), e))
        .collect();
    let entries: Vec<SaveWatchBlacklistEntry> = normalize_patterns(patterns)
        .into_iter()
        .map(|pattern| {
            let key = pattern.to_lowercase();
            if let Some(prev) = existing_map.get(&key) {
                SaveWatchBlacklistEntry {
                    pattern,
                    source: prev.source.clone(),
                    added_at: prev.added_at.clone(),
                }
            } else {
                SaveWatchBlacklistEntry {
                    pattern,
                    source: if default_set.contains(&key) {
                        "default".to_string()
                    } else {
                        "user".to_string()
                    },
                    added_at: now.clone(),
                }
            }
        })
        .collect();
    let saved = save_blacklist_entries(db, &entries)?;
    Ok(saved.into_iter().map(|e| e.pattern).collect())
}

fn normalize_patterns(patterns: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub fn matches_blacklist(top_dir: &str, patterns: &[String]) -> bool {
    let dir_lc = top_dir.trim().to_lowercase();
    if dir_lc.is_empty() {
        return false;
    }
    for pat in patterns {
        let pat_lc = pat.trim().to_lowercase();
        if pat_lc.is_empty() {
            continue;
        }
        if let Some(prefix) = pat_lc.strip_suffix('*') {
            if !prefix.is_empty() && dir_lc.starts_with(prefix) {
                return true;
            }
        } else if dir_lc == pat_lc {
            return true;
        }
    }
    false
}

pub fn is_ignored_root_file(name: &str) -> bool {
    let lc = name.trim().to_lowercase();
    IGNORED_ROOT_FILES.iter().any(|&item| item == lc)
}

fn is_log_only_file(name: &str) -> bool {
    let lc = name.trim().to_lowercase();
    lc == "player.log"
        || lc == "player-prev.log"
        || lc.ends_with(".log")
        || lc.ends_with(".tmp")
}

// ---------------------------------------------------------------------------
// 原始事件采集与纯逻辑归约
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RawWatchEvent {
    pub root_label: String,
    pub root_path: PathBuf,
    pub rel_path: String,
    pub file_size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Default)]
struct FileAccum {
    size: Option<u64>,
}

/// 判断 `parts` 是否匹配公共合集型根目录，若匹配返回应归约到的层级数（含合集名和下一层游戏目录）。
fn collection_reduce_depth(root_label: &str, parts: &[&str]) -> Option<usize> {
    if root_label.eq_ignore_ascii_case("LocalLow") {
        return Some(if parts.len() >= 2 { 2 } else { 1 });
    }
    if root_label.eq_ignore_ascii_case("Documents")
        && parts.len() >= 2
        && parts[0].eq_ignore_ascii_case("My Games")
    {
        return Some(2);
    }
    if root_label.eq_ignore_ascii_case("Roaming")
        && parts.len() >= 2
        && parts[0].eq_ignore_ascii_case("RenPy")
    {
        return Some(2);
    }
    if root_label.eq_ignore_ascii_case("Roaming")
        && parts.len() >= 3
        && parts[0].eq_ignore_ascii_case("Godot")
        && parts[1].eq_ignore_ascii_case("app_userdata")
    {
        return Some(3);
    }
    None
}

fn is_parent_rel(parent: &str, child: &str) -> bool {
    if parent == "." || parent.is_empty() {
        return false;
    }
    let p_lc = parent.to_lowercase();
    let c_lc = child.to_lowercase();
    c_lc.starts_with(&(p_lc + "\\"))
}

pub fn aggregate_candidates(
    events: &[RawWatchEvent],
    blacklist: &[String],
    detected_at: &str,
) -> Vec<DetectedUserPathCandidate> {
    // 1) 按 (root_label, raw_dir_rel) 收集文件级变动
    struct RawDirGroup {
        root_label: String,
        root_path: PathBuf,
        raw_dir_rel: String,
        files: BTreeMap<String, FileAccum>,
    }

    let mut raw_groups: HashMap<(String, String), RawDirGroup> = HashMap::new();

    for ev in events {
        let rel_norm = ev.rel_path.replace('/', "\\");
        let rel_norm = rel_norm.trim_matches('\\');
        if rel_norm.is_empty() {
            continue;
        }
        let parts: Vec<&str> = rel_norm.split('\\').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }

        // 根直属文件
        if parts.len() == 1 && !ev.is_dir {
            if is_ignored_root_file(parts[0]) {
                continue;
            }
            // 根直属文件无法归约为子目录，跳过
            continue;
        }

        let top_dir = parts[0];
        if matches_blacklist(top_dir, blacklist) {
            continue;
        }

        let (raw_dir_rel, file_name) = if ev.is_dir {
            (parts.join("\\"), "<目录创建>".to_string())
        } else {
            (parts[..parts.len() - 1].join("\\"), parts[parts.len() - 1].to_string())
        };

        let key = (ev.root_label.to_lowercase(), raw_dir_rel.to_lowercase());
        let group = raw_groups.entry(key).or_insert_with(|| RawDirGroup {
            root_label: ev.root_label.clone(),
            root_path: ev.root_path.clone(),
            raw_dir_rel,
            files: BTreeMap::new(),
        });
        let rec = group.files.entry(file_name).or_default();
        if ev.file_size.is_some() {
            rec.size = ev.file_size;
        }
    }

    if raw_groups.is_empty() {
        return Vec::new();
    }

    // 2) 计算每组对应的候选根 rel_path（先应用已知合集规则，再对同 root 下未规则匹配的目录做父子折叠）
    let mut non_rule_dirs_by_root: HashMap<String, Vec<String>> = HashMap::new();
    for g in raw_groups.values() {
        let parts: Vec<&str> = g.raw_dir_rel.split('\\').collect();
        if collection_reduce_depth(&g.root_label, &parts).is_none() {
            non_rule_dirs_by_root
                .entry(g.root_label.to_lowercase())
                .or_default()
                .push(g.raw_dir_rel.clone());
        }
    }
    for dirs in non_rule_dirs_by_root.values_mut() {
        dirs.sort_by_key(|d| d.len());
    }

    struct RootBucket {
        root_label: String,
        root_path: PathBuf,
        top_dir: String,
        rel_path: String,
        direct_files: BTreeMap<String, FileAccum>,
        all_files: BTreeMap<String, FileAccum>,
        subdirs: HashMap<String, (String, BTreeMap<String, FileAccum>)>,
    }

    let mut root_buckets: HashMap<(String, String), RootBucket> = HashMap::new();

    for g in raw_groups.into_values() {
        let parts: Vec<&str> = g.raw_dir_rel.split('\\').collect();
        let candidate_rel = if let Some(depth) = collection_reduce_depth(&g.root_label, &parts) {
            parts[..depth.min(parts.len())].join("\\")
        } else {
            let list = non_rule_dirs_by_root
                .get(&g.root_label.to_lowercase())
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            // 找最浅的祖先目录（至少保留第 1 层目录）
            list.iter()
                .find(|cand| is_parent_rel(cand, &g.raw_dir_rel))
                .cloned()
                .unwrap_or_else(|| g.raw_dir_rel.clone())
        };

        let cand_parts: Vec<&str> = candidate_rel.split('\\').collect();
        let top_dir = cand_parts[0].to_string();
        let bkey = (g.root_label.to_lowercase(), candidate_rel.to_lowercase());
        let bucket = root_buckets.entry(bkey).or_insert_with(|| RootBucket {
            root_label: g.root_label.clone(),
            root_path: g.root_path.clone(),
            top_dir,
            rel_path: candidate_rel.clone(),
            direct_files: BTreeMap::new(),
            all_files: BTreeMap::new(),
            subdirs: HashMap::new(),
        });

        let is_exact = g.raw_dir_rel.eq_ignore_ascii_case(&candidate_rel);
        for (fname, acc) in g.files {
            if fname != "<目录创建>" {
                let all_entry = bucket.all_files.entry(fname.clone()).or_default();
                if acc.size.is_some() {
                    all_entry.size = acc.size;
                }
            }
            if is_exact {
                if fname != "<目录创建>" {
                    let e = bucket.direct_files.entry(fname).or_default();
                    if acc.size.is_some() {
                        e.size = acc.size;
                    }
                }
            } else {
                let sub_rel = g.raw_dir_rel[candidate_rel.len()..].trim_start_matches('\\').to_string();
                if !sub_rel.is_empty() && fname != "<目录创建>" {
                    let sub_entry = bucket
                        .subdirs
                        .entry(sub_rel.to_lowercase())
                        .or_insert_with(|| (sub_rel.clone(), BTreeMap::new()));
                    let e = sub_entry.1.entry(fname).or_default();
                    if acc.size.is_some() {
                        e.size = acc.size;
                    }
                }
            }
        }
    }

    let mut out: Vec<DetectedUserPathCandidate> = root_buckets
        .into_values()
        .filter(|b| !b.all_files.is_empty() || !b.subdirs.is_empty())
        .map(|b| {
            let full_path = b.root_path.join(&b.rel_path).to_string_lossy().to_string();
            let mut subdirs: Vec<DetectedSubdir> = b
                .subdirs
                .into_values()
                .filter(|(_, files)| !files.is_empty())
                .map(|(sub_rel, files)| {
                    let sub_full = Path::new(&full_path)
                        .join(&sub_rel)
                        .to_string_lossy()
                        .to_string();
                    let file_count = files.len();
                    let total_bytes: u64 = files.values().filter_map(|f| f.size).sum();
                    let log_only = files.keys().all(|name| is_log_only_file(name));
                    let sample_files: Vec<String> = files.keys().take(6).cloned().collect();
                    DetectedSubdir {
                        rel_path: sub_rel,
                        full_path: sub_full,
                        file_count,
                        total_bytes,
                        log_only,
                        sample_files,
                    }
                })
                .collect();

            subdirs.sort_by(|a, b| {
                a.log_only
                    .cmp(&b.log_only)
                    .then_with(|| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()))
            });

            let file_count = b.all_files.len();
            let total_bytes: u64 = b.all_files.values().filter_map(|f| f.size).sum();
            let log_only = !b.all_files.is_empty()
                && b.all_files.keys().all(|name| is_log_only_file(name));
            let sample_files: Vec<String> = b.all_files.keys().take(8).cloned().collect();

            DetectedUserPathCandidate {
                root_label: b.root_label,
                top_dir: b.top_dir,
                rel_path: b.rel_path,
                full_path,
                subdirs,
                file_count,
                total_bytes,
                log_only,
                sample_files,
                detected_at: detected_at.to_string(),
                source: "watch".to_string(),
                engine: None,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        a.log_only
            .cmp(&b.log_only)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()))
    });

    out
}

// ---------------------------------------------------------------------------
// 数据库读写与候选管理
// ---------------------------------------------------------------------------

pub fn start_if_unset_for_db(
    manager: &SaveWatchManager,
    db: &Db,
    version_id: i64,
) -> AppResult<()> {
    let user_path: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT user_path FROM game_versions WHERE id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .ok()
            .flatten())
    })?;
    if user_path
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        return Ok(());
    }
    manager.start_session(version_id);
    Ok(())
}

pub fn load_version_detected(db: &Db, version_id: i64) -> AppResult<VersionDetectedUserPaths> {
    let blacklist = load_blacklist(db)?;
    let (raw_json, checked_at): (String, Option<String>) = db.with(|conn| {
        conn.query_row(
            "SELECT detected_user_paths_json, save_watch_checked_at FROM game_versions WHERE id=?1",
            params![version_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| AppError::VersionNotFound(version_id))
    })?;

    let parsed: Vec<DetectedUserPathCandidate> =
        serde_json::from_str(&raw_json).unwrap_or_default();
    let candidates: Vec<DetectedUserPathCandidate> = parsed
        .into_iter()
        .filter(|c| !matches_blacklist(&c.top_dir, &blacklist))
        .filter(|c| Path::new(&c.full_path).is_dir())
        .collect();

    Ok(VersionDetectedUserPaths {
        version_id,
        checked_at,
        candidates,
    })
}

pub fn known_folders_map() -> HashMap<String, String> {
    #[cfg(windows)]
    {
        resolve_watch_roots()
            .into_iter()
            .map(|(k, p)| (k, p.to_string_lossy().to_string()))
            .collect()
    }
    #[cfg(not(windows))]
    {
        HashMap::new()
    }
}

fn source_rank(source: &str) -> u8 {
    match source {
        "both" => 0,
        "watch" => 1,
        "fingerprint" => 2,
        _ => 3,
    }
}

fn sort_candidates(list: &mut [DetectedUserPathCandidate]) {
    list.sort_by(|a, b| {
        a.log_only
            .cmp(&b.log_only)
            .then_with(|| source_rank(&a.source).cmp(&source_rank(&b.source)))
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()))
    });
}

fn shallow_scan_dir(dir: &Path) -> (usize, u64, bool, Vec<String>) {
    const MAX_FILES: usize = 200;
    let mut stack = vec![dir.to_path_buf()];
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut all_log_only = true;
    let mut sample_files = Vec::new();

    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                file_count += 1;
                total_bytes = total_bytes.saturating_add(meta.len());
                let name = entry.file_name().to_string_lossy().to_string();
                if !is_log_only_file(&name) {
                    all_log_only = false;
                }
                if sample_files.len() < 8 {
                    sample_files.push(name);
                }
                if file_count >= MAX_FILES {
                    return (
                        file_count,
                        total_bytes,
                        file_count > 0 && all_log_only,
                        sample_files,
                    );
                }
            }
        }
    }
    (
        file_count,
        total_bytes,
        file_count > 0 && all_log_only,
        sample_files,
    )
}

/// 将路线一监听候选与路线二引擎指纹结果做交叉验证合并（纯逻辑，仅采纳磁盘已存在目录）。
pub fn merge_watch_and_fingerprint(
    watch_cands: Vec<DetectedUserPathCandidate>,
    outcomes: &[SaveDetectorOutcome],
    blacklist: &[String],
    now: &str,
) -> (Vec<DetectedUserPathCandidate>, Option<String>, bool) {
    let mut engine_name: Option<String> = None;
    let mut save_in_game_dir = false;

    for out in outcomes {
        if engine_name.is_none() {
            if let Some(eng) = out.engine.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                engine_name = Some(eng.to_string());
            }
        }
        if out.save_in_game_dir {
            save_in_game_dir = true;
        }
    }

    let mut map: HashMap<String, DetectedUserPathCandidate> = HashMap::new();
    for item in watch_cands {
        if !matches_blacklist(&item.top_dir, blacklist) && Path::new(&item.full_path).is_dir() {
            map.insert(item.full_path.to_lowercase(), item);
        }
    }

    for out in outcomes {
        let out_engine = out
            .engine
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        for fp in &out.candidates {
            let full_trimmed = fp.full_path.trim();
            if full_trimmed.is_empty() {
                continue;
            }
            let full_path_obj = Path::new(full_trimmed);
            // 选项 A：仅采纳磁盘上已存在的目录
            if !full_path_obj.is_dir() {
                continue;
            }

            let rel_norm = fp.rel_path.replace('/', "\\").trim_matches('\\').to_string();
            let top_dir = fp
                .top_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    rel_norm
                        .split('\\')
                        .next()
                        .unwrap_or_default()
                        .to_string()
                });
            if matches_blacklist(&top_dir, blacklist) {
                continue;
            }

            let key = full_trimmed.to_lowercase();
            if let Some(existing) = map.get_mut(&key) {
                if existing.source == "watch" || existing.source == "both" {
                    existing.source = "both".to_string();
                }
                if existing.engine.is_none() {
                    existing.engine = out_engine.clone();
                }
            } else {
                let (file_count, total_bytes, log_only, sample_files) =
                    shallow_scan_dir(full_path_obj);
                map.insert(
                    key,
                    DetectedUserPathCandidate {
                        root_label: fp.root_label.clone(),
                        top_dir,
                        rel_path: if rel_norm.is_empty() {
                            full_trimmed.to_string()
                        } else {
                            rel_norm
                        },
                        full_path: full_trimmed.to_string(),
                        subdirs: Vec::new(),
                        file_count,
                        total_bytes,
                        log_only,
                        sample_files,
                        detected_at: now.to_string(),
                        source: "fingerprint".to_string(),
                        engine: out_engine.clone(),
                    },
                );
            }
        }
    }

    let mut merged: Vec<DetectedUserPathCandidate> = map.into_values().collect();
    sort_candidates(&mut merged);
    (merged, engine_name, save_in_game_dir)
}

fn join_rel_path(base: &Path, rel: &str) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in rel.replace('\\', "/").split('/') {
        if !seg.is_empty() && seg != "." {
            out.push(seg);
        }
    }
    out
}

/// 解析版本的本地可探测目录 `(version_dir, selected_exe_abs, game_display_name)`。
///
/// 优先使用缓存池副本；否则在仓库在线时解析仓库路径。版本未缓存且仓库离线时返回 `Ok(None)`。
pub fn resolve_version_probe_target(
    db: &Db,
    version_id: i64,
) -> AppResult<Option<(PathBuf, Option<PathBuf>, String)>> {
    let info = db.with(|conn| {
        let (repo_id, rel_root, storage_type, is_offline, ver_rel, game_name): (
            i64,
            String,
            String,
            i64,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT r.id, r.relative_root, r.storage_type, r.is_offline, gv.relative_path, g.display_name
                 FROM game_versions gv
                 JOIN games g ON g.id = gv.game_id
                 JOIN repositories r ON r.id = g.repository_id
                 WHERE gv.id = ?1",
                params![version_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .map_err(|_| AppError::VersionNotFound(version_id))?;

        let cache_rel: Option<String> = conn
            .query_row(
                "SELECT dest_rel FROM cache_entries WHERE version_id=?1 AND status='ok'",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?;

        let exe_rel: Option<String> = conn
            .query_row(
                "SELECT relative_path FROM game_version_executables WHERE version_id=?1 AND is_selected=1 LIMIT 1",
                params![version_id],
                |r| r.get(0),
            )
            .ok();

        let mut stmt = conn.prepare(
            "SELECT kind, path_template, last_ok_at FROM repository_locators WHERE repository_id=?1",
        )?;
        let locators: Vec<RepositoryLocator> = stmt
            .query_map(params![repo_id], |r| {
                Ok(RepositoryLocator {
                    kind: r.get(0)?,
                    path_template: r.get(1)?,
                    last_ok_at: r.get(2)?,
                })
            })?
            .filter_map(|r| r.ok())
            .collect();

        Ok((
            rel_root,
            storage_type,
            is_offline != 0,
            ver_rel,
            game_name,
            cache_rel,
            exe_rel,
            locators,
        ))
    })?;

    let (rel_root, _storage_type, is_offline, ver_rel, game_name, cache_rel, exe_rel, locators) =
        info;

    let version_dir = if let Some(crel) = cache_rel {
        let pool = cache::pool_root(db)?;
        let dir = cache::join_rel(&pool, &crel);
        if dir.is_dir() {
            Some(dir)
        } else {
            None
        }
    } else if !is_offline {
        locator::resolve(&locators).and_then(|(_, root)| {
            let direct = join_rel_path(Path::new(&root), &ver_rel);
            if direct.is_dir() {
                Some(direct)
            } else if !rel_root.trim().is_empty() {
                let with_rel_root = join_rel_path(&join_rel_path(Path::new(&root), &rel_root), &ver_rel);
                if with_rel_root.is_dir() {
                    Some(with_rel_root)
                } else {
                    None
                }
            } else {
                None
            }
        })
    } else {
        None
    };

    let Some(ver_dir) = version_dir else {
        return Ok(None);
    };

    let exe_abs = exe_rel.map(|rel| {
        let prefix = format!("{}/", ver_rel.trim_end_matches('/'));
        let sub = rel
            .replace('\\', "/")
            .strip_prefix(&prefix)
            .map(|s| s.to_string())
            .unwrap_or(rel);
        join_rel_path(&ver_dir, &sub)
    });

    Ok(Some((ver_dir, exe_abs, game_name)))
}

fn persist_candidates_snapshot(
    db: &Db,
    version_id: i64,
    candidates: &[DetectedUserPathCandidate],
    checked_at: Option<&str>,
) -> AppResult<()> {
    let next_json =
        serde_json::to_string(candidates).map_err(|e| AppError::Internal(e.to_string()))?;
    db.with(|conn| {
        if let Some(ts) = checked_at {
            conn.execute(
                "UPDATE game_versions SET detected_user_paths_json=?1, save_watch_checked_at=?2 WHERE id=?3",
                params![next_json, ts, version_id],
            )?;
        } else {
            conn.execute(
                "UPDATE game_versions SET detected_user_paths_json=?1 WHERE id=?2",
                params![next_json, version_id],
            )?;
        }
        Ok(())
    })
}

pub fn probe_version_user_paths(db: &Db, version_id: i64) -> AppResult<UserPathProbeResult> {
    let detected = load_version_detected(db, version_id)?;
    let has_plugins = has_active_save_detectors();
    if !has_plugins {
        let message = if detected.candidates.is_empty() {
            Some("没有检测到可疑目录，可能不存在或没有存档过".to_string())
        } else {
            None
        };
        return Ok(UserPathProbeResult {
            version_id,
            has_detector_plugins: false,
            save_in_game_dir: false,
            engine_name: None,
            repo_offline: false,
            candidates: detected.candidates,
            message,
        });
    }

    let target = resolve_version_probe_target(db, version_id)?;
    let Some((ver_dir, exe_opt, game_name)) = target else {
        let has_watch = !detected.candidates.is_empty();
        return Ok(UserPathProbeResult {
            version_id,
            has_detector_plugins: true,
            save_in_game_dir: false,
            engine_name: None,
            repo_offline: !has_watch,
            candidates: detected.candidates,
            message: if has_watch {
                None
            } else {
                Some("当前版本未缓存且仓库离线，无法进行引擎探测".to_string())
            },
        });
    };

    let known = known_folders_map();
    let outcomes = run_save_detectors(db, &ver_dir, exe_opt.as_deref(), &game_name, &known);
    let blacklist = load_blacklist(db)?;
    let now = Db::now();
    let (merged, engine_name, save_in_game_dir) =
        merge_watch_and_fingerprint(detected.candidates, &outcomes, &blacklist, &now);

    if !merged.is_empty() {
        let _ = persist_candidates_snapshot(db, version_id, &merged, None);
    }

    let message = if !merged.is_empty() {
        None
    } else if save_in_game_dir {
        Some("存档文件位于游戏文件夹中，无需额外配置用户目录".to_string())
    } else {
        Some("没有检测到可疑目录，可能不存在或没有存档过".to_string())
    };

    Ok(UserPathProbeResult {
        version_id,
        has_detector_plugins: true,
        save_in_game_dir,
        engine_name,
        repo_offline: false,
        candidates: merged,
        message,
    })
}

pub fn clear_version_detected(db: &Db, version_id: i64) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE game_versions SET detected_user_paths_json='[]' WHERE id=?1",
            params![version_id],
        )?;
        Ok(())
    })
}

pub fn dismiss_candidate(db: &Db, version_id: i64, full_path: &str) -> AppResult<()> {
    let target_lc = full_path.trim().to_lowercase();
    let raw_json: String = db.with(|conn| {
        conn.query_row(
            "SELECT detected_user_paths_json FROM game_versions WHERE id=?1",
            params![version_id],
            |r| r.get(0),
        )
        .map_err(|_| AppError::VersionNotFound(version_id))
    })?;
    let list: Vec<DetectedUserPathCandidate> =
        serde_json::from_str(&raw_json).unwrap_or_default();
    let filtered: Vec<DetectedUserPathCandidate> = list
        .into_iter()
        .filter(|c| c.full_path.to_lowercase() != target_lc)
        .collect();
    let next_json = serde_json::to_string(&filtered)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    db.with(|conn| {
        conn.execute(
            "UPDATE game_versions SET detected_user_paths_json=?1 WHERE id=?2",
            params![next_json, version_id],
        )?;
        Ok(())
    })
}

pub fn remove_top_dir_from_version(db: &Db, version_id: i64, top_dir: &str) -> AppResult<()> {
    let target_lc = top_dir.trim().to_lowercase();
    let raw_json: String = db.with(|conn| {
        conn.query_row(
            "SELECT detected_user_paths_json FROM game_versions WHERE id=?1",
            params![version_id],
            |r| r.get(0),
        )
        .map_err(|_| AppError::VersionNotFound(version_id))
    })?;
    let list: Vec<DetectedUserPathCandidate> =
        serde_json::from_str(&raw_json).unwrap_or_default();
    let filtered: Vec<DetectedUserPathCandidate> = list
        .into_iter()
        .filter(|c| c.top_dir.to_lowercase() != target_lc)
        .collect();
    let next_json = serde_json::to_string(&filtered)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    db.with(|conn| {
        conn.execute(
            "UPDATE game_versions SET detected_user_paths_json=?1 WHERE id=?2",
            params![next_json, version_id],
        )?;
        Ok(())
    })
}

fn merge_and_persist(
    db: &Db,
    version_id: i64,
    new_candidates: Vec<DetectedUserPathCandidate>,
    checked_at: &str,
) -> AppResult<()> {
    let old_json: String = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT detected_user_paths_json FROM game_versions WHERE id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| "[]".to_string()))
    })?;
    let old_list: Vec<DetectedUserPathCandidate> =
        serde_json::from_str(&old_json).unwrap_or_default();

    let mut merged: HashMap<String, DetectedUserPathCandidate> = HashMap::new();
    for item in old_list {
        if Path::new(&item.full_path).is_dir() {
            merged.insert(item.full_path.to_lowercase(), item);
        }
    }
    for item in new_candidates {
        merged.insert(item.full_path.to_lowercase(), item);
    }

    let mut final_list: Vec<DetectedUserPathCandidate> = merged.into_values().collect();
    final_list.sort_by(|a, b| {
        a.log_only
            .cmp(&b.log_only)
            .then_with(|| b.file_count.cmp(&a.file_count))
            .then_with(|| a.rel_path.to_lowercase().cmp(&b.rel_path.to_lowercase()))
    });

    let next_json = serde_json::to_string(&final_list)
        .map_err(|e| AppError::Internal(e.to_string()))?;
    db.with(|conn| {
        conn.execute(
            "UPDATE game_versions
                SET detected_user_paths_json=?1, save_watch_checked_at=?2
              WHERE id=?3",
            params![next_json, checked_at, version_id],
        )?;
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// 共享监听管理器（Win32 ReadDirectoryChangesW）
// ---------------------------------------------------------------------------

struct WatchRuntime {
    #[cfg(windows)]
    stop_event: isize,
    threads: Vec<JoinHandle<()>>,
}

struct ManagerState {
    sessions: HashMap<i64, Vec<RawWatchEvent>>,
    runtime: Option<WatchRuntime>,
}

pub struct SaveWatchManager {
    state: Arc<Mutex<ManagerState>>,
}

impl Default for SaveWatchManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SaveWatchManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ManagerState {
                sessions: HashMap::new(),
                runtime: None,
            })),
        }
    }

    pub fn start_if_unset(&self, db: &Db, version_id: i64) {
        if let Err(e) = start_if_unset_for_db(self, db, version_id) {
            crate::logger::warn(
                "save_watch",
                &format!("启动监听检查失败 version_id={version_id}: {e}"),
            );
        }
    }

    pub fn start_session(&self, version_id: i64) {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        guard.sessions.entry(version_id).or_default();
        if guard.runtime.is_none() {
            guard.runtime = spawn_watch_runtime(Arc::clone(&self.state));
        }
    }

    pub fn cancel_session(&self, version_id: i64) {
        let runtime_to_stop = {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            guard.sessions.remove(&version_id);
            if guard.sessions.is_empty() {
                guard.runtime.take()
            } else {
                None
            }
        };
        if let Some(rt) = runtime_to_stop {
            stop_watch_runtime(rt);
        }
    }

    pub fn finish_and_persist(&self, db: &Arc<Db>, version_id: i64, run_plugins: bool) {
        let (events, runtime_to_stop) = {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            let events = match guard.sessions.remove(&version_id) {
                Some(ev) => ev,
                None => return,
            };
            let rt = if guard.sessions.is_empty() {
                guard.runtime.take()
            } else {
                None
            };
            (events, rt)
        };

        if let Some(rt) = runtime_to_stop {
            stop_watch_runtime(rt);
        }

        let blacklist = match load_blacklist(db) {
            Ok(b) => b,
            Err(e) => {
                crate::logger::warn("save_watch", &format!("加载黑名单失败：{e}"));
                default_blacklist()
            }
        };
        let now = Db::now();
        let candidates = aggregate_candidates(&events, &blacklist, &now);
        if let Err(e) = merge_and_persist(db, version_id, candidates, &now) {
            crate::logger::warn(
                "save_watch",
                &format!("落盘用户目录检测结果失败 version_id={version_id}: {e}"),
            );
            return;
        }

        if run_plugins && has_active_save_detectors() {
            let db_bg = Arc::clone(db);
            std::thread::spawn(move || {
                let Ok(Some((ver_dir, exe_opt, game_name))) =
                    resolve_version_probe_target(&db_bg, version_id)
                else {
                    return;
                };
                let known = known_folders_map();
                let outcomes =
                    run_save_detectors(&db_bg, &ver_dir, exe_opt.as_deref(), &game_name, &known);
                if outcomes.is_empty() {
                    return;
                }
                let Ok(current) = load_version_detected(&db_bg, version_id) else {
                    return;
                };
                let bl = load_blacklist(&db_bg).unwrap_or_else(|_| default_blacklist());
                let ts = Db::now();
                let (merged, _, _) =
                    merge_watch_and_fingerprint(current.candidates, &outcomes, &bl, &ts);
                let _ = persist_candidates_snapshot(&db_bg, version_id, &merged, Some(&ts));
            });
        }
    }
}

fn push_event_to_sessions(state: &Arc<Mutex<ManagerState>>, ev: RawWatchEvent) {
    let mut guard = match state.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if guard.sessions.is_empty() {
        return;
    }
    for buf in guard.sessions.values_mut() {
        buf.push(ev.clone());
    }
}

// ---------------------------------------------------------------------------
// Win32 底层监听实现
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn guid_from_parts(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> windows_sys::core::GUID {
    windows_sys::core::GUID {
        data1: d1,
        data2: d2,
        data3: d3,
        data4: d4,
    }
}

#[cfg(windows)]
fn known_folder_path(guid: &windows_sys::core::GUID) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    let mut out_ptr: windows_sys::core::PWSTR = std::ptr::null_mut();
    let hr = unsafe { SHGetKnownFolderPath(guid, 0, std::ptr::null_mut(), &mut out_ptr) };
    if hr != 0 || out_ptr.is_null() {
        return None;
    }
    let len = unsafe {
        let mut i = 0usize;
        while *out_ptr.add(i) != 0 {
            i += 1;
        }
        i
    };
    let path_str = unsafe {
        let slice = std::slice::from_raw_parts(out_ptr, len);
        String::from_utf16_lossy(slice)
    };
    unsafe {
        CoTaskMemFree(out_ptr as *const _ as *mut _);
    }
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

#[cfg(windows)]
pub fn resolve_watch_roots() -> Vec<(String, PathBuf)> {
    let specs = [
        (
            "Roaming",
            guid_from_parts(0x3EB685DB, 0x65F9, 0x4CF6, [0xA0, 0x3A, 0xE3, 0xEF, 0x65, 0x72, 0x9F, 0x3D]),
            "APPDATA",
            None,
        ),
        (
            "Local",
            guid_from_parts(0xF1B32785, 0x6FBA, 0x4FCF, [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91]),
            "LOCALAPPDATA",
            None,
        ),
        (
            "LocalLow",
            guid_from_parts(0xA520A1A4, 0x1780, 0x4FF6, [0xBD, 0x18, 0x16, 0x73, 0x43, 0xC5, 0xAF, 0x16]),
            "USERPROFILE",
            Some("AppData\\LocalLow"),
        ),
        (
            "Documents",
            guid_from_parts(0xFDD39AD0, 0x238F, 0x46AF, [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7]),
            "USERPROFILE",
            Some("Documents"),
        ),
        (
            "SavedGames",
            guid_from_parts(0x4C5C32FF, 0xBB9D, 0x43B0, [0xB5, 0xB4, 0x2D, 0x72, 0xE5, 0x4E, 0xAA, 0xA4]),
            "USERPROFILE",
            Some("Saved Games"),
        ),
        (
            "PublicDocuments",
            guid_from_parts(0xED4824AF, 0xDCE4, 0x45A8, [0x81, 0xE2, 0xFC, 0x79, 0x65, 0x08, 0x36, 0x34]),
            "PUBLIC",
            Some("Documents"),
        ),
    ];

    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    for (label, guid, env_key, suffix) in specs {
        let candidate = known_folder_path(&guid).or_else(|| {
            std::env::var_os(env_key).map(|base| {
                let p = PathBuf::from(base);
                if let Some(suf) = suffix {
                    p.join(suf)
                } else {
                    p
                }
            })
        });
        let Some(path) = candidate else { continue };
        if !path.is_dir() {
            continue;
        }
        let norm = path.to_string_lossy().replace('/', "\\").to_lowercase();
        if seen.insert(norm) {
            roots.push((label.to_string(), path));
        }
    }
    roots
}

#[cfg(windows)]
fn spawn_watch_runtime(state: Arc<Mutex<ManagerState>>) -> Option<WatchRuntime> {
    use windows_sys::Win32::System::Threading::CreateEventW;

    let stop_handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if stop_handle.is_null() {
        return None;
    }
    let stop_event = stop_handle as isize;
    let roots = resolve_watch_roots();
    let mut threads = Vec::with_capacity(roots.len());

    for (label, path) in roots {
        let st = Arc::clone(&state);
        let handle = std::thread::spawn(move || {
            watch_dir_worker(&label, &path, stop_event, &st);
        });
        threads.push(handle);
    }

    Some(WatchRuntime {
        stop_event,
        threads,
    })
}

#[cfg(windows)]
fn stop_watch_runtime(rt: WatchRuntime) {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::SetEvent;

    unsafe {
        SetEvent(rt.stop_event as HANDLE);
    }
    for t in rt.threads {
        let _ = t.join();
    }
    unsafe {
        CloseHandle(rt.stop_event as HANDLE);
    }
}

#[cfg(windows)]
fn watch_dir_worker(
    root_label: &str,
    root_path: &Path,
    stop_event_raw: isize,
    state: &Arc<Mutex<ManagerState>>,
) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, ResetEvent, WaitForMultipleObjects, INFINITE,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    let wide_path: Vec<u16> = root_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let dir_handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if dir_handle == INVALID_HANDLE_VALUE || dir_handle.is_null() {
        return;
    }

    let io_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if io_event.is_null() {
        unsafe { CloseHandle(dir_handle) };
        return;
    }

    let stop_event = stop_event_raw as HANDLE;
    let notify_filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;
    let mut buffer = vec![0u8; 64 * 1024];
    let handles = [io_event, stop_event];

    loop {
        unsafe { ResetEvent(io_event) };
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = io_event;
        let mut bytes_returned: u32 = 0;

        let ok = unsafe {
            ReadDirectoryChangesW(
                dir_handle,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                1,
                notify_filter,
                &mut bytes_returned,
                &mut overlapped,
                None,
            )
        };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                break;
            }
        }

        let wait_res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait_res == WAIT_OBJECT_0 + 1 {
            unsafe {
                CancelIoEx(dir_handle, std::ptr::null());
            }
            break;
        }
        if wait_res != WAIT_OBJECT_0 {
            break;
        }

        let mut transferred: u32 = 0;
        let got = unsafe { GetOverlappedResult(dir_handle, &overlapped, &mut transferred, 0) };
        if got == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_OPERATION_ABORTED {
                break;
            }
            break;
        }

        if transferred > 0 {
            let mut offset = 0usize;
            let total = (transferred as usize).min(buffer.len());
            while offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= total {
                let info = unsafe {
                    &*(buffer.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION)
                };
                let name_bytes = info.FileNameLength as usize;
                let name_start = offset + 12;
                if name_start + name_bytes > total {
                    break;
                }
                let u16_slice = unsafe {
                    std::slice::from_raw_parts(
                        buffer.as_ptr().add(name_start) as *const u16,
                        name_bytes / 2,
                    )
                };
                let rel_name = String::from_utf16_lossy(u16_slice);
                let action = info.Action;

                // 过滤已存在目录本身的纯 MODIFY 事件（action == 3）
                let full_path = root_path.join(&rel_name);
                let (is_dir, file_size) = match std::fs::metadata(&full_path) {
                    Ok(meta) => {
                        if meta.is_dir() {
                            (true, None)
                        } else {
                            (false, Some(meta.len()))
                        }
                    }
                    Err(_) => (false, None),
                };

                if !(action == 3 && is_dir) {
                    push_event_to_sessions(
                        state,
                        RawWatchEvent {
                            root_label: root_label.to_string(),
                            root_path: root_path.to_path_buf(),
                            rel_path: rel_name,
                            file_size,
                            is_dir,
                        },
                    );
                }

                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }
    }

    unsafe {
        CloseHandle(io_event);
        CloseHandle(dir_handle);
    }
}

#[cfg(not(windows))]
fn spawn_watch_runtime(_state: Arc<Mutex<ManagerState>>) -> Option<WatchRuntime> {
    Some(WatchRuntime {
        threads: Vec::new(),
    })
}

#[cfg(not(windows))]
fn stop_watch_runtime(_rt: WatchRuntime) {}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blacklist_supports_exact_case_insensitive_and_prefix_wildcard() {
        let bl = vec![
            "com.saku.sakugame".to_string(),
            "MToolClient_*".to_string(),
            "SogouPY*".to_string(),
        ];
        assert!(matches_blacklist("COM.SAKU.SAKUGAME", &bl));
        assert!(matches_blacklist("MToolClient_1798014229", &bl));
        assert!(matches_blacklist("mtoolclient_abc", &bl));
        assert!(matches_blacklist("SogouPY.users", &bl));
        assert!(matches_blacklist("SogouPY", &bl));
        assert!(!matches_blacklist("Playmeow", &bl));
        assert!(!matches_blacklist("すてねこLAB_", &bl));
    }

    #[test]
    fn aggregate_locallow_two_levels_with_subdirs_and_log_only() {
        let root = PathBuf::from(r"C:\Users\Test\AppData\LocalLow");
        let bl = default_blacklist();
        let events = vec![
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root.clone(),
                rel_path: r"すてねこLAB_\DECOY群青の魔女\Player.log".into(),
                file_size: Some(4096),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root.clone(),
                rel_path: r"すてねこLAB_\DECOY群青の魔女\Save\game_auto.sav".into(),
                file_size: Some(65536),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root.clone(),
                rel_path: r"すてねこLAB_\DECOY群青の魔女\com.unity.addressables\catalog.json".into(),
                file_size: Some(1024),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root.clone(),
                rel_path: r"Worknite\Taming the Busty Wraith\Player.log".into(),
                file_size: Some(2048),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root.clone(),
                rel_path: r"Worknite\Taming the Busty Wraith\Player-prev.log".into(),
                file_size: Some(1024),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "LocalLow".into(),
                root_path: root,
                rel_path: r"SogouPY.users\00000001\env.ini".into(),
                file_size: Some(512),
                is_dir: false,
            },
        ];

        let cands = aggregate_candidates(&events, &bl, "2026-12-23T16:00:00Z");
        assert_eq!(cands.len(), 2, "SogouPY.users 应被黑名单过滤");

        assert_eq!(cands[0].rel_path, r"すてねこLAB_\DECOY群青の魔女");
        assert!(!cands[0].log_only);
        assert_eq!(cands[0].subdirs.len(), 2);
        assert_eq!(cands[0].subdirs[0].rel_path, "com.unity.addressables");
        assert_eq!(cands[0].subdirs[1].rel_path, "Save");

        assert_eq!(cands[1].rel_path, r"Worknite\Taming the Busty Wraith");
        assert!(cands[1].log_only, "仅 Player.log / Player-prev.log 应标记 log_only");
    }

    #[test]
    fn aggregate_collection_and_parent_folding_rules() {
        let docs = PathBuf::from(r"C:\Users\Test\Documents");
        let roaming = PathBuf::from(r"C:\Users\Test\AppData\Roaming");
        let events = vec![
            RawWatchEvent {
                root_label: "Documents".into(),
                root_path: docs.clone(),
                rel_path: r"My Games\SomeGame\saves\s1.dat".into(),
                file_size: Some(100),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "Documents".into(),
                root_path: docs,
                rel_path: r"AliceSoft\Rance01\SaveData\01.asd".into(),
                file_size: Some(200),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "Roaming".into(),
                root_path: roaming.clone(),
                rel_path: r"RenPy\MyVN-123\persistent".into(),
                file_size: Some(300),
                is_dir: false,
            },
            RawWatchEvent {
                root_label: "Roaming".into(),
                root_path: roaming,
                rel_path: r"Godot\app_userdata\MyGodot\save.cfg".into(),
                file_size: Some(400),
                is_dir: false,
            },
        ];

        let cands = aggregate_candidates(&events, &[], "2026-12-23T16:00:00Z");
        let rels: Vec<&str> = cands.iter().map(|c| c.rel_path.as_str()).collect();
        assert!(rels.contains(&r"My Games\SomeGame"));
        assert!(rels.contains(&r"RenPy\MyVN-123"));
        assert!(rels.contains(&r"Godot\app_userdata\MyGodot"));
        assert!(rels.contains(&r"AliceSoft\Rance01\SaveData"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_read_directory_changes_captures_unicode_and_filters_blacklist() {
        let temp_root = std::env::temp_dir().join(format!(
            "sakugame_save_watch_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_root);
        std::fs::create_dir_all(&temp_root).unwrap();

        let state = Arc::new(Mutex::new(ManagerState {
            sessions: HashMap::from([(1i64, Vec::new())]),
            runtime: None,
        }));

        use windows_sys::Win32::System::Threading::CreateEventW;
        let stop_handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!stop_handle.is_null());
        let stop_event = stop_handle as isize;
        let st_clone = Arc::clone(&state);
        let root_clone = temp_root.clone();
        let worker = std::thread::spawn(move || {
            watch_dir_worker("LocalLow", &root_clone, stop_event, &st_clone);
        });

        std::thread::sleep(std::time::Duration::from_millis(150));

        let jp_dir = temp_root.join("アリスソフト").join("ランス01");
        std::fs::create_dir_all(&jp_dir).unwrap();
        std::fs::write(jp_dir.join("save01_データ.dat"), b"SAKU_TEST_SAVE").unwrap();

        let noise_dir = temp_root.join("Tencent").join("cache");
        std::fs::create_dir_all(&noise_dir).unwrap();
        std::fs::write(noise_dir.join("tmp.bin"), b"noise").unwrap();

        std::thread::sleep(std::time::Duration::from_millis(350));

        stop_watch_runtime(WatchRuntime {
            stop_event,
            threads: vec![worker],
        });

        let events = state.lock().unwrap().sessions.remove(&1).unwrap_or_default();
        let cands = aggregate_candidates(&events, &default_blacklist(), "2026-12-23T16:00:00Z");
        let _ = std::fs::remove_dir_all(&temp_root);

        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].rel_path, r"アリスソフト\ランス01");
        assert!(cands[0].sample_files.iter().any(|f| f == "save01_データ.dat"));
    }

    #[test]
    fn probe_version_user_paths_handles_empty_and_existing_candidates() {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_probe_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let save_dir = dir.join("Playmeow").join("TestGame");
        std::fs::create_dir_all(&save_dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(id, name, relative_root, created_at) VALUES(1,'R','','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at)
                 VALUES(1,1,'G','standard','G',0,'ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO game_versions(id, game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at)
                 VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // 1) 无候选时返回固定提示文案
        let empty = probe_version_user_paths(&db, 1).unwrap();
        assert!(!empty.has_detector_plugins);
        assert!(!empty.save_in_game_dir);
        assert!(empty.candidates.is_empty());
        assert_eq!(
            empty.message.as_deref(),
            Some("没有检测到可疑目录，可能不存在或没有存档过")
        );

        // 2) 有候选且目录存在时返回候选，message 为 None
        let cand = DetectedUserPathCandidate {
            root_label: "LocalLow".to_string(),
            top_dir: "Playmeow".to_string(),
            rel_path: r"Playmeow\TestGame".to_string(),
            full_path: save_dir.to_string_lossy().to_string(),
            subdirs: Vec::new(),
            file_count: 2,
            total_bytes: 1024,
            log_only: false,
            sample_files: vec!["save.dat".to_string()],
            detected_at: "2026-12-23T17:00:00Z".to_string(),
            source: "watch".to_string(),
            engine: None,
        };
        let json = serde_json::to_string(&vec![cand]).unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET detected_user_paths_json=?1 WHERE id=1",
                params![json],
            )?;
            Ok(())
        })
        .unwrap();

        let hit = probe_version_user_paths(&db, 1).unwrap();
        assert_eq!(hit.candidates.len(), 1);
        assert_eq!(hit.candidates[0].source, "watch");
        assert!(hit.message.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_watch_and_fingerprint_handles_both_log_only_and_missing_dirs() {
        use crate::plugins::SaveDetectorCandidate;

        let dir = std::env::temp_dir().join(format!(
            "sakugame_merge_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let save_dir = dir.join("StudioA").join("GameSave");
        let log_dir = dir.join("StudioB").join("LogOnlyGame");
        let fp_only_dir = dir.join("StudioC").join("FpOnlyGame");
        let missing_dir = dir.join("StudioD").join("NotCreatedYet");
        std::fs::create_dir_all(&save_dir).unwrap();
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::create_dir_all(&fp_only_dir).unwrap();
        std::fs::write(save_dir.join("save01.dat"), b"save").unwrap();
        std::fs::write(log_dir.join("Player.log"), b"log").unwrap();
        std::fs::write(fp_only_dir.join("sys.dat"), b"fp").unwrap();

        let watch_cands = vec![
            DetectedUserPathCandidate {
                root_label: "LocalLow".into(),
                top_dir: "StudioA".into(),
                rel_path: r"StudioA\GameSave".into(),
                full_path: save_dir.to_string_lossy().to_string(),
                subdirs: Vec::new(),
                file_count: 1,
                total_bytes: 4,
                log_only: false,
                sample_files: vec!["save01.dat".into()],
                detected_at: "2026-12-23T18:00:00Z".into(),
                source: "watch".into(),
                engine: None,
            },
            DetectedUserPathCandidate {
                root_label: "LocalLow".into(),
                top_dir: "StudioB".into(),
                rel_path: r"StudioB\LogOnlyGame".into(),
                full_path: log_dir.to_string_lossy().to_string(),
                subdirs: Vec::new(),
                file_count: 1,
                total_bytes: 3,
                log_only: true,
                sample_files: vec!["Player.log".into()],
                detected_at: "2026-12-23T18:00:00Z".into(),
                source: "watch".into(),
                engine: None,
            },
        ];

        let outcomes = vec![SaveDetectorOutcome {
            engine: Some("Unity".into()),
            save_in_game_dir: true,
            candidates: vec![
                SaveDetectorCandidate {
                    root_label: "LocalLow".into(),
                    top_dir: Some("StudioA".into()),
                    rel_path: r"StudioA\GameSave".into(),
                    full_path: save_dir.to_string_lossy().to_string(),
                    exists: true,
                    reason: None,
                },
                SaveDetectorCandidate {
                    root_label: "LocalLow".into(),
                    top_dir: Some("StudioB".into()),
                    rel_path: r"StudioB\LogOnlyGame".into(),
                    full_path: log_dir.to_string_lossy().to_string(),
                    exists: true,
                    reason: None,
                },
                SaveDetectorCandidate {
                    root_label: "LocalLow".into(),
                    top_dir: Some("StudioC".into()),
                    rel_path: r"StudioC\FpOnlyGame".into(),
                    full_path: fp_only_dir.to_string_lossy().to_string(),
                    exists: true,
                    reason: None,
                },
                SaveDetectorCandidate {
                    root_label: "LocalLow".into(),
                    top_dir: Some("StudioD".into()),
                    rel_path: r"StudioD\NotCreatedYet".into(),
                    full_path: missing_dir.to_string_lossy().to_string(),
                    exists: false,
                    reason: None,
                },
            ],
        }];

        let (merged, eng, in_game) =
            merge_watch_and_fingerprint(watch_cands, &outcomes, &[], "2026-12-23T18:05:00Z");
        assert_eq!(eng.as_deref(), Some("Unity"));
        assert!(in_game);
        assert_eq!(merged.len(), 3, "不存在于磁盘的 NotCreatedYet 应被过滤");

        assert_eq!(merged[0].rel_path, r"StudioA\GameSave");
        assert_eq!(merged[0].source, "both");
        assert!(!merged[0].log_only);

        assert_eq!(merged[1].rel_path, r"StudioC\FpOnlyGame");
        assert_eq!(merged[1].source, "fingerprint");
        assert!(!merged[1].log_only);

        assert_eq!(merged[2].rel_path, r"StudioB\LogOnlyGame");
        assert_eq!(merged[2].source, "both");
        assert!(merged[2].log_only, "双命中时仍须保留纯日志降权");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_version_probe_target_hits_cache_and_online_repo() {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_probe_target_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let pool_dir = dir.join("pool");
        let cached_ver = pool_dir.join("R01").join("St4327690").join("Ver1");
        let repo_dir = dir.join("repo");
        let repo_ver = repo_dir.join("St9999999").join("Ver1");
        std::fs::create_dir_all(&cached_ver).unwrap();
        std::fs::create_dir_all(&repo_ver).unwrap();

        let db = Db::open(&dir.join("test.db")).unwrap();
        std::fs::create_dir_all(&pool_dir).unwrap();
        db.set_setting("cache_pool_root", &pool_dir.to_string_lossy()).unwrap();

        db.with(|c| {
            c.execute(
                "INSERT INTO repositories(id, name, relative_root, created_at) VALUES(1,'NAS','Game','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO repository_locators(repository_id, kind, path_template) VALUES(1,'drive',?1)",
                params![repo_dir.to_string_lossy().to_string()],
            )?;
            c.execute(
                "INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at)
                 VALUES(1,1,'St4327690','standard','St4327690',0,'ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at)
                 VALUES(2,1,'St9999999','standard','St9999999',0,'ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO game_versions(id, game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at)
                 VALUES(1,1,'St4327690/Ver1','Ver1','Ver1','folder',0,'scan','ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO game_versions(id, game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at)
                 VALUES(2,2,'St9999999/Ver1','Ver1','Ver1','folder',0,'scan','ok','x','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no, dest_rel, size_bytes, file_count, status, created_at)
                 VALUES(1,1,1,'R01','R01/St4327690/Ver1',10,1,'ok','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        let (hit_cache, _, _) = resolve_version_probe_target(&db, 1)
            .unwrap()
            .expect("已缓存版本应命中缓存池 dest_rel");
        assert_eq!(hit_cache, cached_ver);

        let (hit_repo, _, _) = resolve_version_probe_target(&db, 2)
            .unwrap()
            .expect("未缓存但仓库在线时应命中 locator 仓库目录");
        assert_eq!(hit_repo, repo_ver);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blacklist_legacy_migration_and_crud_preserves_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_sw_bl_mig_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("test.db")).unwrap();

        // 模拟旧格式 Vec<String>
        db.set_setting(
            "save_watch_blacklist",
            r#"["Microsoft","CustomNoise","MToolClient_*"]"#,
        )
        .unwrap();

        let migrated = load_blacklist_entries(&db).unwrap();
        assert_eq!(migrated.len(), 3);
        assert_eq!(migrated[0].pattern, "Microsoft");
        assert_eq!(migrated[0].source, "default");
        assert!(!migrated[0].added_at.is_empty());
        assert_eq!(migrated[1].pattern, "CustomNoise");
        assert_eq!(migrated[1].source, "user");
        assert_eq!(migrated[2].source, "default");

        // 已持久化为新格式
        let raw_after = db.get_setting("save_watch_blacklist").unwrap().unwrap();
        assert!(raw_after.contains("\"source\""));

        // 缺失 added_at 的新格式条目会自动补全
        db.set_setting(
            "save_watch_blacklist",
            r#"[{"pattern":"Microsoft","source":"default","added_at":""}]"#,
        )
        .unwrap();
        let patched = load_blacklist_entries(&db).unwrap();
        assert_eq!(patched.len(), 1);
        assert!(!patched[0].added_at.is_empty());

        // 删除默认项后重新添加同名项，应归为 user
        let after_rm = remove_blacklist_pattern(&db, "microsoft").unwrap();
        assert!(after_rm.is_empty());
        let after_readd = add_blacklist_pattern(&db, "Microsoft").unwrap();
        assert_eq!(after_readd.len(), 1);
        assert_eq!(after_readd[0].source, "user");

        // ensure_blacklist_pattern_user 对已存在项保留原 source/added_at
        let ensured_dup = ensure_blacklist_pattern_user(&db, "microsoft").unwrap();
        assert_eq!(ensured_dup.len(), 1);
        assert_eq!(ensured_dup[0].added_at, after_readd[0].added_at);

        // 重置恢复默认
        let reset = reset_blacklist_entries(&db).unwrap();
        assert!(!reset.is_empty());
        assert!(reset.iter().all(|e| e.source == "default"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
