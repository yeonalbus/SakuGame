//! 变更组：注入 / 检测 / 存储（含 `.waiting` 回写包与崩溃恢复）。
//! 依据：DSPlans/Specs/MVPv2.1技术规格.md §6 / §7 / §8

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};
use tauri::{AppHandle, Emitter};

use crate::anchor::{self, ALTER_DIR, BG_DIR, UD_DIR};
use crate::cache::{self, join_rel};
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::hdd_writer;
use crate::models::{
    AlterRef, AlterSummary, CandidateFile, ManifestFile, TransferProgressEvent, TransferStatus,
    WritebackCandidates, WritebackManifest,
};
use crate::scanner::extend_path;

/// 回写包目录（与 v2 的 `.staging` 同级）
pub const WAITING_DIR: &str = ".waiting";
pub const MANIFEST_FILE: &str = "manifest.json";
const MANIFEST_SCHEMA: i64 = 1;

/// 用户路径未入库文件的逐项列出上限：超过则只列「自基线变动过」的，避免弹窗被整包文件压垮
const UD_FULL_LIMIT_FILES: usize = 5000;
const UD_FULL_LIMIT_BYTES: i64 = 512 << 20; // 512 MiB

// ---------------------------------------------------------------------------
// 通用工具
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ScannedFile {
    /// 相对根，`/` 分隔
    pub rel_path: String,
    pub size_bytes: i64,
    pub mtime_ms: i64,
}

/// 递归列举文件；`exclude_top` 排除顶层同名目录（用于排除 `SakuAlter`）
pub fn scan_files(root: &Path, exclude_top: Option<&str>) -> AppResult<Vec<ScannedFile>> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return Ok(out);
    }
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(extend_path(&dir)) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            // v0.8.0：入库 / 回写临时目录（.SakuMoving_*）永不进入基线与变更检测
            if name.to_ascii_lowercase().starts_with(".sakumoving_") {
                continue;
            }
            if rel.is_empty() {
                if let Some(ex) = exclude_top {
                    if name.eq_ignore_ascii_case(ex) {
                        continue;
                    }
                }
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                stack.push((entry.path(), child_rel));
            } else {
                out.push(ScannedFile {
                    rel_path: child_rel,
                    size_bytes: meta.len() as i64,
                    mtime_ms: mtime_ms(&meta),
                });
            }
        }
    }
    Ok(out)
}

fn mtime_ms(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn copy_one(src: &Path, dst: &Path) -> AppResult<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(extend_path(parent))?;
    }
    std::fs::copy(extend_path(src), extend_path(dst))?;
    Ok(())
}

/// 用户路径状态：ok / unset / unreachable
pub fn user_path_state(user_path: Option<&str>) -> &'static str {
    match user_path {
        None => "unset",
        Some(p) if p.trim().is_empty() => "unset",
        Some(p) => {
            if Path::new(p).is_dir() {
                "ok"
            } else {
                "unreachable"
            }
        }
    }
}

pub fn load_user_path(db: &Db, version_id: i64) -> AppResult<Option<String>> {
    db.with(|conn| {
        let v: Option<Option<String>> = conn
            .query_row(
                "SELECT user_path FROM game_versions WHERE id=?1",
                params![version_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.flatten().filter(|s| !s.trim().is_empty()))
    })
}

// ---------------------------------------------------------------------------
// 注入（pull 完成后）
// ---------------------------------------------------------------------------

pub struct InjectOutcome {
    pub bg_files: i64,
    pub ud_files: i64,
    pub ud_state: &'static str,
}

/// 从 SakuAlter 提取 BG/UD 覆盖到版本层根与用户路径，并记录变更组文件 hash。
/// `SakuAlter` 不存在 → 直接跳过（不创建）。
pub fn inject(
    db: &Db,
    version_id: i64,
    version_root: &Path,
    user_path: Option<&str>,
) -> AppResult<InjectOutcome> {
    let alter = anchor::alter_dir(version_root);
    let mut outcome = InjectOutcome {
        bg_files: 0,
        ud_files: 0,
        ud_state: "unset",
    };
    if !alter.is_dir() {
        return Ok(outcome);
    }

    let bg = alter.join(BG_DIR);
    for f in scan_files(&bg, None)? {
        let src = join_rel(&bg, &f.rel_path);
        let dst = join_rel(version_root, &f.rel_path);
        copy_one(&src, &dst)?;
        let hash = anchor::hash_file(&src)?;
        upsert_alter_file(db, version_id, "bg", &f.rel_path, f.size_bytes, &hash)?;
        outcome.bg_files += 1;
    }

    let state = user_path_state(user_path);
    outcome.ud_state = state;
    if state == "ok" {
        let upath = Path::new(user_path.unwrap_or_default());
        let ud = alter.join(UD_DIR);
        for f in scan_files(&ud, None)? {
            let src = join_rel(&ud, &f.rel_path);
            let dst = join_rel(upath, &f.rel_path);
            copy_one(&src, &dst)?;
            let hash = anchor::hash_file(&src)?;
            upsert_alter_file(db, version_id, "ud", &f.rel_path, f.size_bytes, &hash)?;
            outcome.ud_files += 1;
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// 基线（注入完毕后）
// ---------------------------------------------------------------------------

/// 记录 mtime 基线（整体覆盖写）。返回 (bg 文件数, ud 文件数)。
pub fn record_baseline(
    db: &Db,
    version_id: i64,
    version_root: &Path,
    user_path: Option<&str>,
) -> AppResult<(i64, i64)> {
    let bg_files = scan_files(version_root, Some(ALTER_DIR))?;
    let ud_files = if user_path_state(user_path) == "ok" {
        scan_files(Path::new(user_path.unwrap_or_default()), None)?
    } else {
        Vec::new()
    };

    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM mtime_baseline WHERE version_id=?1",
            params![version_id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mtime_baseline(version_id, scope, rel_path, size_bytes, mtime_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for f in &bg_files {
                stmt.execute(params![version_id, "bg", f.rel_path, f.size_bytes, f.mtime_ms])?;
            }
            for f in &ud_files {
                stmt.execute(params![version_id, "ud", f.rel_path, f.size_bytes, f.mtime_ms])?;
            }
        }
        tx.commit()?;
        Ok(())
    })?;
    Ok((bg_files.len() as i64, ud_files.len() as i64))
}

// ---------------------------------------------------------------------------
// 变更组 / 基线读写
// ---------------------------------------------------------------------------

fn upsert_alter_file(
    db: &Db,
    version_id: i64,
    scope: &str,
    rel_path: &str,
    size_bytes: i64,
    hash: &str,
) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "INSERT INTO alter_files(version_id, scope, rel_path, size_bytes, hash, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(version_id, scope, rel_path) DO UPDATE SET
                size_bytes=excluded.size_bytes, hash=excluded.hash, updated_at=excluded.updated_at",
            params![version_id, scope, rel_path, size_bytes, hash, Db::now()],
        )?;
        Ok(())
    })
}

pub struct AlterRow {
    pub scope: String,
    pub rel_path: String,
    pub size_bytes: i64,
    pub hash: String,
}

fn load_alter_files(db: &Db, version_id: i64) -> AppResult<Vec<AlterRow>> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT scope, rel_path, size_bytes, hash FROM alter_files
             WHERE version_id=?1 ORDER BY scope, rel_path",
        )?;
        let it = stmt.query_map(params![version_id], |r| {
            Ok(AlterRow {
                scope: r.get(0)?,
                rel_path: r.get(1)?,
                size_bytes: r.get(2)?,
                hash: r.get(3)?,
            })
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })
}

type BaselineMap = HashMap<(String, String), (i64, i64)>;

fn load_baseline(db: &Db, version_id: i64) -> AppResult<BaselineMap> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT scope, rel_path, size_bytes, mtime_ms FROM mtime_baseline WHERE version_id=?1",
        )?;
        let it = stmt.query_map(params![version_id], |r| {
            Ok((
                (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                (r.get::<_, i64>(2)?, r.get::<_, i64>(3)?),
            ))
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })
}

// ---------------------------------------------------------------------------
// 检测（移出缓存前）
// ---------------------------------------------------------------------------

/// 递归扫描当前缓存池版本层根与用户路径，与变更组记录 / mtime 基线比对，产出候选集合。
pub fn detect(db: &Db, version_id: i64) -> AppResult<WritebackCandidates> {
    detect_with_options(db, version_id, false)
}

