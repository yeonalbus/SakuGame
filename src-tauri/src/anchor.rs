//! `.SakuAnchor.json` 锚点：生成、校验、重建、搬运源定位。
//! 依据：DSPlans/Specs/MVPv2.1技术规格.md §5
//!
//! 统一路径公式（两种布局通用）：
//! `<仓库根>/<version.relative_path>/SakuAlter/.SakuAnchor.json`
//! 紧凑型的 `version.relative_path` 等于游戏标识层路径，公式自动成立。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::cache::join_rel;
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::models::SakuAnchor;
use crate::scanner::extend_path;

pub const ALTER_DIR: &str = "SakuAlter";
pub const BG_DIR: &str = "BG";
pub const UD_DIR: &str = "UD";
pub const ANCHOR_FILE: &str = ".SakuAnchor.json";

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// blake3 hex（小写）
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// 文件内容 hash（blake3）
pub fn hash_file(path: &Path) -> AppResult<String> {
    let mut f = std::fs::File::open(extend_path(path))?;
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut f, &mut hasher)?;
    Ok(hasher.finalize().to_hex().to_string())
}

pub fn alter_dir(version_root: &Path) -> PathBuf {
    version_root.join(ALTER_DIR)
}

pub fn anchor_path(version_root: &Path) -> PathBuf {
    version_root.join(ALTER_DIR).join(ANCHOR_FILE)
}

