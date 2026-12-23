//! SQLite 持久化层。
//! 依据：DSPlans/MVPv1.1技术规格.md §5（schema v2）、§5 迁移说明（v1 数据不迁移）

use std::path::Path;
use std::sync::Mutex;

use chrono::Utc;
use rusqlite::{params, Connection};

use crate::error::{AppError, AppResult};

pub struct Db {
    pub conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> AppResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> AppResult<()> {
        let mut conn = self.conn.lock().map_err(|e| AppError::Internal(e.to_string()))?;

        // v1 → v1.1：不迁移，检测到旧结构（games 无 layout 列）即清空业务表重建
        if table_exists(&conn, "games")? && !table_has_column(&conn, "games", "layout")? {
            conn.execute_batch(DROP_V1_BUSINESS_TABLES)?;
        }

        conn.execute_batch(SCHEMA_MAIN)?;
        // v4 → v5：transfer_tasks 的 status CHECK 无法 ALTER，按「重命名 → 建新表 → 搬行 → 删旧表」重建
        if table_exists(&conn, "transfer_tasks")? && !table_has_column(&conn, "transfer_tasks", "direction")?
        {
            migrate_transfer_tasks_v5(&conn)?;
        }
        // v15 → v16：transfer_tasks 需放开 version_id 可空并支持 archive 方向，重建表保留历史行
        if table_exists(&conn, "transfer_tasks")?
            && !table_has_column(&conn, "transfer_tasks", "target_repository_id")?
        {
            migrate_transfer_tasks_v16(&mut conn)?;
        }
        conn.execute_batch(TABLE_TRANSFER_TASKS)?;
        conn.execute_batch(SCHEMA_TAIL)?;
        conn.execute_batch(INDEXES)?;
        // v3 → v4：repositories 补 cache_slot 列（CREATE TABLE IF NOT EXISTS 不会给旧表加列）
        if !table_has_column(&conn, "repositories", "cache_slot")? {
            conn.execute("ALTER TABLE repositories ADD COLUMN cache_slot INTEGER", [])?;
        }
        ensure_v21_columns(&conn)?;
        ensure_v9_columns(&conn)?;
        ensure_v10_columns(&conn)?;
        ensure_v12_columns(&conn)?;
        ensure_v13_columns(&conn)?;
        ensure_v14_columns(&conn)?;
        ensure_v15_columns(&conn)?;
        ensure_v17_columns(&conn)?;
        // v18 → v19：transfer_tasks 追加 keep_cache（1 = 仅同步存档不移出缓存，0 = 移出回写或其他任务）
        if !table_has_column(&conn, "transfer_tasks", "keep_cache")? {
            conn.execute(
                "ALTER TABLE transfer_tasks ADD COLUMN keep_cache INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // transfer_tasks 追加 failed_details（JSON 数组，记录每个失败文件的结构化原因）
        if !table_has_column(&conn, "transfer_tasks", "failed_details")? {
            conn.execute("ALTER TABLE transfer_tasks ADD COLUMN failed_details TEXT", [])?;
        }
        // v19 → v20：game_metadata 追加 source_url（元数据来源网址）；games 追加 custom_links_json（自定义网址条目）
        if table_exists(&conn, "game_metadata")?
            && !table_has_column(&conn, "game_metadata", "source_url")?
        {
            conn.execute(
                "ALTER TABLE game_metadata ADD COLUMN source_url TEXT",
                [],
            )?;
        }
        if !table_has_column(&conn, "games", "custom_links_json")? {
            conn.execute(
                "ALTER TABLE games ADD COLUMN custom_links_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        if !table_has_column(&conn, "games", "missing_resolved")? {
            conn.execute(
                "ALTER TABLE games ADD COLUMN missing_resolved INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !table_has_column(&conn, "games", "user_rating")? {
            conn.execute("ALTER TABLE games ADD COLUMN user_rating REAL", [])?;
        }
        // v22：game_versions 追加游玩期用户目录监听候选与探测时间
        if !table_has_column(&conn, "game_versions", "detected_user_paths_json")? {
            conn.execute(
                "ALTER TABLE game_versions ADD COLUMN detected_user_paths_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        if !table_has_column(&conn, "game_versions", "save_watch_checked_at")? {
            conn.execute(
                "ALTER TABLE game_versions ADD COLUMN save_watch_checked_at TEXT",
                [],
            )?;
        }
        // v7 → v8：game_metadata 追加 raw_tags_json（旧库缺列时补上；新库建表已含）
        if table_exists(&conn, "game_metadata")?
            && !table_has_column(&conn, "game_metadata", "raw_tags_json")?
        {
            conn.execute(
                "ALTER TABLE game_metadata ADD COLUMN raw_tags_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        migrate_meta_tags_v8(&mut conn)?;
        backfill_cache_slots(&conn)?;
        backfill_v21_uuids(&conn)?;
        conn.execute(
            "INSERT OR REPLACE INTO settings(key, value) VALUES('schema_version', ?1)",
            [SCHEMA_VERSION.to_string()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('root_excluded_dirs', ?1)",
            [DEFAULT_ROOT_EXCLUDED_DIRS],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('network_proxy_mode', 'manual')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('network_proxy_addr', '127.0.0.1:7897')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('network_download_video', '0')",
            [],
        )?;
        // v8：允许自签证书（兼容 SteamTools 等加速器，默认关闭）
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('network_allow_insecure_tls', '0')",
            [],
        )?;
        // v13：用户自定义语言词表（JSON 数组；默认 6 项内置在前端常量里，不入库）
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('custom_languages', '[]')",
            [],
        )?;
        // v22：游玩期用户目录监听顶层黑名单
        conn.execute(
            "INSERT OR IGNORE INTO settings(key, value) VALUES('save_watch_blacklist', ?1)",
            [DEFAULT_SAVE_WATCH_BLACKLIST],
        )?;
        Ok(())
    }

    pub fn now() -> String {
        Utc::now().to_rfc3339()
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> AppResult<T>) -> AppResult<T> {
        let conn = self.conn.lock().map_err(|e| AppError::Internal(e.to_string()))?;
        f(&conn)
    }

    pub fn with_mut<T>(&self, f: impl FnOnce(&mut Connection) -> AppResult<T>) -> AppResult<T> {
        let mut conn = self.conn.lock().map_err(|e| AppError::Internal(e.to_string()))?;
        f(&mut conn)
    }

    /// 读取字符串设置项
    pub fn get_setting(&self, key: &str) -> AppResult<Option<String>> {
        self.with(|conn| {
            let v = conn
                .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))
                .ok();
            Ok(v)
        })
    }

    /// 写入字符串设置项
    pub fn set_setting(&self, key: &str, value: &str) -> AppResult<()> {
        self.with(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO settings(key, value) VALUES(?1, ?2)",
                [key, value],
            )?;
            Ok(())
        })
    }
}

/// 当前 schema。所有表结构变更都必须追加版本号（见 settings.schema_version）。
/// v2（MVP v2）：追加 transfer_tasks / cache_entries，不破坏 v1.1 既有表。
/// v4：repositories 追加 cache_slot（缓存池槽位号，删库后空号可复用）。
/// v5（MVP v2.1）：transfer_tasks 追加 direction / stage 并放开 waiting_confirm、cancelled；
///     games 追加 game_uuid；game_versions 追加 version_uuid / last_known_path / anchor_hash / user_path；
///     追加 alter_files / mtime_baseline / writeback_packages。
/// v6（v0.3.0）：追加 game_metadata（在线元数据），默认初始化网络设置。
/// v7：games 追加 missing_resolved（失效弹窗「已找回」划线标记）。
/// v8（v0.4.0）：game_metadata 追加 raw_tags_json；存量 tags_json 一次性归一化为词表 genre_id。
/// v9（v0.5.0）：game_versions 追加 play_count / play_duration_secs（游玩次数与累计时长）。
/// v10（v0.5.0）：game_versions 追加 anchor_created_at（锚点首次创建时间，Unix 秒，主页排序用）。
/// v11（v0.5.0）：追加 collections / collection_games 两表（收藏架多对多归属）。
/// v12（v0.5.0）：collections 追加 pinned（置顶）与 cover_path（自定义封面）。
/// v13（v0.6.0 v2）：game_versions 追加 languages_json（版本语言多选）；
///     games 追加 user_notes_json（「我的随笔」分段手写内容）；settings 初始化 custom_languages。
/// v14（v0.7.0）：repositories 追加 storage_type（'hdd'/'ssd'，默认 'hdd'）。
/// v15（v0.7.0 v2）：game_versions 追加 launch_mode / launcher_ids_json / steam_appid。
/// v16（v0.8.0）：transfer_tasks 放宽 version_id 可空、direction 支持 archive，并追加
///     target_repository_id / cleanup_mode / keep_version_id / warning_message（整游戏入库任务）。
/// v17（v0.9.0）：game_versions 追加 last_played_at（最近游玩落盘时间）；
///     追加 algo_weights / eviction_events / recommend_feedback 三张算法状态表与索引。
/// v18（v1.0.0）：追加 global_notes 表（工具栏全局便签，支持置顶、Markdown 与本地配图）。
/// v19：transfer_tasks 追加 keep_cache 列（1 = 仅同步存档不移出缓存，0 = 移出回写或其他任务）。
/// v20：game_metadata 追加 source_url 列（元数据来源网址）；games 追加 custom_links_json 列（自定义网址条目）。
/// v21：games 追加 user_rating 列（用户评分 0.0~5.0，独立于社区评分 game_metadata.rating）。
/// v22：game_versions 追加 detected_user_paths_json / save_watch_checked_at（游玩期用户目录监听候选与探测时间）；
///     settings 初始化 save_watch_blacklist（顶层目录忽略名单，支持结尾 `*` 前缀通配）。
pub const SCHEMA_VERSION: i32 = 22;

/// 游玩期用户目录监听：默认顶层目录黑名单（JSON 数组；支持结尾 `*` 前缀通配，大小写不敏感）。
/// 严禁把 `My Games`、`RenPy`、`Godot`、`DefaultCompany`、`Unity` 等游戏合集目录列入其中。
pub const DEFAULT_SAVE_WATCH_BLACKLIST: &str = r##"["com.saku.sakugame","SakuGame","SogouPY*","MToolClient_*","baidunetdisk","BaiduYunGuanjia","Baidu","Notion","QuarkUpdater","utForpc","leigod","gemini","Microsoft","Windows","Google","Mozilla","Edge","BraveSoftware","Opera Software","NVIDIA","NVIDIA Corporation","AMD","Intel","D3DSCache","CrashDumps","Temp","Packages","ConnectedDevicesPlatform","ElevatedDiagnostics","Comms","PeerDistRepub","Diagnostics","FontCache","IconCache","OneDrive","Tencent","WeChat","QQ","Discord","Telegram Desktop","Slack","Steam","EpicGamesLauncher","pip","npm","npm-cache","pnpm","Yarn","uv","Code","Cursor","JetBrains","Adobe","Apple","Apple Computer","Clash","clash-verge","v2rayN","mihomo","360","Huorong","360Safe","Lenovo","ASUS","Dell","HP","Logitech","Razer","Corsair","SteelSeries","OBS Studio","obs-studio","Spotify","Netease","CloudMusic","bilibili","feishu","LarkShell","DingTalk","WPS Office","Kingsoft","Zoom","Teams","Anthropic","OpenAI","GitHub CLI","NuGet","Docker"]"##;

/// 仓库根级目录排除名单默认值（JSON 数组；支持结尾 `*` 前缀通配，大小写不敏感）
pub const DEFAULT_ROOT_EXCLUDED_DIRS: &str = r##"["#recycle","@eaDir","#snapshot","$RECYCLE.BIN","System Volume Information","lost+found",".Trash*",".DS_Store"]"##;

/// v1 旧业务表（清空重建用；按外键依赖顺序：先子表后主表）
const DROP_V1_BUSINESS_TABLES: &str = r#"
DROP TABLE IF EXISTS game_files;
DROP TABLE IF EXISTS game_version_files;
DROP TABLE IF EXISTS game_version_executables;
DROP TABLE IF EXISTS game_versions;
DROP TABLE IF EXISTS games;
DROP TABLE IF EXISTS blocklist;
"#;

const SCHEMA_MAIN: &str = r#"
PRAGMA foreign_keys = ON;

-- 仓库（路径条目）
CREATE TABLE IF NOT EXISTS repositories (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    name             TEXT    NOT NULL,
    share_name       TEXT,
    relative_root    TEXT    NOT NULL,
    active_locator   TEXT,
    created_at       TEXT    NOT NULL,
    last_scan_at     TEXT,
    is_offline       INTEGER NOT NULL DEFAULT 0,
    cache_slot       INTEGER,
    storage_type     TEXT    NOT NULL DEFAULT 'hdd' CHECK (storage_type IN ('hdd','ssd'))
);

-- 仓库定位项（D16：盘符 / IP / 主机名三定位项并存，按可达性探测）
CREATE TABLE IF NOT EXISTS repository_locators (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    kind          TEXT    NOT NULL CHECK (kind IN ('drive','ip','host')),
    path_template TEXT    NOT NULL,
    last_ok_at    TEXT,
    UNIQUE (repository_id, kind)
);

-- 游戏档案（= 游戏标识层，一层一条；v1.1 两层结构）
CREATE TABLE IF NOT EXISTS games (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id       INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    relative_path       TEXT    NOT NULL,
    layout              TEXT    NOT NULL CHECK (layout IN ('compact','standard')),
    display_name        TEXT    NOT NULL,
    game_code           TEXT,
    cover_path          TEXT,
    size_bytes          INTEGER NOT NULL DEFAULT 0,
    selected_version_id INTEGER,
    status              TEXT    NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','missing')),
    missing_resolved    INTEGER NOT NULL DEFAULT 0,
    user_notes_json     TEXT    NOT NULL DEFAULT '[]',
    custom_links_json   TEXT    NOT NULL DEFAULT '[]',
    user_rating         REAL,
    created_at          TEXT    NOT NULL,
    updated_at          TEXT    NOT NULL,
    UNIQUE (repository_id, relative_path)
);

-- 版本（= 版本标识层；紧凑型为游戏标识层自身）
CREATE TABLE IF NOT EXISTS game_versions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    game_id       INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    relative_path TEXT    NOT NULL,
    version_label TEXT    NOT NULL,
    display_name  TEXT    NOT NULL,
    note          TEXT,
    game_type     TEXT    NOT NULL CHECK (game_type IN ('folder','archive')),
    size_bytes    INTEGER NOT NULL DEFAULT 0,
    source        TEXT    NOT NULL DEFAULT 'scan' CHECK (source IN ('scan','manual')),
    status        TEXT    NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','missing')),
    created_at    TEXT    NOT NULL,
    updated_at    TEXT    NOT NULL,
    anchor_created_at INTEGER,
    languages_json TEXT   NOT NULL DEFAULT '[]',
    launch_mode   TEXT    NOT NULL DEFAULT 'direct',
    launcher_ids_json TEXT,
    steam_appid   TEXT,
    last_played_at TEXT,
    detected_user_paths_json TEXT NOT NULL DEFAULT '[]',
    save_watch_checked_at TEXT,
    UNIQUE (game_id, relative_path)
);

-- 版本内启动项候选 / 手填启动项
CREATE TABLE IF NOT EXISTS game_version_executables (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id    INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    relative_path TEXT    NOT NULL,
    file_name     TEXT    NOT NULL,
    size_bytes    INTEGER NOT NULL DEFAULT 0,
    is_selected   INTEGER NOT NULL DEFAULT 0,
    source        TEXT    NOT NULL CHECK (source IN ('scan','manual')),
    invalid       INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT    NOT NULL,
    UNIQUE (version_id, relative_path)
);

-- 版本内压缩包文件（v2 搬运依据；group_key 仅表示分卷组）
CREATE TABLE IF NOT EXISTS game_version_files (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    group_key  TEXT    NOT NULL,
    file_name  TEXT    NOT NULL,
    part_index INTEGER,
    size_bytes INTEGER NOT NULL,
    UNIQUE (version_id, file_name)
);

-- 黑名单（删除的档案 / 版本，防止重扫重复判定）
CREATE TABLE IF NOT EXISTS blocklist (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    kind          TEXT    NOT NULL CHECK (kind IN ('game','version')),
    relative_path TEXT    NOT NULL,
    created_at    TEXT    NOT NULL,
    UNIQUE (repository_id, kind, relative_path)
);

-- 扫描任务历史（留痕用于排查）
CREATE TABLE IF NOT EXISTS scan_jobs (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    started_at    TEXT    NOT NULL,
    finished_at   TEXT,
    status        TEXT    NOT NULL,
    found_count   INTEGER NOT NULL DEFAULT 0,
    warning_count INTEGER NOT NULL DEFAULT 0,
    error_message TEXT
);

-- 扫描断点（D10：暂停可续扫 / 进程退出保留断点）
CREATE TABLE IF NOT EXISTS scan_checkpoints (
    repository_id   INTEGER PRIMARY KEY REFERENCES repositories(id) ON DELETE CASCADE,
    next_index      INTEGER NOT NULL,
    total_entries   INTEGER NOT NULL,
    committed_games INTEGER NOT NULL DEFAULT 0,
    updated_at      TEXT    NOT NULL
);

-- 应用与判定相关设置（D12：判定参数必须可配置，不得写死）
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- 变更组文件（v2.1；scope：bg = 游戏本体，ud = 用户路径；回写后用新内容 hash 覆盖）
CREATE TABLE IF NOT EXISTS alter_files (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    scope      TEXT    NOT NULL CHECK (scope IN ('bg','ud')),
    rel_path   TEXT    NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    hash       TEXT    NOT NULL,
    updated_at TEXT    NOT NULL,
    UNIQUE (version_id, scope, rel_path)
);

-- mtime 基线（v2.1；注入后整体覆盖写，检测时与当前 mtime/size 比对）
CREATE TABLE IF NOT EXISTS mtime_baseline (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    scope      TEXT    NOT NULL CHECK (scope IN ('bg','ud')),
    rel_path   TEXT    NOT NULL,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    mtime_ms   INTEGER NOT NULL,
    UNIQUE (version_id, scope, rel_path)
);
"#;

/// 搬运任务（v2 建立；v2.1 追加 direction / stage，状态放开 waiting_confirm 与 cancelled；
/// v16 追加 archive 方向与 target_repository_id / cleanup_mode / keep_version_id / warning_message，
/// 且 version_id 可空：pull / writeback 必填，archive 固定 NULL、入池选定版本记在 keep_version_id）
const TABLE_TRANSFER_TASKS: &str = r#"
CREATE TABLE IF NOT EXISTS transfer_tasks (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id  INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    game_id        INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    version_id     INTEGER REFERENCES game_versions(id) ON DELETE CASCADE,
    repo_no        TEXT    NOT NULL,
    source_rel     TEXT    NOT NULL,
    dest_rel       TEXT    NOT NULL,
    total_bytes    INTEGER NOT NULL,
    total_files    INTEGER NOT NULL,
    written_bytes  INTEGER NOT NULL DEFAULT 0,
    written_files  INTEGER NOT NULL DEFAULT 0,
    concurrency    INTEGER NOT NULL,
    direction      TEXT    NOT NULL DEFAULT 'pull' CHECK (direction IN ('pull','writeback','archive')),
    stage          TEXT,
    status         TEXT    NOT NULL DEFAULT 'queued'
                   CHECK (status IN ('queued','running','paused','waiting_confirm','error','done','cancelled')),
    error_message  TEXT,
    failed_files   TEXT,
    failed_details TEXT,
    created_at     TEXT    NOT NULL,
    started_at     TEXT,
    finished_at    TEXT,
    updated_at     TEXT    NOT NULL,
    target_repository_id INTEGER REFERENCES repositories(id) ON DELETE CASCADE,
    cleanup_mode   TEXT CHECK (cleanup_mode IS NULL OR cleanup_mode IN ('delete','move_to_cache')),
    keep_version_id INTEGER,
    warning_message TEXT,
    keep_cache     INTEGER NOT NULL DEFAULT 0,
    CHECK (direction = 'archive' OR version_id IS NOT NULL)
);
"#;

const SCHEMA_TAIL: &str = r#"

-- 缓存记录（v2；已完成搬运的落点，对账用）
CREATE TABLE IF NOT EXISTS cache_entries (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    repository_id    INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
    game_id          INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    version_id       INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    repo_no          TEXT    NOT NULL,
    dest_rel         TEXT    NOT NULL,
    size_bytes       INTEGER NOT NULL,
    file_count       INTEGER NOT NULL,
    status           TEXT    NOT NULL DEFAULT 'ok' CHECK (status IN ('ok','missing')),
    created_at       TEXT    NOT NULL,
    last_verified_at TEXT,
    UNIQUE (version_id)
);

-- 回写包（v2.1；.waiting/<task_id>/ 的 DB 镜像，崩溃恢复依据）
CREATE TABLE IF NOT EXISTS writeback_packages (
    task_id    INTEGER PRIMARY KEY REFERENCES transfer_tasks(id) ON DELETE CASCADE,
    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
    stage      TEXT    NOT NULL,
    manifest   TEXT    NOT NULL,
    created_at TEXT    NOT NULL,
    updated_at TEXT    NOT NULL
);

-- 在线元数据（v0.3.0；按游戏标识层 game_id 绑定）
CREATE TABLE IF NOT EXISTS game_metadata (
    game_id         INTEGER PRIMARY KEY REFERENCES games(id) ON DELETE CASCADE,
    source          TEXT    NOT NULL DEFAULT 'manual',
    workno          TEXT,
    title           TEXT,
    work_type       TEXT,
    age_category    TEXT,
    series_name     TEXT,
    maker_name      TEXT,
    maker_id        TEXT,
    release_date    TEXT,
    rating          REAL,
    tags_json       TEXT    NOT NULL DEFAULT '[]',
    raw_tags_json   TEXT    NOT NULL DEFAULT '[]',
    creators_json   TEXT    NOT NULL DEFAULT '{}',
    details_json    TEXT    NOT NULL DEFAULT '[]',
    changelog_json  TEXT    NOT NULL DEFAULT '[]',
    cover_url       TEXT,
    cover_local     TEXT,
    thumb_url       TEXT,
    thumb_local     TEXT,
    samples_json    TEXT    NOT NULL DEFAULT '[]',
    videos_json     TEXT    NOT NULL DEFAULT '[]',
    source_url      TEXT,
    updated_at      TEXT    NOT NULL
);

-- 收藏夹（v11；多对多归属，一个游戏可同时属于多个收藏夹；v12 追加 pinned / cover_path）
CREATE TABLE IF NOT EXISTS collections (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    name       TEXT    NOT NULL COLLATE NOCASE UNIQUE,
    sort_order INTEGER NOT NULL DEFAULT 0,
    pinned     INTEGER NOT NULL DEFAULT 0,
    cover_path TEXT,
    created_at TEXT    NOT NULL,
    updated_at TEXT    NOT NULL
);

-- 收藏夹 ↔ 游戏档案关联（v11；游戏彻底删除时级联清理，失效不删）
CREATE TABLE IF NOT EXISTS collection_games (
    collection_id INTEGER NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    game_id       INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
    added_at      TEXT    NOT NULL,
    PRIMARY KEY (collection_id, game_id)
);

-- 算法权重（v17；model_key: eviction / rec_instant / rec_immersive）
CREATE TABLE IF NOT EXISTS algo_weights (
    model_key    TEXT PRIMARY KEY,
    weights_json TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);

-- 淘汰与后悔追踪（v17；user_unpicked 不是移出记录，后悔信号只匹配 recommended_accepted / user_picked）
CREATE TABLE IF NOT EXISTS eviction_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    version_id    INTEGER NOT NULL,
    game_id       INTEGER NOT NULL,
    action        TEXT    NOT NULL CHECK (action IN ('recommended_accepted','user_unpicked','user_picked','re_cached')),
    features_json TEXT    NOT NULL DEFAULT '[]',
    created_at    TEXT    NOT NULL
);