/// 同 `detect`，当 `allow_missing_bg == true` 且缓存池目录彻底丢失时，
/// 降级为仅检测外部用户目录（UD）变动（跳过 BG 扫描与 deleted 误报）。
pub fn detect_with_options(
    db: &Db,
    version_id: i64,
    allow_missing_bg: bool,
) -> AppResult<WritebackCandidates> {
    let meta = cache::load_version_meta(db, version_id)?;
    let (version_root, bg_missing) = match cache::resolve_cache_version_root(db, version_id)? {
        cache::CacheDirResolution::NotCached => {
            return Err(AppError::InvalidInput("该版本不在缓存池中，无法移出".into()));
        }
        cache::CacheDirResolution::Found { root, .. } => (Some(root), false),
        cache::CacheDirResolution::Missing { .. } => {
            if !allow_missing_bg {
                return Err(AppError::CacheDirMissing);
            }
            (None, true)
        }
    };

    let user_path = load_user_path(db, version_id)?;
    let up_state = user_path_state(user_path.as_deref());
    let alter_rows = load_alter_files(db, version_id)?;
    let baseline = load_baseline(db, version_id)?;
    let alter_ready = !alter_rows.is_empty();
    // 基线按 scope 分开判：BG 缺基线时不做全量比对（否则整个游戏几十 GB 全被判变动）；
    // UD 缺基线且路径可用时，当前用户目录全部文件按「新增」进候选（方案：未配置→配置必定全失配）
    let bg_baseline_ready = baseline.keys().any(|(scope, _)| scope == "bg");
    let ud_baseline_ready = baseline.keys().any(|(scope, _)| scope == "ud");
    let baseline_ready = bg_baseline_ready;

    let bg_now = match version_root.as_deref() {
        Some(root) => scan_files(root, Some(ALTER_DIR))?,
        None => Vec::new(),
    };
    let ud_now = if up_state == "ok" {
        scan_files(Path::new(user_path.as_deref().unwrap_or_default()), None)?
    } else {
        Vec::new()
    };

    let mut map: HashMap<(String, String), CandidateFile> = HashMap::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();

    // 变更组指纹索引（决定「已入库 / 未入库」）
    let alter_map: HashMap<(String, String), String> = alter_rows
        .iter()
        .map(|r| ((r.scope.clone(), r.rel_path.clone()), r.hash.clone()))
        .collect();

    // 1) 已入库文件：hash 严格口径（内容变了 → required，必须回写）
    for row in &alter_rows {
        // 本体目录已丢失时跳过 BG，避免把所有已入库 BG 误报为 deleted
        if bg_missing && row.scope == "bg" {
            continue;
        }
        // 用户路径不可达时跳过 UD，避免全量误报为删除
        if row.scope == "ud" && up_state != "ok" {
            continue;
        }
        let current = find_file(&bg_now, &ud_now, &row.scope, &row.rel_path);
        match current {
            Some(f) => {
                let base_root = version_root.as_deref().unwrap_or_else(|| Path::new(""));
                let path = current_path(
                    base_root,
                    user_path.as_deref(),
                    &row.scope,
                    &row.rel_path,
                );
                let hash = anchor::hash_file(&path)?;
                if hash != row.hash {
                    let entry = map
                        .entry((row.scope.clone(), row.rel_path.clone()))
                        .or_insert_with(|| candidate_from(f, &row.scope, &row.rel_path));
                    push_reason(entry, "hash");
                    entry.required = true;
                }
            }
            None => deleted.push(format!("{}:{}", row.scope, row.rel_path)),
        }
    }

    // 2) 游戏本体：mtime 基线门槛。本体一定存在于 HDD，未变的文件不回写也不必列出。
    //    已入库文件已在 1) 用 hash 判定，这里只看「未入库」的当前文件。
    if bg_baseline_ready && !bg_missing {
        let bg_alter: HashSet<&str> = alter_rows
            .iter()
            .filter(|r| r.scope == "bg")
            .map(|r| r.rel_path.as_str())
            .collect();
        for f in &bg_now {
            if bg_alter.contains(f.rel_path.as_str()) {
                continue;
            }
            let key = ("bg".to_string(), f.rel_path.clone());
            let listed = match baseline.get(&key) {
                None => true, // 基线里没有 → 新增
                Some((b_size, b_mtime)) => f.size_bytes != *b_size || f.mtime_ms != *b_mtime,
            };
            if listed {
                let entry = map
                    .entry(key)
                    .or_insert_with(|| candidate_from(f, "bg", &f.rel_path));
                push_reason(entry, "mtime");
            }
        }
        // 基线里已删除、且不在变更组的 BG 文件
        for (scope, rel) in baseline.keys() {
            if scope != "bg" || alter_map.contains_key(&(scope.clone(), rel.clone())) {
                continue;
            }
            if find_file(&bg_now, &ud_now, scope, rel).is_none() {
                deleted.push(format!("{scope}:{rel}"));
            }
        }
    }
    // 无 bg 基线（旧缓存）→ 不列 BG，前端按 baseline_ready=false 给警告

    // 3) 用户路径：按「是否入库」判断。UD 不一定在 HDD 的版本目录里，
    //    因此 SakuAlter/UD 中还没有的文件一律列出（与 mtime 是否变化无关）。
    if up_state == "ok" {
        let ud_alter: HashSet<&str> = alter_rows
            .iter()
            .filter(|r| r.scope == "ud")
            .map(|r| r.rel_path.as_str())
            .collect();
        let ud_missing: Vec<&ScannedFile> = ud_now
            .iter()
            .filter(|f| !ud_alter.contains(f.rel_path.as_str()))
            .collect();
        let ud_missing_bytes: i64 = ud_missing.iter().map(|f| f.size_bytes).sum();
        let ud_overflow =
            ud_missing.len() > UD_FULL_LIMIT_FILES || ud_missing_bytes > UD_FULL_LIMIT_BYTES;

        for f in &ud_missing {
            let changed = mtime_changed(f, &baseline, "ud");
            if ud_overflow && !changed {
                continue; // 超量保护：只列自基线变动过的
            }
            let entry = map
                .entry(("ud".to_string(), f.rel_path.clone()))
                .or_insert_with(|| candidate_from(f, "ud", &f.rel_path));
            push_reason(entry, "new");
            if changed {
                push_reason(entry, "mtime");
            }
        }
        if ud_overflow {
            hidden.push(format!(
                "用户路径有 {} 个未入库文件（{}），超过逐项列出上限，已只显示自基线变动过的",
                ud_missing.len(),
                human_bytes(ud_missing_bytes)
            ));
        }
        // 相对 ud 基线已删除、且不在变更组的文件
        if ud_baseline_ready {
            for (scope, rel) in baseline.keys() {
                if scope != "ud" || alter_map.contains_key(&(scope.clone(), rel.clone())) {
                    continue;
                }
                if find_file(&bg_now, &ud_now, scope, rel).is_none() {
                    deleted.push(format!("{scope}:{rel}"));
                }
            }
        }
    }

    let mut files: Vec<CandidateFile> = map.into_values().collect();
    files.sort_by(|a, b| {
        a.scope
            .cmp(&b.scope)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    deleted.sort();
    deleted.dedup();

    Ok(WritebackCandidates {
        version_id,
        game_name: meta.game_name,
        version_label: meta.version_label,
        files,
        deleted,
        user_path: user_path.clone(),
        user_path_state: up_state.to_string(),
        baseline_ready,
        alter_ready,
        hidden_note: if hidden.is_empty() {
            None
        } else {
            Some(hidden.join("；"))
        },
        keep_cache: false,
        bg_missing,
    })
}

fn push_reason(entry: &mut CandidateFile, reason: &str) {
    if !entry.reason.iter().any(|r| r == reason) {
        entry.reason.push(reason.to_string());
    }
}

/// 相对基线的变动（无基线记录视为新增 → true）
fn mtime_changed(f: &ScannedFile, baseline: &BaselineMap, scope: &str) -> bool {
    match baseline.get(&(scope.to_string(), f.rel_path.clone())) {
        None => true,
        Some((b_size, b_mtime)) => f.size_bytes != *b_size || f.mtime_ms != *b_mtime,
    }
}

fn human_bytes(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn find_file<'a>(
    bg_now: &'a [ScannedFile],
    ud_now: &'a [ScannedFile],
    scope: &str,
    rel: &str,
) -> Option<&'a ScannedFile> {
    if scope == "bg" {
        bg_now.iter().find(|f| f.rel_path == rel)
    } else {
        ud_now.iter().find(|f| f.rel_path == rel)
    }
}

fn current_path(
    version_root: &Path,
    user_path: Option<&str>,
    scope: &str,
    rel: &str,
) -> PathBuf {
    if scope == "bg" {
        join_rel(version_root, rel)
    } else {
        join_rel(Path::new(user_path.unwrap_or_default()), rel)
    }
}

fn candidate_from(f: &ScannedFile, scope: &str, rel: &str) -> CandidateFile {
    CandidateFile {
        scope: scope.to_string(),
        rel_path: rel.to_string(),
        size_bytes: f.size_bytes,
        mtime_ms: f.mtime_ms,
        reason: Vec::new(),
        required: false,
    }
}

// ---------------------------------------------------------------------------
// 回写包（.waiting）
// ---------------------------------------------------------------------------

pub fn waiting_root(pool: &Path) -> PathBuf {
    pool.join(WAITING_DIR)
}

pub fn waiting_dir(pool: &Path, task_id: i64) -> PathBuf {
    waiting_root(pool).join(task_id.to_string())
}

/// 检测完成后落盘「候选 + 空选择」，供确认与崩溃留痕
pub fn save_plan(db: &Db, task_id: i64, version_id: i64, candidates: &WritebackCandidates) -> AppResult<()> {
    let json = serde_json::to_string(candidates)
        .map_err(|e| AppError::Internal(format!("序列化候选失败: {e}")))?;
    db.with(|conn| {
        conn.execute(
            "INSERT INTO writeback_packages(task_id, version_id, stage, manifest, created_at, updated_at)
             VALUES(?1, ?2, 'detected', ?3, ?4, ?4)
             ON CONFLICT(task_id) DO UPDATE SET manifest=excluded.manifest, stage='detected',
                updated_at=excluded.updated_at",
            params![task_id, version_id, json, Db::now()],
        )?;
        Ok(())
    })
}

/// 读取已落盘的检测候选（供 IPC 展示；不重扫）
pub fn plan_view(db: &Db, task_id: i64) -> AppResult<WritebackCandidates> {
    let mut plan = load_plan(db, task_id)?.ok_or_else(|| {
        AppError::WritebackNotConfirmable("尚未完成检测，请稍候或重新发起回写".into())
    })?;
    let keep_cache: i64 = db
        .with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT keep_cache FROM transfer_tasks WHERE id=?1",
                    params![task_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0))
        })?;
    plan.keep_cache = keep_cache != 0;
    Ok(plan)
}