pub fn read_anchor(path: &Path) -> Option<SakuAnchor> {
    let bytes = std::fs::read(extend_path(path)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 原子写（临时文件 + rename），避免半写锚点被误判
pub fn write_anchor(path: &Path, anchor: &SakuAnchor) -> AppResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(extend_path(parent))?;
    }
    let json = serde_json::to_vec_pretty(anchor)
        .map_err(|e| AppError::Internal(format!("序列化锚点失败: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(extend_path(&tmp), &json)?;
    std::fs::rename(extend_path(&tmp), extend_path(path))?;
    Ok(())
}

/// 锚点同步结果
pub struct AnchorSync {
    /// ok / created / rewritten / skipped
    pub state: &'static str,
    /// 落盘后锚点字节的 blake3；skipped 时为空
    pub hash: String,
    /// 锚点内的 `created_at`（Unix 秒；主页档案时间排序用）；skipped 时为空
    pub created_at: Option<i64>,
}

impl AnchorSync {
    fn skipped() -> Self {
        AnchorSync {
            state: "skipped",
            hash: String::new(),
            created_at: None,
        }
    }
}

/// 保证版本层根下有正确锚点。
/// **物理防线**：`version_root` 本身不存在时直接跳过，绝不允许通过 `create_dir_all` 反向重建已删除目录；
/// `SakuAlter` 不存在时仅创建这一层目录（`create_dir`）；写入失败（只读盘 / 网络）向上返回错误，
/// 由调用方按告警处理，不阻断扫描。
pub fn ensure_anchor(version_root: &Path, game_uuid: &str, version_uuid: &str) -> AppResult<AnchorSync> {
    if game_uuid.is_empty() || version_uuid.is_empty() {
        return Ok(AnchorSync::skipped());
    }
    if !extend_path(version_root).is_dir() {
        return Ok(AnchorSync::skipped());
    }
    let dir = alter_dir(version_root);
    if !extend_path(&dir).is_dir() {
        std::fs::create_dir(extend_path(&dir))?;
    }
    // v0.7.0：固定补齐 `SakuAlter/BG`、`SakuAlter/UD` 空骨架。
    // 纯 SSD 仓库原地直玩、永不搬运，也需要统一目录结构（为后续「入库」铺路）；
    // 已存在则原样保留，这里只建目录，绝不触碰其中内容。骨架创建失败只忽略，不影响锚点写入。
    for sub in [BG_DIR, UD_DIR] {
        let sub_dir = dir.join(sub);
        if !extend_path(&sub_dir).is_dir() {
            let _ = std::fs::create_dir(extend_path(&sub_dir));
        }
    }
    let path = dir.join(ANCHOR_FILE);
    let existing = read_anchor(&path);
    let need_write = match &existing {
        None => true,
        Some(a) => a.game_uuid != game_uuid || a.version_uuid != version_uuid,
    };
    let (state, created_at) = if need_write {
        let anchor = SakuAnchor {
            schema_version: app_version().to_string(),
            game_uuid: game_uuid.to_string(),
            version_uuid: version_uuid.to_string(),
            created_at: chrono::Utc::now().timestamp(),
        };
        write_anchor(&path, &anchor)?;
        if existing.is_some() {
            ("rewritten", Some(anchor.created_at))
        } else {
            ("created", Some(anchor.created_at))
        }
    } else {
        // !need_write 时 existing 必然为 Some（见上方 need_write 判定）
        ("ok", existing.as_ref().map(|a| a.created_at))
    };
    let bytes = std::fs::read(extend_path(&path)).unwrap_or_default();
    Ok(AnchorSync {
        state,
        hash: hash_bytes(&bytes),
        created_at,
    })
}

/// 锚点同步统计（扫描告警用）
#[derive(Debug, Default, Clone, Copy)]
pub struct SyncReport {
    /// 成功写入（created / rewritten / ok）的版本数
    pub written: u32,
    /// 写入失败（只读盘 / 权限 / 网络）的版本数
    pub failed: u32,
}

/// 扫描落库后同步整仓锚点（每个版本一个）。
/// 仅同步 `g.status='ok' AND v.status='ok'` 且磁盘目录确实存在的版本；单个版本写失败只计数，不中断其余版本。
pub fn sync_repository(
    db: &Db,
    repository_root: &Path,
    repository_id: i64,
) -> AppResult<SyncReport> {
    let rows: Vec<(i64, String, String, String)> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT v.id, v.relative_path, COALESCE(g.game_uuid,''), COALESCE(v.version_uuid,'')
             FROM game_versions v JOIN games g ON g.id = v.game_id
             WHERE g.repository_id=?1 AND g.status='ok' AND v.status='ok'",
        )?;
        let it = stmt.query_map(params![repository_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    sync_version_rows(db, repository_root, rows)
}

/// 单档案重扫后只同步该游戏下状态为 `ok` 且目录存在的版本锚点。
pub fn sync_game(
    db: &Db,
    repository_root: &Path,
    game_id: i64,
) -> AppResult<SyncReport> {
    let rows: Vec<(i64, String, String, String)> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT v.id, v.relative_path, COALESCE(g.game_uuid,''), COALESCE(v.version_uuid,'')
             FROM game_versions v JOIN games g ON g.id = v.game_id
             WHERE v.game_id=?1 AND g.status='ok' AND v.status='ok'",
        )?;
        let it = stmt.query_map(params![game_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    sync_version_rows(db, repository_root, rows)
}

fn sync_version_rows(
    db: &Db,
    repository_root: &Path,
    rows: Vec<(i64, String, String, String)>,
) -> AppResult<SyncReport> {
    let mut report = SyncReport::default();
    for (version_id, version_rel, game_uuid, version_uuid) in rows {
        let vroot = join_rel(repository_root, &version_rel);
        if !extend_path(&vroot).is_dir() {
            continue;
        }
        match ensure_anchor(&vroot, &game_uuid, &version_uuid) {
            Ok(sync) if sync.state == "skipped" => continue,
            Ok(sync) => {
                db.with(|conn| {
                    conn.execute(
                        "UPDATE game_versions
                         SET anchor_hash=?1, last_known_path=?2, anchor_created_at=?3
                         WHERE id=?4",
                        params![
                            sync.hash,
                            vroot.to_string_lossy().to_string(),
                            sync.created_at,
                            version_id
                        ],
                    )?;
                    Ok(())
                })?;
                report.written += 1;
            }
            // 只读盘 / 网络异常 / 权限：记告警，不影响扫描结果
            Err(_) => report.failed += 1,
        }
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// 源定位（点搬运时）
// ---------------------------------------------------------------------------

pub struct VersionLocation {
    pub version_rel: String,
    pub last_known_path: Option<String>,
    pub version_uuid: String,
    pub repository_id: i64,
}

pub fn load_location(db: &Db, version_id: i64) -> AppResult<VersionLocation> {
    db.with(|conn| {
        conn.query_row(
            "SELECT v.relative_path, v.last_known_path, COALESCE(v.version_uuid,''), g.repository_id
             FROM game_versions v JOIN games g ON g.id = v.game_id
             WHERE v.id=?1",
            params![version_id],
            |r| {
                Ok(VersionLocation {
                    version_rel: r.get(0)?,
                    last_known_path: r.get(1)?,
                    version_uuid: r.get(2)?,
                    repository_id: r.get(3)?,
                })
            },
        )
        .map_err(|_| AppError::VersionNotFound(version_id))
    })
}

/// 定位版本层根（绝对路径）。顺序：last_known_path 快路径 → 全库锚点兜底 → locator 回退。
pub fn resolve_version_root(db: &Db, version_id: i64) -> AppResult<PathBuf> {
    let loc = load_location(db, version_id)?;

    // 1. last_known_path 快路径
    if let Some(p) = loc.last_known_path.as_deref() {
        if !p.is_empty() {
            let root = PathBuf::from(p);
            if root.exists() {
                return Ok(root);
            }
        }
    }

    // 2. 全库锚点兜底（文件夹被移动/改名后仍能找到）
    if !loc.version_uuid.is_empty() {
        if let Some(found) = find_by_anchor(db, &loc.version_uuid)? {
            db.with(|conn| {
                conn.execute(
                    "UPDATE game_versions SET last_known_path=?1 WHERE id=?2",
                    params![found.to_string_lossy().to_string(), version_id],
                )?;
                Ok(())
            })?;
            return Ok(found);
        }
    }

    // 3. locator 回退（仓库自身的盘符/IP/主机名定位）
    let repo_root = crate::transfer::resolve_repo_root(db, loc.repository_id)?;
    Ok(join_rel(&repo_root, &loc.version_rel))
}

/// 遍历所有已登记仓库根，找 `version_uuid` 匹配的版本层根。
/// 只扫两层（`<root>/<游戏>/SakuAlter`、`<root>/<游戏>/<版本>/SakuAlter`），不递归内容。
fn find_by_anchor(db: &Db, version_uuid: &str) -> AppResult<Option<PathBuf>> {
    let roots: Vec<String> = db.with(|conn| {
        let mut stmt =
            conn.prepare("SELECT DISTINCT path_template FROM repository_locators")?;
        let it = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;

    for root in roots {
        let root_path = PathBuf::from(&root);
        let Ok(game_dirs) = std::fs::read_dir(extend_path(&root_path)) else {
            continue;
        };
        for game in game_dirs.flatten() {
            let game_path = game.path();
            if !game_path.is_dir() {
                continue;
            }
            // 紧凑型：<root>/<游戏>/SakuAlter
            if anchor_matches(&game_path, version_uuid) {
                return Ok(Some(game_path));
            }
            // 标准型：<root>/<游戏>/<版本>/SakuAlter
            let Ok(ver_dirs) = std::fs::read_dir(extend_path(&game_path)) else {
                continue;
            };
            for ver in ver_dirs.flatten() {
                let ver_path = ver.path();
                if ver_path.is_dir() && anchor_matches(&ver_path, version_uuid) {
                    return Ok(Some(ver_path));
                }
            }
        }
    }
    Ok(None)
}

fn anchor_matches(version_root: &Path, version_uuid: &str) -> bool {
    read_anchor(&anchor_path(version_root))
        .map(|a| a.version_uuid == version_uuid)
        .unwrap_or(false)
}

/// 扫描前加载「版本相对路径 → version_uuid」映射（供增量跳过用）。
/// 只包含 DB 里已存在且 uuid 非空的版本。
pub fn load_anchor_map(db: &Db, repository_id: i64) -> HashMap<String, String> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT v.relative_path, v.version_uuid FROM game_versions v
             JOIN games g ON g.id = v.game_id
             WHERE g.repository_id=?1 AND v.version_uuid IS NOT NULL AND v.version_uuid<>''",
        )?;
        let it = stmt.query_map(params![repository_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(it
            .filter_map(|r| r.ok())
            .collect::<HashMap<String, String>>())
    })
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_anchor_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 扫描期也要落锚点：SakuAlter 不存在时自动创建
    #[test]
    fn ensure_anchor_creates_alter_dir() {
        let dir = temp_dir("createdir");
        let sync = ensure_anchor(&dir, "g-1", "v-1").unwrap();
        assert_eq!(sync.state, "created");
        assert!(sync.created_at.is_some(), "created 时必须返回锚点创建时间");
        assert!(alter_dir(&dir).is_dir(), "扫描期应创建 SakuAlter 目录");
        assert_eq!(read_anchor(&anchor_path(&dir)).unwrap().version_uuid, "v-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.7.0：扫描 / 启动时固定补齐空的 `SakuAlter/BG`、`SakuAlter/UD` 骨架；
    /// 二次同步不覆盖、不删除其中已有内容
    #[test]
    fn ensure_anchor_creates_empty_bg_ud_skeleton() {
        let dir = temp_dir("skeleton");
        ensure_anchor(&dir, "g-1", "v-1").unwrap();
        let bg = alter_dir(&dir).join(BG_DIR);
        let ud = alter_dir(&dir).join(UD_DIR);
        assert!(bg.is_dir(), "应创建空的 SakuAlter/BG");
        assert!(ud.is_dir(), "应创建空的 SakuAlter/UD");
        assert_eq!(
            std::fs::read_dir(extend_path(&bg)).unwrap().count(),
            0,
            "BG 应为空目录"
        );
        assert_eq!(
            std::fs::read_dir(extend_path(&ud)).unwrap().count(),
            0,
            "UD 应为空目录"
        );

        // 往骨架里放东西后再同步：文件保持原样
        std::fs::write(bg.join("patch.txt"), b"keep").unwrap();
        ensure_anchor(&dir, "g-1", "v-1").unwrap();
        assert_eq!(
            std::fs::read(extend_path(&bg.join("patch.txt"))).unwrap(),
            b"keep",
            "同步锚点不得删除 / 覆盖 BG 内的用户文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写入失败（SakuAlter 无法创建）必须向上返回错误，由 sync_repository 计入告警
    #[test]
    fn ensure_anchor_reports_error_when_unwritable() {
        let dir = temp_dir("badroot");
        std::fs::write(dir.join(ALTER_DIR), b"x").unwrap(); // 用同名文件占位，使 SakuAlter 无法建目录
        assert!(
            ensure_anchor(&dir, "g-1", "v-1").is_err(),
            "无法创建 SakuAlter 目录时应返回错误"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 物理防线：版本目录本身不存在时直接跳过，绝不重建被删除的目录
    #[test]
    fn ensure_anchor_skips_when_version_root_missing() {
        let dir = temp_dir("missingroot");
        let deleted = dir.join("DeletedGame").join("Ver1.0");
        let sync = ensure_anchor(&deleted, "g-1", "v-1").unwrap();
        assert_eq!(sync.state, "skipped");
        assert!(sync.created_at.is_none(), "skipped 时不得携带创建时间");
        assert!(!deleted.exists(), "不得重建已删除的版本目录");
        assert!(!dir.join("DeletedGame").exists(), "不得重建已删除的游戏目录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// UUID 缺失（历史行未回填）时跳过，不写错误内容
    #[test]
    fn ensure_anchor_skips_without_uuid() {
        let dir = temp_dir("nouuid");
        let sync = ensure_anchor(&dir, "", "v-1").unwrap();
        assert_eq!(sync.state, "skipped");
        assert!(sync.created_at.is_none(), "skipped 时不得携带创建时间");
        assert!(!alter_dir(&dir).exists(), "无 UUID 时不应动仓库目录");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_anchor_creates_then_keeps() {
        let dir = temp_dir("create");
        std::fs::create_dir_all(alter_dir(&dir)).unwrap();

        let first = ensure_anchor(&dir, "g-1", "v-1").unwrap();
        assert_eq!(first.state, "created");
        assert!(!first.hash.is_empty());
        let anchor = read_anchor(&anchor_path(&dir)).expect("锚点应存在");
        assert_eq!(anchor.version_uuid, "v-1");
        assert_eq!(first.created_at, Some(anchor.created_at));

        let second = ensure_anchor(&dir, "g-1", "v-1").unwrap();
        assert_eq!(second.state, "ok");
        assert_eq!(second.hash, first.hash, "重复调用不应改写");
        assert_eq!(second.created_at, first.created_at, "已存在时应返回原创建时间");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_anchor_rewrites_on_uuid_drift() {
        let dir = temp_dir("rewrite");
        std::fs::create_dir_all(alter_dir(&dir)).unwrap();
        ensure_anchor(&dir, "g-1", "v-1").unwrap();

        let sync = ensure_anchor(&dir, "g-1", "v-2").unwrap();
        assert_eq!(sync.state, "rewritten");
        assert!(sync.created_at.is_some(), "rewritten 时应刷新创建时间");
        assert_eq!(read_anchor(&anchor_path(&dir)).unwrap().version_uuid, "v-2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_file_matches_hash_bytes() {
        let dir = temp_dir("hash");
        let f = dir.join("a.bin");
        std::fs::write(&f, b"hello-sakugame").unwrap();
        assert_eq!(
            hash_file(&f).unwrap(),
            hash_bytes(b"hello-sakugame"),
            "文件 hash 与字节 hash 必须同口径"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