-- 抽卡曝光与反馈（v17；仅 dismissed 写 7 天 cooldown_until）
CREATE TABLE IF NOT EXISTS recommend_feedback (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    game_id        INTEGER NOT NULL,
    mode           TEXT    NOT NULL,
    action         TEXT    NOT NULL CHECK (action IN ('shown','clicked','launched','dismissed')),
    cooldown_until TEXT,
    created_at     TEXT    NOT NULL
);

-- 全局便签（v18；工具栏「便签」页，支持置顶、Markdown 与 SakuMeta\Notes 配图）
CREATE TABLE IF NOT EXISTS global_notes (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    title      TEXT    NOT NULL DEFAULT '',
    body       TEXT    NOT NULL DEFAULT '',
    markdown   INTEGER NOT NULL DEFAULT 0,
    pinned     INTEGER NOT NULL DEFAULT 0,
    image_path TEXT,
    created_at TEXT    NOT NULL,
    updated_at TEXT    NOT NULL
);
"#;

const INDEXES: &str = r#"
CREATE INDEX IF NOT EXISTS idx_games_repo_status  ON games(repository_id, status);
CREATE INDEX IF NOT EXISTS idx_games_display_name ON games(display_name);
CREATE INDEX IF NOT EXISTS idx_versions_game      ON game_versions(game_id);
CREATE INDEX IF NOT EXISTS idx_exes_version       ON game_version_executables(version_id);
CREATE INDEX IF NOT EXISTS idx_vfiles_version     ON game_version_files(version_id);
CREATE INDEX IF NOT EXISTS idx_blocklist_repo     ON blocklist(repository_id, kind);
CREATE UNIQUE INDEX IF NOT EXISTS uq_transfer_active
    ON transfer_tasks(version_id)
    WHERE version_id IS NOT NULL AND status IN ('queued','running','paused','waiting_confirm');