fn load_plan(db: &Db, task_id: i64) -> AppResult<Option<WritebackCandidates>> {
    let raw: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT manifest FROM writeback_packages WHERE task_id=?1 AND stage='detected'",
                params![task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    })?;
    match raw {
        None => Ok(None),
        Some(s) => serde_json::from_str::<WritebackCandidates>(&s)
            .map(Some)
            .map_err(|e| AppError::Internal(format!("回写候选反序列化失败: {e}"))),
    }
}

/// 确认回写：校验勾选（必须包含全部 required），落选择集，任务回到队列
pub fn confirm(db: &Db, task_id: i64, selection: &[AlterRef]) -> AppResult<()> {
    let plan = load_plan(db, task_id)?.ok_or_else(|| {
        AppError::WritebackNotConfirmable("找不到待确认的检测结果，请重新移出缓存".into())
    })?;

    let mut picked: Vec<&CandidateFile> = Vec::new();
    for sel in selection {
        let hit = plan
            .files
            .iter()
            .find(|f| f.scope == sel.scope && f.rel_path == sel.rel_path)
            .ok_or_else(|| {
                AppError::InvalidInput(format!("文件不在候选列表中: {}:{}", sel.scope, sel.rel_path))
            })?;
        if !picked.iter().any(|p| p.scope == hit.scope && p.rel_path == hit.rel_path) {
            picked.push(hit);
        }
    }
    // required 必须全选（缺失则补上，前端理应已勾选）
    for f in plan.files.iter().filter(|f| f.required) {
        if !picked.iter().any(|p| p.scope == f.scope && p.rel_path == f.rel_path) {
            picked.push(f);
        }
    }

    let total_files = picked.len() as i64;
    let total_bytes: i64 = picked.iter().map(|f| f.size_bytes).sum();
    // 确认后按实际选中文件数重新定档（检测阶段用的是全游戏基线规模，偏保守）
    let concurrency = crate::transfer::pick_concurrency(total_files);
    let manifest = build_manifest(&plan, &picked)?;
    let json = serde_json::to_string(&manifest)
        .map_err(|e| AppError::Internal(format!("序列化回写清单失败: {e}")))?;

    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE writeback_packages SET stage='confirmed', manifest=?1, updated_at=?2
             WHERE task_id=?3",
            params![json, Db::now(), task_id],
        )?;
        tx.execute(
            "UPDATE transfer_tasks SET status='queued', stage='extract', total_bytes=?1,
                total_files=?2, concurrency=?3, written_bytes=0, written_files=0, updated_at=?4
             WHERE id=?5 AND status='waiting_confirm'",
            params![total_bytes, total_files, concurrency, Db::now(), task_id],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

fn build_manifest(plan: &WritebackCandidates, picked: &[&CandidateFile]) -> AppResult<WritebackManifest> {
    let mut files = Vec::new();
    for f in picked {
        files.push(ManifestFile {
            scope: f.scope.clone(),
            rel_path: f.rel_path.clone(),
            // 回写时重算（确认到执行之间文件可能又变了），此处仅占位
            hash: String::new(),
            size_bytes: f.size_bytes,
        });
    }
    Ok(WritebackManifest {
        schema: MANIFEST_SCHEMA,
        task_id: 0,
        version_id: plan.version_id,
        repository_id: 0,
        game_rel: String::new(),
        version_rel: String::new(),
        user_path: plan.user_path.clone(),
        created_at: Db::now(),
        files,
    })
}

/// 中止回写：任务停在 paused（游戏与存档原样）
pub fn abort(db: &Db, task_id: i64) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='paused', stage='waiting_confirm', updated_at=?1
             WHERE id=?2 AND status='waiting_confirm'",
            params![Db::now(), task_id],
        )?;
        Ok(())
    })
}

// ---------------------------------------------------------------------------
// 存储（extract → clean → store）
// ---------------------------------------------------------------------------

/// 执行回写任务（由调度线程调用，任务已处于 running）
pub fn run_writeback(app: Option<&AppHandle>, db: &Db, task_id: i64) -> AppResult<()> {
    let pool = cache::pool_root(db)?;
    let (version_id, repository_id, version_rel, game_rel, user_path) = load_task_context(db, task_id)?;
    let keep_cache: bool = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT keep_cache FROM transfer_tasks WHERE id=?1",
                params![task_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0)
            != 0)
    })?;
    let manifest = load_confirmed_manifest(db, task_id)?;

    let (version_root, bg_missing) = match cache::resolve_cache_version_root(db, version_id)? {
        cache::CacheDirResolution::Found { root, .. } => (root, false),
        cache::CacheDirResolution::Missing { .. } | cache::CacheDirResolution::NotCached => {
            (pool.clone(), true)
        }
    };

    // ---- ① 提取到 .waiting/<task_id>/staged/ ----
    set_stage(app, db, task_id, "extract")?;
    let wdir = waiting_dir(&pool, task_id);
    let staged = wdir.join("staged");
    if wdir.exists() {
        let _ = std::fs::remove_dir_all(extend_path(&wdir));
    }
    std::fs::create_dir_all(extend_path(&staged))?;

    let mut files: Vec<ManifestFile> = Vec::new();
    let mut written: i64 = 0;
    let mut done: i64 = 0;
    for mf in &manifest.files {
        let src = current_path(&version_root, user_path.as_deref(), &mf.scope, &mf.rel_path);
        if !src.is_file() {
            continue; // 确认后又被外部删除 → 跳过该项
        }
        let dst = staged.join(&mf.scope).join(rel_to_path(&mf.rel_path));
        copy_one(&src, &dst)?;
        let hash = anchor::hash_file(&dst)?;
        let size = std::fs::metadata(extend_path(&dst))
            .map(|m| m.len() as i64)
            .unwrap_or(mf.size_bytes);
        files.push(ManifestFile {
            scope: mf.scope.clone(),
            rel_path: mf.rel_path.clone(),
            hash,
            size_bytes: size,
        });
        written += size;
        done += 1;
        emit_progress(
            app,
            TransferProgressEvent {
                task_id,
                written_bytes: written,
                total_bytes: manifest_total(&manifest),
                speed_bps: 0,
                eta_secs: None,
                status: TransferStatus::Running,
            },
        );
        let _ = db.with(|conn| {
            conn.execute(
                "UPDATE transfer_tasks SET written_bytes=?1, written_files=?2, updated_at=?3 WHERE id=?4",
                params![written, done, Db::now(), task_id],
            )?;
            Ok(())
        });
    }

    let final_manifest = WritebackManifest {
        schema: MANIFEST_SCHEMA,
        task_id,
        version_id,
        repository_id,
        game_rel: game_rel.clone(),
        version_rel: version_rel.clone(),
        user_path: user_path.clone(),
        created_at: Db::now(),
        files,
    };
    write_manifest(&wdir, &final_manifest)?;
    set_package_stage(db, task_id, "extracted")?;

    // ---- ② 写回 HDD SakuAlter：合并既有内容 → 全量 Blake3 校验 → 整体原子换入 ----
    // 校验通过前绝不清理缓存池副本；校验失败也不触碰原 SakuAlter
    // 若缓存目录已丢失且本次回写清单为空（0 文件），直接跳过写仓（仓库离线时也能顺利重置状态）
    if !final_manifest.files.is_empty() || !bg_missing {
        set_stage(app, db, task_id, "store")?;
        if let Err(e) = apply_manifest(db, &final_manifest) {
            if let AppError::VerifyMismatch {
                failed_files,
                failed_details,
            } = &e
            {
                let msg = crate::hdd_writer::summarize_verify_failures(failed_details);
                let failed_json = serde_json::to_string(failed_files).unwrap_or_default();
                let details_json = serde_json::to_string(failed_details).unwrap_or_default();
                let _ = db.with(|conn| {
                    conn.execute(
                        "UPDATE transfer_tasks SET status='error', error_message=?1,
                            failed_files=?2, failed_details=?3, updated_at=?4 WHERE id=?5",
                        params![msg, failed_json, details_json, Db::now(), task_id],
                    )?;
                    Ok(())
                });
                crate::logger::error(
                    "writeback",
                    &format!(
                        "回写校验失败 task_id={task_id} {msg} | {}",
                        crate::hdd_writer::format_verify_log_details(failed_details, 20)
                    ),
                );
                crate::transfer::emit_task_state(app, db, task_id);
                return Ok(());
            }
            return Err(e);
        }
    }

    // ---- ③ 落位成功后的收尾：仅同步存档时保留缓存并刷新已回写文件的基线；否则清理缓存池副本与记账 ----
    if keep_cache && !bg_missing {
        refresh_synced_baseline(db, version_id, &version_root, user_path.as_deref(), &final_manifest.files)?;
    } else {
        set_stage(app, db, task_id, "clean")?;
        if let Ok(dest_rel) = dest_rel_of(db, version_id) {
            let pool_version_root = join_rel(&pool, &dest_rel);
            if pool_version_root.exists() {
                std::fs::remove_dir_all(extend_path(&pool_version_root))?;
            }
        }
        db.with(|conn| {
            conn.execute("DELETE FROM cache_entries WHERE version_id=?1", params![version_id])?;
            Ok(())
        })?;
    }

    // 收尾：删包 + 任务完成
    let _ = std::fs::remove_dir_all(extend_path(&wdir));
    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM writeback_packages WHERE task_id=?1", params![task_id])?;
        tx.execute(
            "UPDATE transfer_tasks SET status='done', stage=NULL, finished_at=?1, updated_at=?1
             WHERE id=?2",
            params![Db::now(), task_id],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(())
}

fn manifest_total(m: &WritebackManifest) -> i64 {
    m.files.iter().map(|f| f.size_bytes).sum()
}

/// 仅同步存档完成后，刷新本次已回写文件在 `mtime_baseline` 中的记录，
/// 避免下次同步或移出时重复检出；未勾选跳过的文件保留原状以便真正移出时再决定。
fn refresh_synced_baseline(
    db: &Db,
    version_id: i64,
    version_root: &Path,
    user_path: Option<&str>,
    synced_files: &[ManifestFile],
) -> AppResult<()> {
    if synced_files.is_empty() {
        return Ok(());
    }
    let mut updates: Vec<(&str, &str, i64, i64)> = Vec::with_capacity(synced_files.len());
    for mf in synced_files {
        let p = current_path(version_root, user_path, &mf.scope, &mf.rel_path);
        if let Ok(meta) = std::fs::metadata(extend_path(&p)) {
            if meta.is_file() {
                updates.push((&mf.scope, &mf.rel_path, meta.len() as i64, mtime_ms(&meta)));
            }
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO mtime_baseline(version_id, scope, rel_path, size_bytes, mtime_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (scope, rel_path, size_bytes, mtime) in updates {
                stmt.execute(params![version_id, scope, rel_path, size_bytes, mtime])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
}

/// v0.8.0：把回写包内容写回仓库层的 `SakuAlter`（BG/UD）。
///
/// 流程：复制既有 `SakuAlter` 到同盘临时区 → 覆写本次变更 → 全量 Blake3 回读校验 →
/// 整体原子换入 → 更新 `alter_files` / 锚点 / `last_known_path`。
/// 校验失败返回 `VerifyMismatch`，原 `SakuAlter` 与缓存池副本均不被破坏；
/// 缓存池清理由调用方在本函数成功之后执行。
pub fn apply_manifest(db: &Db, manifest: &WritebackManifest) -> AppResult<()> {
    let repo_root = crate::transfer::resolve_repo_root(db, manifest.repository_id)?;
    let version_root = join_rel(&repo_root, &manifest.version_rel);
    if !extend_path(&version_root).is_dir() {
        return Err(AppError::Internal(format!(
            "目标版本目录不存在，无法回写：{}",
            version_root.display()
        )));
    }
    let staged_root = manifest_staged_root(db, manifest.task_id)?;

    let (tmp, entries) = match build_merged_alter_temp(manifest.task_id, &version_root, &staged_root)
    {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_dir_all(extend_path(&alter_tmp_path(
                &version_root,
                manifest.task_id,
            )));
            return Err(e);
        }
    };
    let files: Vec<hdd_writer::CopiedFile> = entries.into_values().collect();
    if let Err(e) = hdd_writer::verify_tree_full(&tmp, &files, None) {
        let _ = std::fs::remove_dir_all(extend_path(&tmp));
        return Err(e);
    }

    swap_alter_temp(&version_root, manifest.task_id, &tmp)?;
    record_applied_manifest(db, manifest, &version_root)?;
    Ok(())
}

fn alter_tmp_path(version_root: &Path, task_id: i64) -> PathBuf {
    version_root.join(format!(
        "{}SakuAlter_tmp_{task_id}",
        crate::scanner::ARCHIVE_STAGING_PREFIX
    ))
}

fn alter_bak_path(version_root: &Path, task_id: i64) -> PathBuf {
    version_root.join(format!(
        "{}SakuAlter_bak_{task_id}",
        crate::scanner::ARCHIVE_STAGING_PREFIX
    ))
}

/// 收尾上次中断的临时 / 备份目录：
/// - 旧 `SakuAlter` 已挪走、新目录尚未换入 → 先恢复旧目录；
/// - 残留临时目录 / 备份目录清理掉。
fn recover_alter_swap(version_root: &Path, task_id: i64) -> AppResult<()> {
    let alter = anchor::alter_dir(version_root);
    let tmp = alter_tmp_path(version_root, task_id);
    let bak = alter_bak_path(version_root, task_id);
    if !extend_path(&alter).exists() && extend_path(&bak).is_dir() {
        std::fs::rename(extend_path(&bak), extend_path(&alter))?;
    }
    if extend_path(&tmp).exists() {
        let _ = std::fs::remove_dir_all(extend_path(&tmp));
    }
    if extend_path(&bak).exists() {
        let _ = std::fs::remove_dir_all(extend_path(&bak));
    }
    Ok(())
}

/// 构建「既有 SakuAlter + 本次变更」的临时合并树，返回 (临时目录, 全量清单)。
fn build_merged_alter_temp(
    task_id: i64,
    version_root: &Path,
    staged_root: &Path,
) -> AppResult<(PathBuf, BTreeMap<String, hdd_writer::CopiedFile>)> {
    recover_alter_swap(version_root, task_id)?;
    let alter = anchor::alter_dir(version_root);
    let tmp = alter_tmp_path(version_root, task_id);
    let mut opts = hdd_writer::WriteOptions::default();
    opts.overwrite = true;
    let mut noop = |_p: hdd_writer::WriteProgress| {};

    if extend_path(&alter).is_dir() {
        // 1) 复制既有 SakuAlter：未勾选 / 未变更的既有文件原样保留
        let outcome = hdd_writer::copy_tree_serial(&alter, &tmp, &opts, &mut noop, None, None)?;
        if !outcome.is_completed() {
            return Err(AppError::Internal("复制 SakuAlter 到临时区被中断".into()));
        }
        let mut entries = BTreeMap::new();
        for f in outcome.files() {
            entries.insert(f.rel_path.clone(), f);
        }
        return overlay_staged_alter(entries, &tmp, staged_root, &opts, &mut noop);
    }

    // 2) 原 SakuAlter 不存在：仅由本次变更建临时区
    std::fs::create_dir_all(extend_path(&tmp))?;
    overlay_staged_alter(BTreeMap::new(), &tmp, staged_root, &opts, &mut noop)
}

fn overlay_staged_alter(
    mut entries: BTreeMap<String, hdd_writer::CopiedFile>,
    tmp: &Path,
    staged_root: &Path,
    opts: &hdd_writer::WriteOptions,
    progress: &mut dyn FnMut(hdd_writer::WriteProgress),
) -> AppResult<(PathBuf, BTreeMap<String, hdd_writer::CopiedFile>)> {
    for scope in ["bg", "ud"] {
        let src_scope = staged_root.join(scope);
        if !extend_path(&src_scope).is_dir() {
            continue;
        }
        let dst_name = if scope == "bg" { BG_DIR } else { UD_DIR };
        let dst_scope = tmp.join(dst_name);
        let outcome =
            hdd_writer::copy_tree_serial(&src_scope, &dst_scope, opts, progress, None, None)?;
        if !outcome.is_completed() {
            return Err(AppError::Internal("覆写临时 SakuAlter 被中断".into()));
        }
        for f in outcome.files() {
            let rel = format!("{dst_name}/{}", f.rel_path);
            entries.insert(
                rel.clone(),
                hdd_writer::CopiedFile {
                    rel_path: rel,
                    size_bytes: f.size_bytes,
                    src_hash: f.src_hash,
                },
            );
        }
    }
    Ok((tmp.to_path_buf(), entries))
}

/// 整体原子换入临时 SakuAlter；失败时回滚旧目录（旧目录先挪为备份）。
fn swap_alter_temp(version_root: &Path, task_id: i64, tmp: &Path) -> AppResult<()> {
    let alter = anchor::alter_dir(version_root);
    let bak = alter_bak_path(version_root, task_id);
    if extend_path(&bak).exists() {
        let _ = std::fs::remove_dir_all(extend_path(&bak));
    }
    let had_alter = extend_path(&alter).exists();
    if had_alter {
        std::fs::rename(extend_path(&alter), extend_path(&bak))?;
    }
    match std::fs::rename(extend_path(tmp), extend_path(&alter)) {
        Ok(()) => {
            if had_alter {
                let _ = std::fs::remove_dir_all(extend_path(&bak));
            }
            Ok(())
        }
        Err(e) => {
            if had_alter {
                let _ = std::fs::rename(extend_path(&bak), extend_path(&alter));
            }
            let _ = std::fs::remove_dir_all(extend_path(tmp));
            Err(AppError::Io(e))
        }
    }
}

/// 落位成功后更新 alter_files 与锚点 / last_known_path
fn record_applied_manifest(
    db: &Db,
    manifest: &WritebackManifest,
    version_root: &Path,
) -> AppResult<()> {
    for f in &manifest.files {
        upsert_alter_file(db, manifest.version_id, &f.scope, &f.rel_path, f.size_bytes, &f.hash)?;
    }

    // 变更组可能首次创建：补/修锚点
    let (game_uuid, version_uuid): (Option<String>, Option<String>) = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT g.game_uuid, v.version_uuid FROM game_versions v JOIN games g ON g.id=v.game_id
             WHERE v.id=?1",
            params![manifest.version_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    if let (Some(gu), Some(vu)) = (game_uuid, version_uuid) {
        let sync = anchor::ensure_anchor(version_root, &gu, &vu)?;
        if sync.state != "skipped" {
            db.with(|conn| {
                conn.execute(
                    "UPDATE game_versions SET anchor_hash=?1, last_known_path=?2 WHERE id=?3",
                    params![sync.hash, version_root.to_string_lossy().to_string(), manifest.version_id],
                )?;
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn rel_to_path(rel: &str) -> PathBuf {
    rel.split('/').fold(PathBuf::new(), |acc, seg| acc.join(seg))
}

fn write_manifest(wdir: &Path, manifest: &WritebackManifest) -> AppResult<()> {
    std::fs::create_dir_all(extend_path(wdir))?;
    let json = serde_json::to_vec_pretty(manifest)
        .map_err(|e| AppError::Internal(format!("序列化回写清单失败: {e}")))?;
    std::fs::write(extend_path(&wdir.join(MANIFEST_FILE)), &json)?;
    Ok(())
}

fn read_manifest(wdir: &Path) -> Option<WritebackManifest> {
    let bytes = std::fs::read(extend_path(&wdir.join(MANIFEST_FILE))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn manifest_staged_root(db: &Db, task_id: i64) -> AppResult<PathBuf> {
    let pool = cache::pool_root(db)?;
    Ok(waiting_dir(&pool, task_id).join("staged"))
}

fn load_confirmed_manifest(db: &Db, task_id: i64) -> AppResult<WritebackManifest> {
    let raw: Option<String> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT manifest FROM writeback_packages WHERE task_id=?1",
                params![task_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    })?;
    let raw = raw.ok_or_else(|| {
        AppError::WritebackNotConfirmable("找不到回写清单，请重新移出缓存".into())
    })?;
    serde_json::from_str::<WritebackManifest>(&raw)
        .map_err(|e| AppError::Internal(format!("回写清单反序列化失败: {e}")))
}

fn load_task_context(db: &Db, task_id: i64) -> AppResult<(i64, i64, String, String, Option<String>)> {
    db.with(|conn| {
        conn.query_row(
            "SELECT t.version_id, t.repository_id, v.relative_path, g.relative_path, v.user_path
             FROM transfer_tasks t
             JOIN game_versions v ON v.id = t.version_id
             JOIN games g ON g.id = t.game_id
             WHERE t.id=?1",
            params![task_id],
            |r| {
                let vrel: String = r.get(2)?;
                let grel: String = r.get(3)?;
                let up: Option<String> = r.get(4)?;
                Ok((r.get(0)?, r.get(1)?, vrel, grel, up.filter(|s: &String| !s.trim().is_empty())))
            },
        )
        .map_err(|_| AppError::TransferNotFound(task_id))
    })
}

fn dest_rel_of(db: &Db, version_id: i64) -> AppResult<String> {
    db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT dest_rel FROM cache_entries WHERE version_id=?1",
                params![version_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .ok_or_else(|| AppError::InvalidInput("该版本不在缓存池中".into()))?)
    })
}

fn set_stage(app: Option<&AppHandle>, db: &Db, task_id: i64, stage: &str) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET stage=?1, updated_at=?2 WHERE id=?3",
            params![stage, Db::now(), task_id],
        )?;
        Ok(())
    })?;
    crate::transfer::emit_task_state(app, db, task_id);
    Ok(())
}

fn set_package_stage(db: &Db, task_id: i64, stage: &str) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE writeback_packages SET stage=?1, updated_at=?2 WHERE task_id=?3",
            params![stage, Db::now(), task_id],
        )?;
        Ok(())
    })
}