CREATE UNIQUE INDEX IF NOT EXISTS uq_archive_active
    ON transfer_tasks(game_id)
    WHERE direction = 'archive' AND status IN ('queued','running','paused','waiting_confirm');
CREATE INDEX IF NOT EXISTS idx_transfer_state   ON transfer_tasks(status);
CREATE INDEX IF NOT EXISTS idx_cache_repo       ON cache_entries(repository_id, status);
CREATE INDEX IF NOT EXISTS idx_cache_version    ON cache_entries(version_id);
CREATE INDEX IF NOT EXISTS idx_alter_version    ON alter_files(version_id, scope);
CREATE INDEX IF NOT EXISTS idx_baseline_version ON mtime_baseline(version_id, scope);
CREATE INDEX IF NOT EXISTS idx_collection_games_game_id ON collection_games(game_id);
CREATE INDEX IF NOT EXISTS idx_eviction_version ON eviction_events(version_id, created_at);
CREATE INDEX IF NOT EXISTS idx_rec_fb_game ON recommend_feedback(game_id, action, cooldown_until);
CREATE INDEX IF NOT EXISTS idx_global_notes_order ON global_notes(pinned DESC, updated_at DESC, id DESC);
"#;

fn table_exists(conn: &Connection, name: &str) -> AppResult<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> AppResult<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(cols.iter().any(|c| c.eq_ignore_ascii_case(column)))
}