fn emit_progress(app: Option<&AppHandle>, ev: TransferProgressEvent) {
    if let Some(app) = app {
        let _ = app.emit("transfer://progress", &ev);
    }
}

// ---------------------------------------------------------------------------
// 崩溃恢复
// ---------------------------------------------------------------------------

/// 启动时：恢复 `.waiting` 里已提取但未写回的包；无清单的残留直接删；
/// `waiting_confirm` 任务置 cancelled（游戏仍在池内，无任何写入）。
pub fn recover_on_startup(db: &Db, pool: &Path) -> AppResult<u32> {
    let mut recovered = 0u32;

    // 1) 先收尾任务行：待确认 / 已中止 → cancelled（游戏仍在池内，无任何写入）；
    //    已进入写回的 running → error（中断不可续，用户重新移出即可）
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='cancelled', updated_at=?1
             WHERE status='waiting_confirm'",
            params![Db::now()],
        )?;
        conn.execute(
            "UPDATE transfer_tasks SET status='error', stage=NULL,
                error_message='回写过程被中断，请重新移出缓存', updated_at=?1
             WHERE direction='writeback' AND status='running'",
            params![Db::now()],
        )?;
        Ok(())
    })?;

    let wroot = waiting_root(pool);
    let Ok(rd) = std::fs::read_dir(extend_path(&wroot)) else {
        return Ok(0);
    };
    for entry in rd.flatten() {
        let wdir = entry.path();
        if !wdir.is_dir() {
            continue;
        }
        let Some(manifest) = read_manifest(&wdir) else {
            let _ = std::fs::remove_dir_all(extend_path(&wdir));
            continue;
        };
        // 写回 HDD
        if let Err(_e) = apply_manifest(db, &manifest) {
            // 写回失败：保留包，下次启动再试
            continue;
        }
        // 补删缓存池残余
        if let Ok(dest_rel) = dest_rel_of(db, manifest.version_id) {
            let p = join_rel(pool, &dest_rel);
            if p.exists() {
                let _ = std::fs::remove_dir_all(extend_path(&p));
            }
            let _ = db.with(|conn| {
                conn.execute(
                    "DELETE FROM cache_entries WHERE version_id=?1",
                    params![manifest.version_id],
                )?;
                Ok(())
            });
        }
        let _ = std::fs::remove_dir_all(extend_path(&wdir));
        let _ = db.with_mut(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM writeback_packages WHERE task_id=?1",
                params![manifest.task_id],
            )?;
            tx.execute(
                "UPDATE transfer_tasks SET status='done', stage=NULL, finished_at=?1, updated_at=?1
                 WHERE id=?2",
                params![Db::now(), manifest.task_id],
            )?;
            tx.commit()?;
            Ok(())
        });
        recovered += 1;
    }

    // 2) 剩余的回写包都是孤儿（对应任务已 cancelled / error），清掉
    let _ = db.with(|conn| {
        conn.execute("DELETE FROM writeback_packages", [])?;
        Ok(())
    });
    Ok(recovered)
}

// ---------------------------------------------------------------------------
// 摘要
// ---------------------------------------------------------------------------

pub fn summary(db: &Db, version_id: i64) -> AppResult<AlterSummary> {
    let user_path = load_user_path(db, version_id)?;
    let (bg_count, ud_count, bytes) = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT scope, COUNT(*), COALESCE(SUM(size_bytes),0) FROM alter_files
             WHERE version_id=?1 GROUP BY scope",
        )?;
        let rows: Vec<(String, i64, i64)> = stmt
            .query_map(params![version_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .filter_map(|r| r.ok())
            .collect();
        let mut bg = 0;
        let mut ud = 0;
        let mut bytes = 0;
        for (scope, n, b) in rows {
            if scope == "bg" {
                bg = n;
            } else {
                ud = n;
            }
            bytes += b;
        }
        Ok((bg, ud, bytes))
    })?;
    let baseline_ready: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM mtime_baseline WHERE version_id=?1",
            params![version_id],
            |r| r.get(0),
        )?)
    })?;

    let version_root = crate::anchor::resolve_version_root(db, version_id).ok();
    let anchor_state = match version_root {
        None => "missing",
        Some(root) => match anchor::read_anchor(&anchor::anchor_path(&root)) {
            None => {
                if anchor::alter_dir(&root).is_dir() {
                    "missing"
                } else {
                    "none"
                }
            }
            Some(a) => {
                let db_uuid: Option<String> = db
                    .with(|conn| {
                        Ok(conn
                            .query_row(
                                "SELECT version_uuid FROM game_versions WHERE id=?1",
                                params![version_id],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()?)
                    })?
                    .flatten();
                match db_uuid {
                    Some(u) if u == a.version_uuid => "ok",
                    _ => "drift",
                }
            }
        },
    };

    Ok(AlterSummary {
        version_id,
        bg_count,
        ud_count,
        bytes,
        anchor_state: anchor_state.to_string(),
        baseline_ready: baseline_ready > 0,
        user_path_state: user_path_state(user_path.as_deref()).to_string(),
        user_path,
    })
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_alter_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scan_files_excludes_alter_dir() {
        let dir = temp_dir("scan");
        std::fs::create_dir_all(dir.join("save")).unwrap();
        std::fs::create_dir_all(dir.join(ALTER_DIR).join(BG_DIR)).unwrap();
        std::fs::write(dir.join("a.dat"), b"1").unwrap();
        std::fs::write(dir.join("save/sys.dat"), b"22").unwrap();
        std::fs::write(dir.join(ALTER_DIR).join(BG_DIR).join("x.dat"), b"333").unwrap();

        let files = scan_files(&dir, Some(ALTER_DIR)).unwrap();
        let rels: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
        assert!(rels.contains(&"a.dat"));
        assert!(rels.contains(&"save/sys.dat"));
        assert!(
            !rels.iter().any(|r| r.starts_with(ALTER_DIR)),
            "SakuAlter 必须被排除: {rels:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_path_state_three_ways() {
        let dir = temp_dir("upath");
        assert_eq!(user_path_state(None), "unset");
        assert_eq!(user_path_state(Some("  ")), "unset");
        assert_eq!(
            user_path_state(Some(dir.to_string_lossy().as_ref())),
            "ok"
        );
        assert_eq!(user_path_state(Some("Q:\\nope\\nope")), "unreachable");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rel_to_path_handles_slash() {
        assert_eq!(rel_to_path("save/sys.dat"), PathBuf::from("save").join("sys.dat"));
    }

    /// 建一个最小可用库：仓库 + 档案 + 版本 + 缓存记录（池落点 R01/G/Ver）
    fn seed_db(tag: &str) -> (Db, PathBuf) {
        let base = temp_dir(tag);
        let pool = base.join("pool");
        std::fs::create_dir_all(&pool).unwrap();
        let db = Db::open(&base.join("t.db")).unwrap();
        // 直接写 settings，绕过 save_config 的磁盘空间校验（测试机可用空间随环境变化）
        db.set_setting("cache_pool_root", pool.to_string_lossy().as_ref())
            .unwrap();
        db.set_setting("cache_pool_quota_bytes", &(10_i64 << 30).to_string())
            .unwrap();
        db.with(|c| {
            c.execute_batch(
                "INSERT INTO repositories(id,name,relative_root,created_at,cache_slot)
                   VALUES(1,'R','',datetime('now'),1);
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                     status,created_at,updated_at,game_uuid)
                   VALUES(1,1,'G','standard','G',0,'ok','x','x','g-uuid');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                     game_type,size_bytes,source,status,created_at,updated_at,version_uuid)
                   VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x','v-uuid');
                 INSERT INTO cache_entries(repository_id,game_id,version_id,repo_no,dest_rel,
                     size_bytes,file_count,status,created_at)
                   VALUES(1,1,1,'R01','R01/G/Ver',0,0,'ok','x');",
            )?;
            Ok(())
        })
        .unwrap();
        (db, base)
    }

    /// T21-20/21/22/23：hash 与 mtime 并集、required 标记、SakuAlter 自身不入候选
    #[test]
    fn detect_merges_hash_and_mtime() {
        let (db, base) = seed_db("detect");
        let vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(vroot.join(ALTER_DIR).join(BG_DIR)).unwrap();
        std::fs::write(vroot.join("a.dat"), b"AAA").unwrap();
        std::fs::write(vroot.join("extra.dat"), b"EXTRA").unwrap();
        std::fs::write(
            vroot.join(ALTER_DIR).join(BG_DIR).join("save.dat"),
            b"SAVE1",
        )
        .unwrap();

        // 注入：BG/save.dat 覆盖进本体 + 记录 hash
        let out = inject(&db, 1, &vroot, None).unwrap();
        assert_eq!(out.bg_files, 1, "SakuAlter/BG 下 1 个文件应被注入");
        // 基线：不含 SakuAlter
        let (bg, ud) = record_baseline(&db, 1, &vroot, None).unwrap();
        assert_eq!(ud, 0, "未配置用户路径时不应有 UD 基线");
        assert!(bg >= 3, "本体文件（含被注入的 save.dat）应进基线: {bg}");

        // 变更组文件内容变化（hash 变 / mtime 也变）+ 新增文件
        std::thread::sleep(std::time::Duration::from_millis(15));
        std::fs::write(vroot.join("save.dat"), b"SAVE2").unwrap();
        std::fs::write(vroot.join("new.dat"), b"NEW").unwrap();

        let c = detect(&db, 1).unwrap();
        assert!(!c.files.is_empty(), "应检测到变动");
        let save = c
            .files
            .iter()
            .find(|f| f.rel_path == "save.dat")
            .expect("save.dat 应命中");
        assert!(save.reason.iter().any(|r| r == "hash"), "{:?}", save.reason);
        assert!(save.required, "变更组文件 hash 失配必须 required");
        let added = c
            .files
            .iter()
            .find(|f| f.rel_path == "new.dat")
            .expect("new.dat 应命中");
        assert!(added.reason.iter().any(|r| r == "mtime"));
        assert!(!added.required);
        assert!(
            !c.files.iter().any(|f| f.rel_path.starts_with(ALTER_DIR)),
            "SakuAlter 自身不得进入候选"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// T21-26：旧缓存（无 bg 基线）+ 刚配置用户路径 → 用户目录全量进候选，游戏本体不出候选
    #[test]
    fn detect_ud_full_without_baseline() {
        let (db, base) = seed_db("udnobase");
        let vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(&vroot).unwrap();
        std::fs::write(vroot.join("a.dat"), b"A").unwrap();

        let up = base.join("user");
        std::fs::create_dir_all(up.join("file")).unwrap();
        std::fs::write(up.join("Player.log"), b"1").unwrap();
        std::fs::write(up.join("file").join("prev.log"), b"2").unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET user_path=?1 WHERE id=1",
                params![up.to_string_lossy().to_string()],
            )?;
            Ok(())
        })
        .unwrap();

        let c = detect(&db, 1).unwrap();
        assert!(!c.baseline_ready, "未建立 BG 基线时应为 false");
        assert_eq!(c.user_path_state, "ok");
        let uds: Vec<&str> = c
            .files
            .iter()
            .filter(|f| f.scope == "ud")
            .map(|f| f.rel_path.as_str())
            .collect();
        assert!(uds.contains(&"Player.log"), "用户目录文件应全量进候选: {uds:?}");
        assert!(uds.contains(&"file/prev.log"), "子目录文件也应进候选: {uds:?}");
        assert!(
            c.files.iter().all(|f| f.scope != "bg"),
            "无 bg 基线时游戏本体一律不列（HDD 本体还在）"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// T21-28：BG 未入库但自基线未变 → 不列；UD 未入库未变 → 照样列出
    #[test]
    fn detect_bg_uses_baseline_ud_uses_registry() {
        let (db, base) = seed_db("bgud");
        let vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(&vroot).unwrap();
        std::fs::write(vroot.join("a.dat"), b"AAA").unwrap();

        let up = base.join("user");
        std::fs::create_dir_all(&up).unwrap();
        std::fs::write(up.join("save.dat"), b"SAVE").unwrap();
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET user_path=?1 WHERE id=1",
                params![up.to_string_lossy().to_string()],
            )?;
            Ok(())
        })
        .unwrap();

        // 记录基线（BG + UD），此后什么都不改
        record_baseline(&db, 1, &vroot, Some(up.to_string_lossy().as_ref())).unwrap();

        let c = detect(&db, 1).unwrap();
        assert!(
            !c.files.iter().any(|f| f.scope == "bg"),
            "BG 未入库且未变动 → 不得列出（本体一定在 HDD）: {:?}",
            c.files.iter().map(|f| (&f.scope, &f.rel_path)).collect::<Vec<_>>()
        );
        let ud = c
            .files
            .iter()
            .find(|f| f.scope == "ud" && f.rel_path == "save.dat")
            .expect("UD 未入库 → 必须列出（SakuAlter/UD 里没有副本）");
        assert!(ud.reason.iter().any(|r| r == "new"), "{:?}", ud.reason);
        assert!(!ud.required, "未入库文件由用户判别，不强制");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// T21-22：已入库且内容变更 → required（不列出、确认时自动回写）
    #[test]
    fn detect_required_for_changed_registered_file() {
        let (db, base) = seed_db("required");
        let vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(vroot.join(ALTER_DIR).join(BG_DIR)).unwrap();
        std::fs::write(vroot.join("a.dat"), b"A").unwrap();
        std::fs::write(vroot.join(ALTER_DIR).join(BG_DIR).join("save.dat"), b"S1").unwrap();
        inject(&db, 1, &vroot, None).unwrap();
        record_baseline(&db, 1, &vroot, None).unwrap();

        // 游戏改写已入库的存档
        std::thread::sleep(std::time::Duration::from_millis(15));
        std::fs::write(vroot.join("save.dat"), b"S2").unwrap();

        let c = detect(&db, 1).unwrap();
        let save = c
            .files
            .iter()
            .find(|f| f.rel_path == "save.dat")
            .expect("已入库且内容变更的文件应返回（前端不列出，回写自动带上）");
        assert!(save.required, "已入库内容变更必须 required");
        assert!(save.reason.iter().any(|r| r == "hash"), "{:?}", save.reason);
        // 未改动的 a.dat 属于本体未入库未变动 → 不列
        assert!(!c.files.iter().any(|f| f.rel_path == "a.dat"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// T21-11：无 SakuAlter 时注入跳过，基线仍建立
    #[test]
    fn inject_skips_without_alter_dir() {
        let (db, base) = seed_db("noalter");
        let vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(&vroot).unwrap();
        std::fs::write(vroot.join("a.dat"), b"AAA").unwrap();

        let out = inject(&db, 1, &vroot, None).unwrap();
        assert_eq!(out.bg_files, 0);
        let (bg, _) = record_baseline(&db, 1, &vroot, None).unwrap();
        assert_eq!(bg, 1);

        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- v0.8.0：writeback 串行写入 + 全量校验 + 原子换入 ----

    /// 建一个最小回写场景：HDD 仓库版本目录 + 缓存池副本 + 任务 + 已确认清单
    fn seed_writeback_task(tag: &str) -> (Db, PathBuf, i64, PathBuf, PathBuf) {
        let (db, base) = seed_db(tag);
        let repo = base.join("repo");
        let vroot_repo = repo.join("G").join("Ver");
        let pool_vroot = base.join("pool").join("R01").join("G").join("Ver");
        std::fs::create_dir_all(vroot_repo.join(ALTER_DIR).join(BG_DIR)).unwrap();
        std::fs::create_dir_all(vroot_repo.join(ALTER_DIR).join(UD_DIR)).unwrap();
        std::fs::write(
            vroot_repo.join(ALTER_DIR).join(BG_DIR).join("untouched.dat"),
            b"KEEP",
        )
        .unwrap();
        std::fs::write(
            vroot_repo.join(ALTER_DIR).join(BG_DIR).join("save.dat"),
            b"OLDSAVE",
        )
        .unwrap();
        std::fs::write(
            vroot_repo.join(ALTER_DIR).join(UD_DIR).join("old.txt"),
            b"OLDUD",
        )
        .unwrap();
        std::fs::create_dir_all(&pool_vroot).unwrap();
        std::fs::write(pool_vroot.join("save.dat"), b"NEWSAVE").unwrap();
        std::fs::write(pool_vroot.join("new.dat"), b"NEWFILE").unwrap();

        db.with(|c| {
            c.execute(
                "INSERT INTO repository_locators(repository_id,kind,path_template) VALUES(1,'drive',?1)",
                params![repo.to_string_lossy().to_string()],
            )?;
            Ok(())
        })
        .unwrap();

        let task_id = db
            .with(|c| {
                c.execute(
                    "INSERT INTO transfer_tasks(repository_id,game_id,version_id,repo_no,source_rel,
                        dest_rel,total_bytes,total_files,written_bytes,written_files,concurrency,
                        direction,stage,status,created_at,updated_at)
                     VALUES(1,1,1,'R01','G/Ver','R01/G/Ver',0,0,0,0,4,'writeback','extract','running','x','x')",
                    [],
                )?;
                Ok(c.last_insert_rowid())
            })
            .unwrap();
        let manifest = crate::models::WritebackManifest {
            schema: MANIFEST_SCHEMA,
            task_id,
            version_id: 1,
            repository_id: 1,
            game_rel: "G".into(),
            version_rel: "G/Ver".into(),
            user_path: None,
            created_at: "x".into(),
            files: vec![
                crate::models::ManifestFile {
                    scope: "bg".into(),
                    rel_path: "save.dat".into(),
                    hash: String::new(),
                    size_bytes: 0,
                },
                crate::models::ManifestFile {
                    scope: "bg".into(),
                    rel_path: "new.dat".into(),
                    hash: String::new(),
                    size_bytes: 0,
                },
            ],
        };
        let json = serde_json::to_string(&manifest).unwrap();
        db.with(|c| {
            c.execute(
                "INSERT INTO writeback_packages(task_id,version_id,stage,manifest,created_at,updated_at)
                 VALUES(?1,1,'confirmed',?2,'x','x')",
                params![task_id, json],
            )?;
            Ok(())
        })
        .unwrap();
        (db, base, task_id, vroot_repo, pool_vroot)
    }

    /// 回写成功：既有未选文件保留、本次变更覆写、校验通过后原子换入、最后才清缓存池
    #[test]
    fn run_writeback_merges_existing_alter_with_verified_pipeline() {
        let (db, base, task_id, vroot_repo, pool_vroot) = seed_writeback_task("wb_ok");
        run_writeback(None, &db, task_id).unwrap();

        let alter = anchor::alter_dir(&vroot_repo);
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("save.dat")).unwrap(),
            b"NEWSAVE",
            "本次变更文件应被覆写"
        );
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("new.dat")).unwrap(),
            b"NEWFILE",
            "新增变更文件应落位"
        );
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("untouched.dat")).unwrap(),
            b"KEEP",
            "未勾选 / 未变更的既有 SakuAlter 文件必须保留"
        );
        assert_eq!(
            std::fs::read(alter.join(UD_DIR).join("old.txt")).unwrap(),
            b"OLDUD",
            "既有 UD 文件必须保留"
        );
        assert!(
            !std::fs::read_dir(&vroot_repo)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".SakuMoving_")),
            "换入后不得残留临时 / 备份目录"
        );
        assert!(!pool_vroot.exists(), "成功后缓存池副本应被清理");
        let (status, store_status, cache_count, pkg_count): (String, i64, i64, i64) = db
            .with(|c| {
                Ok((
                    c.query_row(
                        "SELECT status FROM transfer_tasks WHERE id=?1",
                        params![task_id],
                        |r| r.get(0),
                    )?,
                    c.query_row("SELECT COUNT(*) FROM alter_files WHERE version_id=1", [], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM cache_entries WHERE version_id=1", [], |r| r.get(0))?,
                    c.query_row(
                        "SELECT COUNT(*) FROM writeback_packages WHERE task_id=?1",
                        params![task_id],
                        |r| r.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(status, "done");
        assert_eq!(store_status, 2, "两条变更文件应写入 alter_files");
        assert_eq!(cache_count, 0, "cache_entries 应被清理");
        assert_eq!(pkg_count, 0, "writeback_packages 应被清理");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 临时区校验失败：原 SakuAlter 与缓存池副本保持不动
    #[test]
    fn verify_failure_leaves_original_alter_untouched() {
        let (_db, base, task_id, vroot_repo, pool_vroot) = seed_writeback_task("wb_fail");
        let staged = base
            .join("pool")
            .join(WAITING_DIR)
            .join(task_id.to_string())
            .join("staged");
        std::fs::create_dir_all(staged.join("bg")).unwrap();
        std::fs::write(staged.join("bg").join("save.dat"), b"NEWSAVE").unwrap();

        let (tmp, entries) = build_merged_alter_temp(task_id, &vroot_repo, &staged).unwrap();
        // 模拟临时区文件损坏 → 全量校验必败
        std::fs::write(tmp.join(BG_DIR).join("save.dat"), b"BROKEN").unwrap();
        let files: Vec<crate::hdd_writer::CopiedFile> = entries.into_values().collect();
        let err = crate::hdd_writer::verify_tree_full(&tmp, &files, None).unwrap_err();
        let failed = match err {
            AppError::VerifyMismatch { failed_files, .. } => failed_files,
            other => panic!("应返回 VerifyMismatch，实际: {other:?}"),
        };
        assert_eq!(failed, vec!["BG/save.dat".to_string()]);

        // 未执行换入：原 SakuAlter 与缓存池副本保持原样
        let alter = anchor::alter_dir(&vroot_repo);
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("save.dat")).unwrap(),
            b"OLDSAVE"
        );
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("untouched.dat")).unwrap(),
            b"KEEP"
        );
        assert_eq!(
            std::fs::read(alter.join(UD_DIR).join("old.txt")).unwrap(),
            b"OLDUD"
        );
        assert_eq!(
            std::fs::read(pool_vroot.join("save.dat")).unwrap(),
            b"NEWSAVE"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 崩溃恢复：`.waiting` 包经「合并 → 校验 → 原子换入」后完成，且最后才清缓存池
    #[test]
    fn recover_on_startup_verifies_before_replacing_alter() {
        let (db, base, task_id, vroot_repo, pool_vroot) = seed_writeback_task("wb_recover");
        let pool = base.join("pool");
        let wdir = waiting_dir(&pool, task_id);
        let staged = wdir.join("staged");
        std::fs::create_dir_all(staged.join("bg")).unwrap();
        std::fs::write(staged.join("bg").join("save.dat"), b"NEW4").unwrap();
        std::fs::write(staged.join("bg").join("new4.dat"), b"N4").unwrap();
        let manifest = crate::models::WritebackManifest {
            schema: MANIFEST_SCHEMA,
            task_id,
            version_id: 1,
            repository_id: 1,
            game_rel: "G".into(),
            version_rel: "G/Ver".into(),
            user_path: None,
            created_at: "x".into(),
            files: vec![
                crate::models::ManifestFile {
                    scope: "bg".into(),
                    rel_path: "save.dat".into(),
                    hash: String::new(),
                    size_bytes: 0,
                },
                crate::models::ManifestFile {
                    scope: "bg".into(),
                    rel_path: "new4.dat".into(),
                    hash: String::new(),
                    size_bytes: 0,
                },
            ],
        };
        write_manifest(&wdir, &manifest).unwrap();

        let recovered = recover_on_startup(&db, &pool).unwrap();
        assert_eq!(recovered, 1, "应恢复并完成回写包");
        let alter = anchor::alter_dir(&vroot_repo);
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("save.dat")).unwrap(),
            b"NEW4"
        );
        assert!(alter.join(BG_DIR).join("new4.dat").exists());
        assert_eq!(
            std::fs::read(alter.join(BG_DIR).join("untouched.dat")).unwrap(),
            b"KEEP",
            "既有未变更文件必须保留"
        );
        assert!(!pool_vroot.exists(), "恢复成功后才清缓存池副本");
        let (status, cache_n): (String, i64) = db
            .with(|c| {
                Ok((
                    c.query_row(
                        "SELECT status FROM transfer_tasks WHERE id=?1",
                        params![task_id],
                        |r| r.get(0),
                    )?,
                    c.query_row("SELECT COUNT(*) FROM cache_entries WHERE version_id=1", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(status, "done");
        assert_eq!(cache_n, 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 上次换入中断（旧 SakuAlter 已挪为备份、新目录未就位）→ 恢复旧目录并清掉临时目录
    #[test]
    fn recover_alter_swap_restores_backup_when_alter_missing() {
        let dir = temp_dir("swap_recover");
        let vroot = dir.join("Ver");
        std::fs::create_dir_all(&vroot).unwrap();
        let bak = alter_bak_path(&vroot, 5);
        std::fs::create_dir_all(bak.join(BG_DIR)).unwrap();
        std::fs::write(bak.join(BG_DIR).join("keep.dat"), b"KEEP").unwrap();
        let tmp = alter_tmp_path(&vroot, 5);
        std::fs::create_dir_all(&tmp).unwrap();

        recover_alter_swap(&vroot, 5).unwrap();
        assert!(!bak.exists() && !tmp.exists(), "备份与临时目录应被清理");
        assert_eq!(
            std::fs::read(anchor::alter_dir(&vroot).join(BG_DIR).join("keep.dat")).unwrap(),
            b"KEEP",
            "旧 SakuAlter 必须恢复"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_files_skips_staging_dirs() {
        let dir = temp_dir("scan_staging");
        std::fs::create_dir_all(dir.join(".SakuMoving_x")).unwrap();
        std::fs::write(dir.join("a.dat"), b"1").unwrap();
        std::fs::write(dir.join(".SakuMoving_x").join("junk.dat"), b"2").unwrap();
        let files = scan_files(&dir, None).unwrap();
        assert_eq!(files.len(), 1, "临时目录内容不得进入扫描清单");
        assert_eq!(files[0].rel_path, "a.dat");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 仅同步存档（keep_cache=true）：SakuAlter 收到新文件、缓存池与 cache_entries 保留、
    /// 已回写文件基线刷新（下次 detect 不再检出），未勾选文件仍被 detect 检出。
    #[test]
    fn run_writeback_keep_cache_preserves_cache_and_refreshes_baseline() {
        let (db, base, task_id, vroot_repo, pool_vroot) = seed_writeback_task("wb_keep_cache");
        // 在缓存池多放一个未勾选的临时文件 skip.dat，以及为已回写文件建初始旧基线
        std::fs::write(pool_vroot.join("skip.dat"), b"SKIP").unwrap();
        db.with(|c| {
            c.execute("UPDATE transfer_tasks SET keep_cache=1 WHERE id=?1", params![task_id])?;
            c.execute(
                "INSERT INTO mtime_baseline(version_id, scope, rel_path, size_bytes, mtime_ms)
                 VALUES(1, 'bg', 'save.dat', 1, 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        run_writeback(None, &db, task_id).unwrap();

        let alter = anchor::alter_dir(&vroot_repo);
        assert_eq!(std::fs::read(alter.join(BG_DIR).join("save.dat")).unwrap(), b"NEWSAVE");
        assert_eq!(std::fs::read(alter.join(BG_DIR).join("new.dat")).unwrap(), b"NEWFILE");
        assert!(pool_vroot.exists(), "仅同步存档不得删除缓存池副本");

        let (status, cache_n): (String, i64) = db
            .with(|c| {
                Ok((
                    c.query_row("SELECT status FROM transfer_tasks WHERE id=?1", params![task_id], |r| r.get(0))?,
                    c.query_row("SELECT COUNT(*) FROM cache_entries WHERE version_id=1", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(status, "done");
        assert_eq!(cache_n, 1, "cache_entries 应完好保留");

        // 再次检测：已同步的 save.dat / new.dat 已刷新基线不应再检出，未勾选的 skip.dat 仍检出
        let next = detect(&db, 1).unwrap();
        assert!(
            !next.files.iter().any(|f| f.rel_path == "save.dat" || f.rel_path == "new.dat"),
            "已同步文件基线应已刷新，实际: {:?}",
            next.files.iter().map(|f| &f.rel_path).collect::<Vec<_>>()
        );
        assert!(
            next.files.iter().any(|f| f.rel_path == "skip.dat"),
            "未勾选文件仍应检出"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_anchor_recovery_and_reconcile_self_heal() {
        let (db, base) = seed_db("cache_anchor_heal");
        let pool = cache::pool_root(&db).unwrap();
        let orig = pool.join("R01/G/Ver");
        std::fs::create_dir_all(&orig).unwrap();
        anchor::ensure_anchor(&orig, "g-uuid", "v-uuid").unwrap();

        // 1. 原路径存在时走快路径，不被同池副本抢占
        let dup = pool.join("R01/G/VerCopy");
        std::fs::create_dir_all(&dup).unwrap();
        anchor::ensure_anchor(&dup, "g-uuid", "v-uuid").unwrap();
        let res = cache::resolve_cache_version_root(&db, 1).unwrap();
        assert_eq!(
            res,
            cache::CacheDirResolution::Found {
                root: orig.clone(),
                dest_rel: "R01/G/Ver".into(),
                recovered: false,
            }
        );

        // 2. 删除副本并重命名原目录：resolve_cache_version_root 自动按锚点找回并写回 dest_rel
        std::fs::remove_dir_all(&dup).unwrap();
        let renamed = pool.join("R01/G_Renamed/Ver_Renamed");
        std::fs::create_dir_all(renamed.parent().unwrap()).unwrap();
        std::fs::rename(&orig, &renamed).unwrap();
        let res = cache::resolve_cache_version_root(&db, 1).unwrap();
        assert_eq!(
            res,
            cache::CacheDirResolution::Found {
                root: renamed.clone(),
                dest_rel: "R01/G_Renamed/Ver_Renamed".into(),
                recovered: true,
            }
        );

        // 3. 再次重命名并用 reconcile 对账：应自愈保持 status='ok'
        let renamed2 = pool.join("R01/G_Renamed/Ver_Renamed2");
        std::fs::rename(&renamed, &renamed2).unwrap();
        cache::reconcile(&db).unwrap();
        let (status, dest_rel): (String, String) = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT status, dest_rel FROM cache_entries WHERE version_id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(status, "ok");
        assert_eq!(dest_rel, "R01/G_Renamed/Ver_Renamed2");

        // 4. 彻底删除目录后对账：置 missing
        std::fs::remove_dir_all(&renamed2).unwrap();
        cache::reconcile(&db).unwrap();
        let status: String = db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT status FROM cache_entries WHERE version_id=1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(status, "missing");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn detect_with_options_allows_missing_bg_without_false_deleted() {
        let (db, base) = seed_db("detect_missing_bg");
        let ud_dir = base.join("user_saves");
        std::fs::create_dir_all(&ud_dir).unwrap();
        std::fs::write(ud_dir.join("new_ud.sav"), b"SAVE").unwrap();

        // 写入已入库 BG 与基线 BG、以及用户路径
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET user_path=?1 WHERE id=1",
                params![ud_dir.to_string_lossy().as_ref()],
            )?;
            c.execute(
                "INSERT INTO alter_files(version_id,scope,rel_path,size_bytes,hash,updated_at)
                 VALUES(1,'bg','bg_tracked.dat',3,'deadbeef','x')",
                [],
            )?;
            c.execute(
                "INSERT INTO mtime_baseline(version_id,scope,rel_path,size_bytes,mtime_ms)
                 VALUES(1,'bg','bg_base.dat',4,1000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // 缓存池目录不存在时：默认 detect 返回 CacheDirMissing
        let err = detect(&db, 1).unwrap_err();
        assert!(matches!(err, AppError::CacheDirMissing), "实际: {err}");

        // 降级检测：跳过 BG，不误报 deleted，正常检出 UD 改动
        let cand = detect_with_options(&db, 1, true).unwrap();
        assert!(cand.bg_missing);
        assert!(cand.deleted.is_empty(), "不应把 BG 误报为 deleted: {:?}", cand.deleted);
        assert_eq!(cand.files.len(), 1);
        assert_eq!(cand.files[0].scope, "ud");
        assert_eq!(cand.files[0].rel_path, "new_ud.sav");

        let _ = std::fs::remove_dir_all(&base);
    }
}