/// v7 → v8：把 `game_metadata.tags_json` 中的中文标签 / 别名归一化为词表 `genre_id`。
///
/// `init_schema` 是列探测式幂等迁移（末尾无条件写回 `schema_version`），没有按版本号分支的钩子，
/// 因此一次性数据迁移用 `settings.meta_tags_normalized_v8 = '1'` 作标记：标记存在时直接跳过。
///
/// 归一化口径（与规格 L4.1 一致）：
/// - 已是有效 3 位 `genre_id` 且在词表内 → 保留；
/// - 中文原名 / 合规名 / 日英别名命中词表 → 转为对应 `genre_id`；
/// - 未命中词表的非标历史手敲标签 → 直接清理丢弃。
fn migrate_meta_tags_v8(conn: &mut Connection) -> AppResult<()> {
    let done = conn
        .query_row(
            "SELECT value FROM settings WHERE key='meta_tags_normalized_v8'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok();
    if done.as_deref() == Some("1") {
        return Ok(());
    }

    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT game_id, tags_json FROM game_metadata")?;
        let iter = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        iter.filter_map(|r| r.ok()).collect()
    };

    let catalog = crate::catalog::catalog();
    let tx = conn.transaction()?;
    for (game_id, tags_json) in rows {
        let items: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
        let normalized = catalog.normalize_tag_list(&items);
        let new_json = serde_json::to_string(&normalized).unwrap_or_else(|_| "[]".into());
        if new_json != tags_json {
            tx.execute(
                "UPDATE game_metadata SET tags_json=?1 WHERE game_id=?2",
                params![new_json, game_id],
            )?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO settings(key, value) VALUES('meta_tags_normalized_v8', '1')",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

/// v4 → v5：`transfer_tasks` 的 status CHECK 无法 ALTER，按「重命名 → 建新表 → 搬行 → 删旧表」重建。
/// 保留历史任务行（direction 统一回填 'pull'，stage 留空）。
fn migrate_transfer_tasks_v5(conn: &Connection) -> AppResult<()> {    conn.execute_batch(
        "DROP INDEX IF EXISTS uq_transfer_active;
         DROP INDEX IF EXISTS idx_transfer_state;
         ALTER TABLE transfer_tasks RENAME TO _transfer_tasks_v4;",
    )?;
    conn.execute_batch(TABLE_TRANSFER_TASKS)?;
    conn.execute_batch(
        "INSERT INTO transfer_tasks(id, repository_id, game_id, version_id, repo_no, source_rel,
             dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
             direction, stage, status, error_message, failed_files, created_at, started_at,
             finished_at, updated_at)
         SELECT id, repository_id, game_id, version_id, repo_no, source_rel,
             dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
             'pull', NULL, status, error_message, failed_files, created_at, started_at,
             finished_at, updated_at
         FROM _transfer_tasks_v4;
         DROP TABLE _transfer_tasks_v4;",
    )?;
    Ok(())
}

/// v15 → v16：`transfer_tasks` 重建（`version_id` 放空、`direction` 支持 `archive`、新增 4 列）。
///
/// `writeback_packages.task_id` 通过外键引用 `transfer_tasks(id)`，且 `Db::open` 时
/// `foreign_keys=ON`。因此不能照搬 v5 的「重命名旧表 → 建新表 → 插行 → 删旧表」——
/// 那会把子表外键重写到临时表名。这里按 SQLite 官方重建流程：
/// 事务外关闭外键 → 建新表 → 搬运行 → 替换旧表 → `foreign_key_check` → 恢复外键。
fn migrate_transfer_tasks_v16(conn: &mut Connection) -> AppResult<()> {
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let result = (|| -> AppResult<()> {
        let tx = conn.transaction()?;
        tx.execute_batch(
            "DROP INDEX IF EXISTS uq_transfer_active;
             DROP INDEX IF EXISTS uq_archive_active;
             DROP INDEX IF EXISTS idx_transfer_state;",
        )?;
        let ddl = TABLE_TRANSFER_TASKS.replacen(
            "CREATE TABLE IF NOT EXISTS transfer_tasks",
            "CREATE TABLE transfer_tasks__v16_new",
            1,
        );
        tx.execute_batch(&ddl)?;
        tx.execute_batch(
            "INSERT INTO transfer_tasks__v16_new(id, repository_id, game_id, version_id, repo_no, source_rel,
                 dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                 direction, stage, status, error_message, failed_files, created_at, started_at,
                 finished_at, updated_at, target_repository_id, cleanup_mode, keep_version_id, warning_message)
             SELECT id, repository_id, game_id, version_id, repo_no, source_rel,
                 dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                 direction, stage, status, error_message, failed_files, created_at, started_at,
                 finished_at, updated_at, NULL, NULL, NULL, NULL
             FROM transfer_tasks;
             DROP TABLE transfer_tasks;
             ALTER TABLE transfer_tasks__v16_new RENAME TO transfer_tasks;",
        )?;
        // 历史脏数据不得被带进新库：外键一致性先查再提交
        {
            let mut stmt = tx.prepare("PRAGMA foreign_key_check")?;
            let mut rows = stmt.query([])?;
            if let Some(row) = rows.next()? {
                let table: String = row.get(0).unwrap_or_default();
                return Err(AppError::Internal(format!(
                    "v16 迁移失败：{table} 存在外键约束不一致"
                )));
            }
        }
        tx.commit()?;
        Ok(())
    })();
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result
}

/// v2.1 补列：`games.game_uuid`、`game_versions.version_uuid / last_known_path / anchor_hash / user_path`
fn ensure_v21_columns(conn: &Connection) -> AppResult<()> {
    let adds: [(&str, &str); 5] = [
        ("games", "game_uuid"),
        ("game_versions", "version_uuid"),
        ("game_versions", "last_known_path"),
        ("game_versions", "anchor_hash"),
        ("game_versions", "user_path"),
    ];
    for (table, column) in adds {
        if !table_has_column(conn, table, column)? {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"), [])?;
        }
    }
    Ok(())
}

/// v8 → v9 补列：`game_versions.play_count / play_duration_secs`（游玩次数 / 累计时长，秒）。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；既有行默认补 0，历史统计不会被清空。
fn ensure_v9_columns(conn: &Connection) -> AppResult<()> {
    let adds: [(&str, &str); 2] = [
        ("game_versions", "play_count"),
        ("game_versions", "play_duration_secs"),
    ];
    for (table, column) in adds {
        if !table_has_column(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"),
                [],
            )?;
        }
    }
    Ok(())
}

/// v9 → v10 补列：`game_versions.anchor_created_at`（锚点首次创建时间，Unix 秒；主页排序用）。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；历史行留空（无锚点即缺失值沉底），
/// 由后续扫描同步锚点回填。
fn ensure_v10_columns(conn: &Connection) -> AppResult<()> {
    if !table_has_column(conn, "game_versions", "anchor_created_at")? {
        conn.execute(
            "ALTER TABLE game_versions ADD COLUMN anchor_created_at INTEGER",
            [],
        )?;
    }
    Ok(())
}

/// v11 → v12 补列：`collections.pinned`（置顶到侧栏）与 `collections.cover_path`（手动封面）。
fn ensure_v12_columns(conn: &Connection) -> AppResult<()> {
    if !table_has_column(conn, "collections", "pinned")? {
        conn.execute(
            "ALTER TABLE collections ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !table_has_column(conn, "collections", "cover_path")? {
        conn.execute(
            "ALTER TABLE collections ADD COLUMN cover_path TEXT",
            [],
        )?;
    }
    Ok(())
}

/// v12 → v13 补列：`game_versions.languages_json`（版本语言多选，JSON 数组）
/// 与 `games.user_notes_json`（「我的随笔」分段内容，JSON 数组）。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；既有行默认补空数组 `'[]'`。
fn ensure_v13_columns(conn: &Connection) -> AppResult<()> {
    let adds: [(&str, &str); 2] = [
        ("game_versions", "languages_json"),
        ("games", "user_notes_json"),
    ];
    for (table, column) in adds {
        if !table_has_column(conn, table, column)? {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} TEXT NOT NULL DEFAULT '[]'"),
                [],
            )?;
        }
    }
    Ok(())
}

/// v13 → v14 补列：`repositories.storage_type`（仓库存储类型，`hdd` / `ssd`，默认 `hdd`）。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；老库升级后所有仓库默认按 `hdd` 处理，
/// 与升级前行为一致（SQLite 的 ALTER 无法补 CHECK，取值校验由命令层兜住）。
fn ensure_v14_columns(conn: &Connection) -> AppResult<()> {
    if !table_has_column(conn, "repositories", "storage_type")? {
        conn.execute(
            "ALTER TABLE repositories ADD COLUMN storage_type TEXT NOT NULL DEFAULT 'hdd'",
            [],
        )?;
    }
    Ok(())
}

/// v14 → v15 补列：`game_versions.launch_mode`（版本启动方式，`direct` / `steam` / `plugins`）/
/// `launcher_ids_json`（插件启动器组合，`"<plugin_id>:<launcher_id>"` JSON 数组）/ `steam_appid`。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；老库升级后既有版本一律按原生直启处理，
/// `launcher_ids_json` / `steam_appid` 留 NULL（SQLite 的 ALTER 无法补 CHECK，取值校验由命令层兜住）。
fn ensure_v15_columns(conn: &Connection) -> AppResult<()> {
    if !table_has_column(conn, "game_versions", "launch_mode")? {
        conn.execute(
            "ALTER TABLE game_versions ADD COLUMN launch_mode TEXT NOT NULL DEFAULT 'direct'",
            [],
        )?;
    }
    for column in ["launcher_ids_json", "steam_appid"] {
        if !table_has_column(conn, "game_versions", column)? {
            conn.execute(
                &format!("ALTER TABLE game_versions ADD COLUMN {column} TEXT"),
                [],
            )?;
        }
    }
    Ok(())
}

/// v16 → v17 补列：`game_versions.last_played_at`（最近游玩落盘时间，RFC3339；画像与淘汰近期度用）。
///
/// 走列探测 + ALTER，新库老库共用一条幂等路径；历史行留 NULL，
/// 由 `recommend.rs` 按「有历史统计回退 updated_at → created_at，从未玩过按无交互」口径处理。
fn ensure_v17_columns(conn: &Connection) -> AppResult<()> {
    if !table_has_column(conn, "game_versions", "last_played_at")? {
        conn.execute(
            "ALTER TABLE game_versions ADD COLUMN last_played_at TEXT",
            [],
        )?;
    }
    Ok(())
}

/// 给缺 UUID 的历史行补 UUID v4（v2.1 首次启动时一次性完成）
fn backfill_v21_uuids(conn: &Connection) -> AppResult<()> {
    for (table, column) in [("games", "game_uuid"), ("game_versions", "version_uuid")] {
        let ids: Vec<i64> = {
            let mut stmt =
                conn.prepare(&format!("SELECT id FROM {table} WHERE {column} IS NULL OR {column}=''"))?;
            let it = stmt.query_map([], |r| r.get(0))?;
            it.filter_map(|r| r.ok()).collect()
        };
        for id in ids {
            conn.execute(
                &format!("UPDATE {table} SET {column}=?1 WHERE id=?2"),
                params![uuid::Uuid::new_v4().to_string(), id],
            )?;
        }
    }
    Ok(())
}

/// 给缺 `cache_slot` 的仓库补号：按 id 顺序取最小可用槽位，避免历史删除造成跳号。
fn backfill_cache_slots(conn: &Connection) -> AppResult<()> {
    let ids: Vec<i64> = {
        let mut stmt =
            conn.prepare("SELECT id FROM repositories WHERE cache_slot IS NULL ORDER BY id")?;
        let it = stmt.query_map([], |r| r.get(0))?;
        it.filter_map(|r| r.ok()).collect()
    };
    if ids.is_empty() {
        return Ok(());
    }
    let mut used: Vec<i64> = {
        let mut stmt =
            conn.prepare("SELECT cache_slot FROM repositories WHERE cache_slot IS NOT NULL")?;
        let it = stmt.query_map([], |r| r.get(0))?;
        it.filter_map(|r| r.ok()).collect()
    };
    used.sort_unstable();
    for id in ids {
        let mut n = 1i64;
        while used.contains(&n) {
            n += 1;
        }
        conn.execute("UPDATE repositories SET cache_slot=?1 WHERE id=?2", [n, id])?;
        used.push(n);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> (Db, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_db_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        (Db::open(&path).expect("open db"), dir)
    }

    /// ACC-CON-01 / D19 护栏：games 表不得含 exe 字段、不得含版本号字段
    #[test]
    fn schema_v2_columns() {
        let (db, dir) = temp_db("cols");
        db.with(|c| {
            let mut stmt = c.prepare("PRAGMA table_info(games)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(|r| r.ok())
                .collect();
            assert!(cols.iter().any(|c| c == "layout"), "games 应有 layout 列: {cols:?}");
            assert!(
                !cols.iter().any(|c| c.to_lowercase().contains("exe")),
                "games 不得有 exe 字段（D19）"
            );
            assert!(
                !cols.iter().any(|c| c.to_lowercase().contains("version_id") && c != "selected_version_id"),
                "除 selected_version_id 外不得有版本关联列"
            );

            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
                 ('game_versions','game_version_executables','game_version_files','blocklist')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 4, "v2 应建齐版本 / 可执行文件 / 压缩包 / 黑名单四张表");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// schema_version 与默认目录排除名单已写入
    #[test]
    fn schema_meta_written() {
        let (db, dir) = temp_db("meta");
        assert_eq!(
            db.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        db.with(|c| {
            assert!(table_has_column(c, "games", "missing_resolved")?);
            Ok(())
        })
        .unwrap();
        let excluded = db.get_setting("root_excluded_dirs").unwrap().unwrap();
        assert!(excluded.contains("#recycle") && excluded.contains("@eaDir"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v7 旧库（game_metadata 无 raw_tags_json，tags_json 存中文标签）
    /// → v8 迁移：补列、中文标签转 genre_id、非标历史标签清理、只跑一次
    #[test]
    fn migrate_v7_meta_tags_to_genre_ids() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_meta_v8_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v7.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE game_metadata(
                    game_id INTEGER PRIMARY KEY,
                    source TEXT NOT NULL DEFAULT 'manual', workno TEXT, title TEXT,
                    work_type TEXT, age_category TEXT, series_name TEXT, maker_name TEXT,
                    maker_id TEXT, release_date TEXT, rating REAL,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    creators_json TEXT NOT NULL DEFAULT '{}',
                    details_json TEXT NOT NULL DEFAULT '[]',
                    changelog_json TEXT NOT NULL DEFAULT '[]',
                    cover_url TEXT, cover_local TEXT, thumb_url TEXT, thumb_local TEXT,
                    samples_json TEXT NOT NULL DEFAULT '[]',
                    videos_json TEXT NOT NULL DEFAULT '[]',
                    updated_at TEXT NOT NULL);
                 INSERT INTO game_metadata(game_id,title,tags_json,updated_at) VALUES
                    (1,'A','[\"运动/体育\",\"科幻\",\"像素\",\"某个手敲标签\"]','x'),
                    (2,'B','[\"011\",\"010\",\"不存在的标签\"]','x'),
                    (3,'C','[]','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "game_metadata", "raw_tags_json")?);
            let tags = |id: i64| -> AppResult<Vec<String>> {
                let s: String =
                    c.query_row("SELECT tags_json FROM game_metadata WHERE game_id=?1", [id], |r| {
                        r.get(0)
                    })?;
                Ok(serde_json::from_str(&s).unwrap_or_default())
            };
            assert_eq!(tags(1)?, vec!["011", "010", "431"], "中文名应转 genre_id 且去重");
            assert_eq!(tags(2)?, vec!["011", "010"], "已是 id 的保留，非标标签清理");
            assert!(tags(3)?.is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.get_setting("meta_tags_normalized_v8").unwrap().as_deref(),
            Some("1")
        );

        // 二次打开：标记已写入，不重复迁移；schema_version 已是当前版本
        let db2 = Db::open(&path).unwrap();
        assert_eq!(
            db2.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v8 旧库（game_versions 无 play_count / play_duration_secs）
    /// → v9 迁移：补两列、默认 0、既有行与数据不丢、二次打开幂等
    #[test]
    fn migrate_v8_adds_play_columns() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v8_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v8.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT,
                    missing_resolved INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT);
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "game_versions", "play_count")?);
            assert!(table_has_column(c, "game_versions", "play_duration_secs")?);
            let (count, secs): (i64, i64) = c.query_row(
                "SELECT play_count, play_duration_secs FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((count, secs), (0, 0), "历史行默认补 0");
            let n: i64 = c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?;
            assert_eq!(n, 1, "既有行不得丢失");
            Ok(())
        })
        .unwrap();

        // 二次打开：列已存在，不重复 ALTER；统计值原样保留
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET play_count=7, play_duration_secs=1234 WHERE id=1",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let (count, secs): (i64, i64) = c.query_row(
                "SELECT play_count, play_duration_secs FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!((count, secs), (7, 1234));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db2.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v9 旧库（game_versions 无 anchor_created_at）
    /// → v10 迁移：补列、历史行 NULL、既有行不丢、二次打开幂等、schema_version 为当前版本
    #[test]
    fn migrate_v9_adds_anchor_created_at() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v9_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v9.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT,
                    missing_resolved INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "game_versions", "anchor_created_at")?);
            let value: Option<i64> = c.query_row(
                "SELECT anchor_created_at FROM game_versions WHERE id=1",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(value, None, "历史行 anchor_created_at 必须为 NULL");
            let n: i64 = c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?;
            assert_eq!(n, 1, "既有行不得丢失");
            Ok(())
        })
        .unwrap();

        // 二次打开：列已存在，不重复 ALTER；写入值原样保留
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET anchor_created_at=1750000000 WHERE id=1",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let value: Option<i64> = c.query_row(
                "SELECT anchor_created_at FROM game_versions WHERE id=1",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(value, Some(1_750_000_000));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db2.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v4 旧库（transfer_tasks 无 direction 列）→ 重建表并保留历史行
    #[test]
    fn migrate_v4_transfer_tasks_keeps_rows() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v4.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT);
                 CREATE TABLE game_versions(id INTEGER PRIMARY KEY, game_id INTEGER,
                    relative_path TEXT, version_label TEXT, display_name TEXT, note TEXT,
                    game_type TEXT, size_bytes INTEGER, source TEXT, status TEXT,
                    created_at TEXT, updated_at TEXT);
                 CREATE TABLE transfer_tasks(
                    id INTEGER PRIMARY KEY AUTOINCREMENT, repository_id INTEGER NOT NULL,
                    game_id INTEGER NOT NULL, version_id INTEGER NOT NULL, repo_no TEXT NOT NULL,
                    source_rel TEXT NOT NULL, dest_rel TEXT NOT NULL, total_bytes INTEGER NOT NULL,
                    total_files INTEGER NOT NULL, written_bytes INTEGER NOT NULL DEFAULT 0,
                    written_files INTEGER NOT NULL DEFAULT 0, concurrency INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'queued'
                      CHECK (status IN ('queued','running','paused','error','done','cancelled')),
                    error_message TEXT, failed_files TEXT, created_at TEXT NOT NULL,
                    started_at TEXT, finished_at TEXT, updated_at TEXT NOT NULL);
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x');
                 INSERT INTO transfer_tasks(id,repository_id,game_id,version_id,repo_no,source_rel,
                    dest_rel,total_bytes,total_files,concurrency,status,created_at,updated_at)
                    VALUES(7,1,1,1,'R01','G/Ver','R01/G/Ver',10,1,4,'done','x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            let (dir_col, stage_col) = (
                table_has_column(c, "transfer_tasks", "direction")?,
                table_has_column(c, "transfer_tasks", "stage")?,
            );
            assert!(dir_col && stage_col, "应补出 direction / stage 列");
            let (n, direction): (i64, String) = c.query_row(
                "SELECT COUNT(*), COALESCE(MIN(direction),'') FROM transfer_tasks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(n, 1, "历史行必须保留");
            assert_eq!(direction, "pull", "历史行 direction 回填 pull");
            // 新状态值必须可用
            c.execute(
                "INSERT INTO transfer_tasks(repository_id,game_id,version_id,repo_no,source_rel,
                    dest_rel,total_bytes,total_files,concurrency,direction,stage,status,
                    created_at,updated_at)
                 VALUES(1,1,1,'R01','G/Ver','R01/G/Ver',1,1,4,'writeback','waiting_confirm',
                    'waiting_confirm','x','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v15 旧库（transfer_tasks 无 target_repository_id 等 v16 列）→ v16 迁移：
    /// 历史任务行完整保留、writeback_packages 外键仍指向 transfer_tasks、archive 任务可落库、二次打开幂等
    #[test]
    fn migrate_v15_transfer_tasks_to_v16_keeps_rows_and_fks() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v16_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v15.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER,
                    storage_type TEXT NOT NULL DEFAULT 'hdd');
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT,
                    missing_resolved INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE game_versions(id INTEGER PRIMARY KEY, game_id INTEGER,
                    relative_path TEXT, version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT, updated_at TEXT);
                 CREATE TABLE transfer_tasks(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    repository_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
                    game_id INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
                    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
                    repo_no TEXT NOT NULL, source_rel TEXT NOT NULL, dest_rel TEXT NOT NULL,
                    total_bytes INTEGER NOT NULL, total_files INTEGER NOT NULL,
                    written_bytes INTEGER NOT NULL DEFAULT 0, written_files INTEGER NOT NULL DEFAULT 0,
                    concurrency INTEGER NOT NULL,
                    direction TEXT NOT NULL DEFAULT 'pull' CHECK (direction IN ('pull','writeback')),
                    stage TEXT,
                    status TEXT NOT NULL DEFAULT 'queued'
                      CHECK (status IN ('queued','running','paused','waiting_confirm','error','done','cancelled')),
                    error_message TEXT, failed_files TEXT, created_at TEXT NOT NULL,
                    started_at TEXT, finished_at TEXT, updated_at TEXT NOT NULL);
                 CREATE TABLE writeback_packages(
                    task_id INTEGER PRIMARY KEY REFERENCES transfer_tasks(id) ON DELETE CASCADE,
                    version_id INTEGER NOT NULL REFERENCES game_versions(id) ON DELETE CASCADE,
                    stage TEXT NOT NULL, manifest TEXT NOT NULL,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
                 CREATE UNIQUE INDEX uq_transfer_active ON transfer_tasks(version_id)
                    WHERE status IN ('queued','running','paused','waiting_confirm');
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x');
                 INSERT INTO transfer_tasks(id,repository_id,game_id,version_id,repo_no,source_rel,
                    dest_rel,total_bytes,total_files,concurrency,status,direction,created_at,updated_at)
                    VALUES(7,1,1,1,'R01','G/Ver','R01/G/Ver',10,1,4,'done','pull','x','x');
                 INSERT INTO transfer_tasks(id,repository_id,game_id,version_id,repo_no,source_rel,
                    dest_rel,total_bytes,total_files,concurrency,status,direction,stage,created_at,updated_at)
                    VALUES(8,1,1,1,'R01','G/Ver','R01/G/Ver',10,1,4,'paused','writeback','extract','x','x');
                 INSERT INTO writeback_packages(task_id,version_id,stage,manifest,created_at,updated_at)
                    VALUES(8,1,'detected','{}','x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "transfer_tasks", "target_repository_id")?);
            assert!(table_has_column(c, "transfer_tasks", "cleanup_mode")?);
            assert!(table_has_column(c, "transfer_tasks", "keep_version_id")?);
            assert!(table_has_column(c, "transfer_tasks", "warning_message")?);
            let n: i64 = c.query_row("SELECT COUNT(*) FROM transfer_tasks", [], |r| r.get(0))?;
            assert_eq!(n, 2, "历史行必须完整保留");
            let pkg: i64 = c.query_row(
                "SELECT COUNT(*) FROM writeback_packages WHERE task_id=8",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(pkg, 1, "回写包行必须保留");
            // writeback_packages 外键仍生效（引用不存在的任务应被拒绝）
            let bad = c.execute(
                "INSERT INTO writeback_packages(task_id,version_id,stage,manifest,created_at,updated_at)
                 VALUES(999,1,'detected','{}','x','x')",
                [],
            );
            assert!(bad.is_err(), "writeback_packages 外键必须仍指向 transfer_tasks");
            // 删除任务应级联清 writeback_packages
            c.execute("DELETE FROM transfer_tasks WHERE id=8", [])?;
            let left: i64 = c.query_row("SELECT COUNT(*) FROM writeback_packages", [], |r| r.get(0))?;
            assert_eq!(left, 0, "删除任务应级联清理回写包");
            // archive 任务：version_id 为 NULL 可插入
            c.execute(
                "INSERT INTO transfer_tasks(repository_id,game_id,version_id,repo_no,source_rel,dest_rel,
                    total_bytes,total_files,concurrency,direction,status,created_at,updated_at,
                    cleanup_mode,keep_version_id)
                 VALUES(1,1,NULL,'R01','G','G',100,2,1,'archive','queued','x','x','delete',1)",
                [],
            )?;
            // pull / writeback 缺 version_id 必须被 CHECK 拦住
            let bad_pull = c.execute(
                "INSERT INTO transfer_tasks(repository_id,game_id,version_id,repo_no,source_rel,dest_rel,
                    total_bytes,total_files,concurrency,direction,status,created_at,updated_at)
                 VALUES(1,1,NULL,'R01','G','G',1,1,4,'pull','queued','x','x')",
                [],
            );
            assert!(bad_pull.is_err(), "pull 任务 version_id 不得为空");
            let idx: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='uq_archive_active'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(idx, 1, "archive 活跃唯一索引应存在");
            Ok(())
        })
        .unwrap();

        // 二次打开幂等
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM transfer_tasks WHERE direction='archive'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 1, "二次打开不得丢失历史行");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v5 新列与新表齐备，且历史行 UUID 已回填
    #[test]
    fn schema_v5_columns_and_uuids() {
        let (db, dir) = temp_db("v5");
        db.with(|c| {
            assert!(table_has_column(c, "games", "game_uuid")?);
            for col in ["version_uuid", "last_known_path", "anchor_hash", "user_path"] {
                assert!(table_has_column(c, "game_versions", col)?, "缺列 {col}");
            }
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
                 ('alter_files','mtime_baseline','writeback_packages')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 3, "v2.1 三张新表应建齐");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v11 新库：collections / collection_games 两表与索引齐备，
    /// 名称不区分大小写唯一，删档案级联清关联
    #[test]
    fn schema_v11_collections_tables() {
        let (db, dir) = temp_db("v11");
        db.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
                 ('collections','collection_games')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 2, "v11 两张收藏夹表应建齐");
            let idx: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
                 AND name='idx_collection_games_game_id'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(idx, 1, "collection_games(game_id) 索引应存在");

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
                "INSERT INTO collections(id, name, sort_order, created_at, updated_at)
                 VALUES(1,'Action',0,'x','x')",
                [],
            )?;
            // COLLATE NOCASE UNIQUE：大小写不同视为重名
            let dup = c.execute(
                "INSERT INTO collections(name, sort_order, created_at, updated_at)
                 VALUES('action',1,'x','x')",
                [],
            );
            assert!(dup.is_err(), "同名（大小写不同）必须被 UNIQUE 拦截");

            c.execute(
                "INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(1,1,'x')",
                [],
            )?;
            c.execute("DELETE FROM games WHERE id=1", [])?;
            let left: i64 = c.query_row("SELECT COUNT(*) FROM collection_games", [], |r| r.get(0))?;
            assert_eq!(left, 0, "删档案应级联清空收藏关联");
            // 删收藏夹只级联清关联，不动 games
            c.execute("INSERT INTO games(id, repository_id, relative_path, layout, display_name,
                    size_bytes, status, created_at, updated_at)
                 VALUES(2,1,'G2','standard','G2',0,'ok','x','x')", [])?;
            c.execute(
                "INSERT INTO collection_games(collection_id, game_id, added_at) VALUES(1,2,'x')",
                [],
            )?;
            c.execute("DELETE FROM collections WHERE id=1", [])?;
            let games: i64 = c.query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))?;
            assert_eq!(games, 1, "删收藏夹不得删除游戏档案");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v10 旧库（无收藏夹两表）→ v11 迁移：补两表与索引、既有行不丢、二次打开幂等
    #[test]
    fn migrate_v10_adds_collections_tables() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v11_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v10.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, missing_resolved INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT, updated_at TEXT);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0,
                    anchor_created_at INTEGER);
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            let n: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
                 ('collections','collection_games')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 2, "v10 → v11 应补出两张收藏夹表");
            let games: i64 = c.query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))?;
            let versions: i64 =
                c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?;
            assert_eq!((games, versions), (1, 1), "既有行不得丢失");
            Ok(())
        })
        .unwrap();

        // 二次打开：幂等，不重复建表，schema_version 为当前版本
        let db2 = Db::open(&path).unwrap();
        assert_eq!(
            db2.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v11 旧库（collections 无 pinned / cover_path）→ v12 迁移：补两列、默认 0 / NULL
    #[test]
    fn migrate_v11_adds_collection_pin_and_cover() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v12_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v11.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, missing_resolved INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT, updated_at TEXT);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0,
                    anchor_created_at INTEGER);
                 CREATE TABLE collections(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
                 INSERT INTO collections(id,name,sort_order,created_at,updated_at)
                    VALUES(1,'既有收藏',0,'x','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "collections", "pinned")?);
            assert!(table_has_column(c, "collections", "cover_path")?);
            let (pinned, cov): (i64, Option<String>) = c.query_row(
                "SELECT pinned, cover_path FROM collections WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(pinned, 0);
            assert!(cov.is_none());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v12 旧库（games 无 user_notes_json / game_versions 无 languages_json）
    /// → v13 迁移：补两列、既有行默认 `'[]'`、业务字段与元数据零丢失、
    /// settings.custom_languages 初始化、二次打开幂等。
    #[test]
    fn migrate_v12_adds_languages_and_user_notes() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v13_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v12.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, missing_resolved INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT, updated_at TEXT);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0,
                    anchor_created_at INTEGER);
                 CREATE TABLE game_metadata(
                    game_id INTEGER PRIMARY KEY, source TEXT NOT NULL DEFAULT 'manual',
                    workno TEXT, title TEXT, work_type TEXT, age_category TEXT, series_name TEXT,
                    maker_name TEXT, maker_id TEXT, release_date TEXT, rating REAL,
                    tags_json TEXT NOT NULL DEFAULT '[]', raw_tags_json TEXT NOT NULL DEFAULT '[]',
                    creators_json TEXT NOT NULL DEFAULT '{}',
                    details_json TEXT NOT NULL DEFAULT '[]',
                    changelog_json TEXT NOT NULL DEFAULT '[]',
                    cover_url TEXT, cover_local TEXT, thumb_url TEXT, thumb_local TEXT,
                    samples_json TEXT NOT NULL DEFAULT '[]',
                    videos_json TEXT NOT NULL DEFAULT '[]', updated_at TEXT NOT NULL);
                 INSERT INTO repositories(id,name,relative_root,created_at)
                    VALUES(1,'旧库','D:/repo','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at)
                    VALUES(1,1,'GameA','standard','旧游戏',123,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,note,
                    game_type,size_bytes,source,status,created_at,updated_at,
                    play_count,play_duration_secs)
                    VALUES(1,1,'GameA/Ver1','Ver1','正式版','旧备注','folder',123,'scan','ok',
                           'x','x',7,99);
                 INSERT INTO game_metadata(game_id,title,workno,updated_at)
                    VALUES(1,'旧标题','ABC00000001','x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "game_versions", "languages_json")?);
            assert!(table_has_column(c, "games", "user_notes_json")?);
            // 既有行补默认空数组
            let (langs, notes): (String, String) = c.query_row(
                "SELECT v.languages_json, g.user_notes_json
                   FROM game_versions v JOIN games g ON g.id = v.game_id WHERE v.id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(langs, "[]");
            assert_eq!(notes, "[]");
            // 业务字段与游玩统计零丢失
            let (name, note, count): (String, Option<String>, i64) = c.query_row(
                "SELECT display_name, note, play_count FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(name, "正式版");
            assert_eq!(note.as_deref(), Some("旧备注"));
            assert_eq!(count, 7);
            // 在线元数据零丢失
            let meta_title: String =
                c.query_row("SELECT title FROM game_metadata WHERE game_id=1", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(meta_title, "旧标题");
            // 自定义语言词表初始化
            let custom: String = c.query_row(
                "SELECT value FROM settings WHERE key='custom_languages'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(custom, "[]");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );

        // 二次打开：幂等，不重复迁移、不丢数据
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM game_versions", [], |r| r.get(0))?;
            assert_eq!(n, 1);
            let custom: String = c.query_row(
                "SELECT value FROM settings WHERE key='custom_languages'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(custom, "[]");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v13 旧库（repositories 无 storage_type）
    /// → v14 迁移：补列、历史行默认 `'hdd'`、业务字段零丢失、二次打开幂等；
    /// 新库建表带 `CHECK (storage_type IN ('hdd','ssd'))`。
    #[test]
    fn migrate_v13_adds_repository_storage_type() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v14_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v13.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER);
                 INSERT INTO repositories(id,name,share_name,relative_root,created_at,cache_slot)
                    VALUES(1,'旧仓库','资源盘','Game','x',3);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "repositories", "storage_type")?);
            let (name, share, type_): (String, Option<String>, String) = c.query_row(
                "SELECT name, share_name, storage_type FROM repositories WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(name, "旧仓库", "业务字段不得丢失");
            assert_eq!(share.as_deref(), Some("资源盘"));
            assert_eq!(type_, "hdd", "老库升级后默认按 hdd 处理");
            let n: i64 = c.query_row("SELECT COUNT(*) FROM repositories", [], |r| r.get(0))?;
            assert_eq!(n, 1, "既有行不得丢失");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );

        // 二次打开：列已存在，不重复 ALTER；已写入的类型原样保留
        db.with(|c| {
            c.execute(
                "UPDATE repositories SET storage_type='ssd' WHERE id=1",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let type_: String =
                c.query_row("SELECT storage_type FROM repositories WHERE id=1", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(type_, "ssd");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // 新库：建表带 CHECK，非法取值被数据库拦下
        let (fresh, fresh_dir) = temp_db("v14_check");
        fresh
            .with(|c| {
                let bad = c.execute(
                    "INSERT INTO repositories(name, relative_root, created_at, storage_type)
                     VALUES('R','Game','x','raid')",
                    [],
                );
                assert!(bad.is_err(), "storage_type 仅允许 hdd / ssd");
                c.execute(
                    "INSERT INTO repositories(name, relative_root, created_at, storage_type)
                     VALUES('R','Game','x','ssd')",
                    [],
                )?;
                let type_: String =
                    c.query_row("SELECT storage_type FROM repositories WHERE name='R'", [], |r| {
                        r.get(0)
                    })?;
                assert_eq!(type_, "ssd");
                Ok(())
            })
            .unwrap();
        let _ = std::fs::remove_dir_all(&fresh_dir);
    }

    /// v14 旧库（game_versions 无 launch_mode / launcher_ids_json / steam_appid）
    /// → v15 迁移：补三列、历史行默认原生直启、业务字段零丢失、二次打开幂等
    #[test]
    fn migrate_v14_adds_launch_config_columns() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v15_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v14.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER,
                    storage_type TEXT NOT NULL DEFAULT 'hdd');
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT,
                    missing_resolved INTEGER NOT NULL DEFAULT 0,
                    user_notes_json TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT, play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0, anchor_created_at INTEGER,
                    languages_json TEXT NOT NULL DEFAULT '[]');
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at) VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at,languages_json)
                    VALUES(1,1,'G/Ver','Ver1.0','Ver1.0','folder',0,'scan','ok','x','x',
                    '[\"简体中文\"]');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            for col in ["launch_mode", "launcher_ids_json", "steam_appid"] {
                assert!(table_has_column(c, "game_versions", col)?, "缺列 {col}");
            }
            let (label, languages, mode, ids, appid): (
                String,
                String,
                String,
                Option<String>,
                Option<String>,
            ) = c.query_row(
                "SELECT version_label, languages_json, launch_mode, launcher_ids_json, steam_appid
                 FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            assert_eq!(label, "Ver1.0", "业务字段不得丢失");
            assert_eq!(languages, "[\"简体中文\"]");
            assert_eq!(mode, "direct", "老库升级后既有版本一律原生直启");
            assert_eq!(ids, None);
            assert_eq!(appid, None);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );

        // 二次打开：列已存在，不重复 ALTER；已写入的启动配置原样保留
        db.with(|c| {
            c.execute(
                "UPDATE game_versions SET launch_mode='plugins',
                    launcher_ids_json='[\"locale-emulator:le_run\"]', steam_appid='123456'
                 WHERE id=1",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let (mode, ids): (String, String) = c.query_row(
                "SELECT launch_mode, launcher_ids_json FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(mode, "plugins");
            assert_eq!(ids, "[\"locale-emulator:le_run\"]");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v1 旧库（games 无 layout 列）→ 清空重建
    #[test]
    fn migrate_from_v1_drops_business_tables() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, group_key TEXT, game_type TEXT, display_name TEXT,
                    size_bytes INTEGER, status TEXT, created_at TEXT, updated_at TEXT);
                 CREATE TABLE game_files(id INTEGER PRIMARY KEY, game_id INTEGER);
                 INSERT INTO games(id, repository_id, relative_path, group_key, game_type,
                    display_name, size_bytes, status, created_at, updated_at)
                 VALUES(1, 1, 'G1234/Ver1.0', '', 'folder', 'Ver1.0', 1, 'ok', 'x', 'x');",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            let n: i64 = c.query_row("SELECT COUNT(*) FROM games", [], |r| r.get(0))?;
            assert_eq!(n, 0, "v1 数据不迁移，应被清空");
            let has_layout = table_has_column(c, "games", "layout")?;
            assert!(has_layout);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v16 旧库（game_versions 无 last_played_at，无三张算法表）
    /// → v17 迁移：补列（历史行 NULL）、建齐 algo_weights / eviction_events / recommend_feedback
    ///    与索引、既有数据零丢失、CHECK 生效、二次打开幂等。
    #[test]
    fn migrate_v16_adds_last_played_at_and_algo_tables() {
        let dir = std::env::temp_dir().join(format!("sakugame_db_v17_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("v16.db");

        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT NOT NULL DEFAULT '');
                 CREATE TABLE repositories(id INTEGER PRIMARY KEY, name TEXT, share_name TEXT,
                    relative_root TEXT, active_locator TEXT, created_at TEXT, last_scan_at TEXT,
                    is_offline INTEGER NOT NULL DEFAULT 0, cache_slot INTEGER,
                    storage_type TEXT NOT NULL DEFAULT 'hdd');
                 CREATE TABLE games(id INTEGER PRIMARY KEY, repository_id INTEGER,
                    relative_path TEXT, layout TEXT, display_name TEXT, game_code TEXT,
                    cover_path TEXT, size_bytes INTEGER, selected_version_id INTEGER,
                    status TEXT, created_at TEXT, updated_at TEXT,
                    missing_resolved INTEGER NOT NULL DEFAULT 0,
                    user_notes_json TEXT NOT NULL DEFAULT '[]', game_uuid TEXT);
                 CREATE TABLE game_versions(
                    id INTEGER PRIMARY KEY, game_id INTEGER, relative_path TEXT,
                    version_label TEXT, display_name TEXT, note TEXT, game_type TEXT,
                    size_bytes INTEGER, source TEXT, status TEXT, created_at TEXT,
                    updated_at TEXT, version_uuid TEXT, last_known_path TEXT,
                    anchor_hash TEXT, user_path TEXT,
                    play_count INTEGER NOT NULL DEFAULT 0,
                    play_duration_secs INTEGER NOT NULL DEFAULT 0,
                    anchor_created_at INTEGER, languages_json TEXT NOT NULL DEFAULT '[]',
                    launch_mode TEXT NOT NULL DEFAULT 'direct',
                    launcher_ids_json TEXT, steam_appid TEXT);
                 INSERT INTO settings(key,value) VALUES('schema_version','16');
                 INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'R','','x');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,
                    status,created_at,updated_at)
                    VALUES(1,1,'G','standard','G',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,
                    game_type,size_bytes,source,status,created_at,updated_at,
                    play_count,play_duration_secs)
                    VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x',3,123);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        db.with(|c| {
            assert!(table_has_column(c, "game_versions", "last_played_at")?);
            let (lp, count, secs): (Option<String>, i64, i64) = c.query_row(
                "SELECT last_played_at, play_count, play_duration_secs FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert!(lp.is_none(), "历史行 last_played_at 应留 NULL");
            assert_eq!((count, secs), (3, 123), "既有游玩统计不得丢失");

            let tables: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
                 ('algo_weights','eviction_events','recommend_feedback')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(tables, 3, "v17 应建齐三张算法表");
            let indexes: i64 = c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN
                 ('idx_eviction_version','idx_rec_fb_game')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(indexes, 2, "v17 应建齐两条算法索引");

            c.execute(
                "INSERT INTO eviction_events(version_id, game_id, action, created_at)
                 VALUES(1,1,'user_picked','2026-12-01T00:00:00+00:00')",
                [],
            )?;
            assert!(
                c.execute(
                    "INSERT INTO eviction_events(version_id, game_id, action, created_at)
                     VALUES(1,1,'not_an_action','x')",
                    [],
                )
                .is_err(),
                "eviction_events.action 的 CHECK 约束应生效"
            );
            c.execute(
                "INSERT INTO recommend_feedback(game_id, mode, action, created_at)
                 VALUES(1,'instant','shown','2026-12-01T00:00:00+00:00')",
                [],
            )?;
            c.execute(
                "INSERT OR REPLACE INTO algo_weights(model_key, weights_json, updated_at)
                 VALUES('eviction','[0.32,0.18,0.22,0.18,0.10]','2026-12-01T00:00:00+00:00')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        // 二次打开：幂等，不重复建表 / 不改写数据
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            let events: i64 = c.query_row("SELECT COUNT(*) FROM eviction_events", [], |r| r.get(0))?;
            let fb: i64 = c.query_row("SELECT COUNT(*) FROM recommend_feedback", [], |r| r.get(0))?;
            let weights: i64 = c.query_row("SELECT COUNT(*) FROM algo_weights", [], |r| r.get(0))?;
            assert_eq!((events, fb, weights), (1, 1, 1), "二次打开不得清空算法表数据");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db2.get_setting("schema_version").unwrap().as_deref(),
            Some("22")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_adds_failed_details_column_to_legacy_transfer_tasks() {
        let (db, dir) = temp_db("legacy_failed_details");
        let path = dir.join("test.db");
        // 模拟旧库缺少 failed_details 列（SQLite 3.35+ 支持 DROP COLUMN）
        db.with(|c| {
            c.execute("ALTER TABLE transfer_tasks DROP COLUMN failed_details", [])?;
            assert!(!table_has_column(c, "transfer_tasks", "failed_details")?);
            Ok(())
        })
        .unwrap();
        drop(db);
        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            assert!(
                table_has_column(c, "transfer_tasks", "failed_details")?,
                "Db::open 应自动补齐 failed_details 列"
            );
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_v22_adds_save_watch_columns_and_blacklist() {
        let (db, dir) = temp_db("v22_save_watch");
        let path = dir.join("test.db");
        db.with(|c| {
            assert!(table_has_column(c, "game_versions", "detected_user_paths_json")?);
            assert!(table_has_column(c, "game_versions", "save_watch_checked_at")?);
            c.execute("ALTER TABLE game_versions DROP COLUMN detected_user_paths_json", [])?;
            c.execute("ALTER TABLE game_versions DROP COLUMN save_watch_checked_at", [])?;
            c.execute("DELETE FROM settings WHERE key='save_watch_blacklist'", [])?;
            Ok(())
        })
        .unwrap();
        drop(db);

        let db2 = Db::open(&path).unwrap();
        db2.with(|c| {
            assert!(table_has_column(c, "game_versions", "detected_user_paths_json")?);
            assert!(table_has_column(c, "game_versions", "save_watch_checked_at")?);
            Ok(())
        })
        .unwrap();
        let bl = db2.get_setting("save_watch_blacklist").unwrap().unwrap();
        assert!(bl.contains("com.saku.sakugame"));
        assert!(bl.contains("MToolClient_*"));
        assert_eq!(db2.get_setting("schema_version").unwrap().as_deref(), Some("22"));

        // 二次打开幂等，不覆盖用户自定义黑名单
        db2.set_setting("save_watch_blacklist", r#"["CustomNoise"]"#).unwrap();
        drop(db2);
        let db3 = Db::open(&path).unwrap();
        assert_eq!(
            db3.get_setting("save_watch_blacklist").unwrap().as_deref(),
            Some(r#"["CustomNoise"]"#)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
