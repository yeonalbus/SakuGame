//! 数据模型：与前端交互的 DTO + 扫描器内部结构。
//! 依据：DSPlans/MVPv1.1技术规格.md §3（数据结构）/ §5（表结构）

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// 枚举
// ---------------------------------------------------------------------------

/// 游戏形态（v1.1 仓库口径）：紧凑 = 游戏标识层自身含可执行文件或压缩包；标准 = 由版本层组织
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameLayout {
    Compact,
    Standard,
}

impl GameLayout {
    pub fn as_str(self) -> &'static str {
        match self {
            GameLayout::Compact => "compact",
            GameLayout::Standard => "standard",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "compact" => Some(GameLayout::Compact),
            "standard" => Some(GameLayout::Standard),
            _ => None,
        }
    }
}

/// 版本类型（D5a / Q-G：exe 优先于压缩包）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameType {
    Folder,
    Archive,
}

impl GameType {
    pub fn as_str(self) -> &'static str {
        match self {
            GameType::Folder => "folder",
            GameType::Archive => "archive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "folder" => Some(GameType::Folder),
            "archive" => Some(GameType::Archive),
            _ => None,
        }
    }
}

/// 版本来源（v1.1 §2「版本管理与可执行文件配置」）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionSource {
    /// 扫描发现
    Scan,
    /// 用户手动新建
    Manual,
}

impl VersionSource {
    pub fn as_str(self) -> &'static str {
        match self {
            VersionSource::Scan => "scan",
            VersionSource::Manual => "manual",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "scan" => Some(VersionSource::Scan),
            "manual" => Some(VersionSource::Manual),
            _ => None,
        }
    }
}

/// 档案 / 版本状态（D11）：missing = 上次扫到、本次未扫到，UI 灰显保留。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameStatus {
    Ok,
    Missing,
}

impl GameStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GameStatus::Ok => "ok",
            GameStatus::Missing => "missing",
        }
    }
}

/// 仓库定位项类型（D16）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocatorKind {
    Drive,
    Ip,
    Host,
}

impl LocatorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LocatorKind::Drive => "drive",
            LocatorKind::Ip => "ip",
            LocatorKind::Host => "host",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "drive" => Some(LocatorKind::Drive),
            "ip" => Some(LocatorKind::Ip),
            "host" => Some(LocatorKind::Host),
            _ => None,
        }
    }

    /// 探测顺序：盘符 → IP → 主机名（D16）
    pub fn priority(self) -> u8 {
        match self {
            LocatorKind::Drive => 0,
            LocatorKind::Ip => 1,
            LocatorKind::Host => 2,
        }
    }
}

// ---------------------------------------------------------------------------
// 扫描器内部结构
// ---------------------------------------------------------------------------

/// 压缩包组（分卷聚合的单元；v1.1 只作为版本内部结构，不再产生独立档案）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveGroup {
    /// 组键（去掉分卷后缀的主体名）
    pub base_name: String,
    pub files: Vec<ArchiveFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveFile {
    pub file_name: String,
    pub size_bytes: u64,
    pub part_index: Option<u32>,
}

/// 版本内的启动项候选（`.exe` / `.bat` / `.cmd`，未命中排除名单）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExeCandidate {
    /// 相对仓库根（可能是紧凑型的游戏目录，也可能是版本目录）
    pub relative_path: String,
    pub file_name: String,
    pub size_bytes: u64,
}

/// 扫描判定出的一个版本（= 版本标识层；紧凑型 = 游戏标识层自身）
#[derive(Debug, Clone)]
pub struct VersionEntry {
    /// 相对仓库根
    pub relative_path: String,
    /// 目录原名（用户可改显示名，此为默认值）
    pub version_label: String,
    pub game_type: GameType,
    /// 本层文件大小之和（不含子目录）
    pub size_bytes: u64,
    pub executables: Vec<ExeCandidate>,
    pub archive_groups: Vec<ArchiveGroup>,
    /// v2.1：锚点一致，本次跳过客观字段重扫（入库时只刷 status / updated_at）
    pub skipped: bool,
    /// 目录内 `.SakuAnchor.json` 的 `version_uuid`（若存在且非空），用于重扫时识别同游戏内版本目录改名
    pub anchor_version_uuid: Option<String>,
}

/// 扫描判定出的一个游戏档案（= 游戏标识层，一层一条）
#[derive(Debug, Clone)]
pub struct GameEntry {
    /// 游戏标识层，相对仓库根
    pub relative_path: String,
    pub layout: GameLayout,
    /// 初始显示名 = 目录名（用户可改）
    pub display_name: String,
    /// = 各版本 size 之和
    pub size_bytes: u64,
    /// 可为空（反例结构：版本层内探测不到可执行文件 / 压缩包）
    pub versions: Vec<VersionEntry>,
}

/// 扫描可见性告警（v1.1 新增）
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanWarnings {
    /// 仓库根下的散落文件数（不建档）
    pub root_loose_files: u32,
    /// 因自身含 exe / 压缩包而被截断、且其子目录也含 exe / 压缩包的目录数
    pub truncated_with_version_dirs: u32,
    /// 目录枚举失败数（权限 / 长路径 / 网络失败）
    pub enum_failed: u32,
}

impl ScanWarnings {
    pub fn total(&self) -> u32 {
        self.root_loose_files + self.truncated_with_version_dirs + self.enum_failed
    }
}

/// 一次扫描的完整结果
#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub games: Vec<GameEntry>,
    pub warnings: ScanWarnings,
}

/// 扫描相位
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanPhase {
    Idle,
    Scanning,
    Paused,
    Finishing,
}

/// 扫描范围（v1.1 新增：全量 / 单档案）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanScope {
    Full,
    Single,
}

impl ScanScope {
    pub fn as_str(self) -> &'static str {
        match self {
            ScanScope::Full => "full",
            ScanScope::Single => "single",
        }
    }
}

/// 推给前端的进度（D8：分母 = 顶层条目数；单档案重扫 total 恒为 1）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanProgress {
    pub job_id: u64,
    pub repository_id: i64,
    pub done: u32,
    pub total: u32,
    pub found_games: u32,
    pub current: Option<String>,
    pub phase: ScanPhase,
    pub warnings: u32,
    pub scope: ScanScope,
}

// ---------------------------------------------------------------------------
// 数据库 / 前端 DTO
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryLocator {
    pub kind: String,
    pub path_template: String,
    /// 最近一次探测成功时间（RFC3339）
    pub last_ok_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryRow {
    pub id: i64,
    pub name: String,
    pub share_name: Option<String>,
    pub relative_root: String,
    pub active_locator: Option<String>,
    pub is_offline: bool,
    /// v0.7.0：仓库存储类型（`hdd` 走缓存池搬运后启动，`ssd` 原地直玩）
    #[serde(default = "default_storage_type")]
    pub storage_type: String,
    pub last_scan_at: Option<String>,
    pub locators: Vec<RepositoryLocator>,
    /// 当前可达的绝对路径（探测后填充；不可达为 None）
    pub resolved_path: Option<String>,
    /// 未处理的失效游戏档案数（status='missing' AND missing_resolved=0）
    #[serde(default)]
    pub missing_count: u32,
    /// 已划线标记为找回的失效游戏档案数（status='missing' AND missing_resolved=1）
    #[serde(default)]
    pub missing_resolved_count: u32,
}

/// 失效的游戏档案条目（游戏标识层目录丢失）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingGameRow {
    pub id: i64,
    pub repository_id: i64,
    pub relative_path: String,
    pub display_name: String,
    pub game_code: Option<String>,
    pub missing_resolved: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewRepository {
    /// 用户可读名；为空时自动取盘符路径
    pub name: Option<String>,
    /// 共享名（如 "资源盘"），可选
    pub share_name: Option<String>,
    /// 共享（或盘符根）之下的相对路径，如 "Game"
    pub relative_root: String,
    /// 定位项：至少一个 drive
    pub locators: Vec<NewLocator>,
    /// v0.7.0：仓库存储类型，`hdd`（默认，走缓存池）或 `ssd`（原地直玩）
    #[serde(default = "default_storage_type")]
    pub storage_type: String,
}

/// 仓库存储类型缺省值（老前端 / 老调用方不传时按 HDD 处理）
pub fn default_storage_type() -> String {
    "hdd".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewLocator {
    pub kind: String,
    pub path_template: String,
}

/// v0.6.0：详情页展示用标签项（标准 `genre_id` + 展示名，供点击直达筛选）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagItem {
    pub id: String,
    pub name: String,
}

/// 档案行（= 游戏标识层，1 游戏 1 行）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameRow {
    pub id: i64,
    pub repository_id: i64,
    pub relative_path: String,
    pub layout: String,
    pub display_name: String,
    pub game_code: Option<String>,
    pub cover_path: Option<String>,
    pub size_bytes: i64,
    pub status: String,
    /// 版本数量
    pub version_count: i64,
    /// 启动按钮当前选中版本
    pub selected_version_id: Option<i64>,
    /// 选中版本的显示名（便于前端直接展示按钮文案）
    pub selected_version_label: Option<String>,
    pub updated_at: String,
    /// v0.3.0：主页卡片直出元数据的精简字段
    #[serde(default)]
    pub meta_tags: Vec<String>,
    #[serde(default)]
    pub meta_rating: Option<f64>,
    #[serde(default)]
    pub meta_cover_path: Option<String>,
    /// v0.5.0：是否至少有一个版本已完成缓存（`cache_entries.status = 'ok'`）
    #[serde(default)]
    pub has_cached_version: bool,
    /// v0.5.0：作品编号（搜索字段）
    #[serde(default)]
    pub meta_workno: Option<String>,
    /// v0.5.0：作品标题（搜索字段）
    #[serde(default)]
    pub meta_title: Option<String>,
    /// v0.5.0：作品类型（首级筛选字段，值为标准中文名或历史短码）
    #[serde(default)]
    pub meta_work_type: Option<String>,
    /// v0.5.0：年龄分级（首级筛选字段，`全年龄` / `R15` / `R18`）
    #[serde(default)]
    pub meta_age_category: Option<String>,
    /// v0.5.0：发售年份（由 `release_date` 解析，首个 4 位年份）
    #[serde(default)]
    pub meta_release_year: Option<i32>,
    /// v0.5.0：品牌名（搜索字段）
    #[serde(default)]
    pub meta_maker_name: Option<String>,
    /// v0.5.0：品牌 ID（搜索字段）
    #[serde(default)]
    pub meta_maker_id: Option<String>,
    /// v0.5.0：`tags_json` 原始词表 ID 列表（供前端按 `genre_id` 精确筛选，含插件标签）
    #[serde(default)]
    pub meta_tag_ids: Vec<String>,
    /// v0.5.0：创作者（原画 / 脚本 / 声优 / 音乐，搜索字段）
    #[serde(default)]
    pub meta_creators: Option<MetadataCreators>,
    /// v0.5.0：档案时间（游戏级所有 `status='ok'` 版本锚点 `created_at` 的最新值，Unix 秒）
    #[serde(default)]
    pub archive_time_secs: Option<i64>,
    /// v0.5.0：发售日标准化键 `YYYYMMDD`（由 `release_date` 解析，仅排序用，不改存库原始字符串）
    #[serde(default)]
    pub meta_release_date_key: Option<i32>,
    /// v0.6.0：所属系列名（搜索字段）
    #[serde(default)]
    pub meta_series_name: Option<String>,
    /// v0.6.0 v3：元数据获取状态（`game_metadata.source` 存在且非 `manual` 时为 true）
    ///
    /// 由 `GAME_ROW_SQL` 尾部索引 27 派生；供主页卡片快捷下载按钮与「元数据状态」筛选使用。
    #[serde(default)]
    pub meta_fetched: bool,
    /// v0.6.0 v3：游戏级有效版本语言汇总（仅 `status='ok'` 版本，按语言词表顺序）
    ///
    /// 不来自 `GAME_ROW_SQL`：由 `list_games`（批量）与 `get_game`（单游戏）在 Rust 侧填充。
    #[serde(default)]
    pub version_languages: Vec<String>,
    /// v0.7.0：所属仓库的存储类型（`hdd` / `ssd`），由 `GAME_ROW_SQL` 尾部索引 28 派生。
    ///
    /// 供详情页 / 主页区分「本地 SSD 原地直玩」与「HDD 缓存池」两套逻辑。
    #[serde(default = "default_storage_type")]
    pub repo_storage_type: String,
    /// 用户评分（0.00 ~ 5.00），独立于元数据社区评分；存在时展示与推荐优先采用。
    #[serde(default)]
    pub user_rating: Option<f64>,
}

/// 收藏夹行（v11；一个游戏可同时属于多个收藏夹）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionRow {
    pub id: i64,
    pub name: String,
    /// 手动排序序号（`reorder_collections` 维护；同名冲突由 NOCASE UNIQUE 拦截）
    pub sort_order: i64,
    /// v0.5.0：是否置顶到侧边栏（最多 5 个）
    pub pinned: bool,
    /// v0.5.0：自定义封面绝对路径（存于 `SakuMeta\bookshelf`；None 时前端自动取首款游戏封面或首字占位）
    pub cover_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// 所属游戏档案 id（仅 `games.status = 'ok'` 的有效档案；失效不删关系、不计入）
    pub game_ids: Vec<i64>,
}

/// 版本内的启动项行（扫描候选或手动指定）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutableRow {
    pub id: i64,
    /// 相对仓库根
    pub relative_path: String,
    pub file_name: String,
    pub size_bytes: i64,
    /// 该版本的启动项
    pub is_selected: bool,
    /// scan / manual
    pub source: String,
    /// 上次重扫已找不到该文件
    pub invalid: bool,
}

/// 版本行
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameVersionRow {
    pub id: i64,
    pub game_id: i64,
    /// 相对仓库根
    pub relative_path: String,
    /// 目录原名（扫描刷新）
    pub version_label: String,
    /// 用户可改显示名，默认 = version_label
    pub display_name: String,
    pub note: Option<String>,
    pub game_type: String,
    pub size_bytes: i64,
    /// scan / manual
    pub source: String,
    pub status: String,
    /// v2.1：用户目录绝对路径（SakuAlter/UD 追踪目标）；None = 未配置
    pub user_path: Option<String>,
    /// v0.5.0：累计游玩次数（单次会话时长 > 30s 才 +1）
    #[serde(default)]
    pub play_count: i64,
    /// v0.5.0：累计游玩时长（秒；≤ 30s 的会话只加时长不加次数）
    #[serde(default)]
    pub play_duration_secs: i64,
    /// v0.6.0 v2：版本语言（多选；默认 6 项 + 用户自定义词表，存 `languages_json`）
    #[serde(default)]
    pub languages: Vec<String>,
    /// v0.7.0 v2：版本启动方式（`direct` 原生直启 / `steam` 内置 Steam / `plugins` 插件启动器链）
    pub launch_mode: String,
    /// v0.7.0 v2：插件启动器组合（`"<plugin_id>:<launcher_id>"` 列表，存 `launcher_ids_json`）
    pub launcher_ids: Vec<String>,
    /// v0.7.0 v2：Steam AppID（`launch_mode == "steam"` 时使用；None 表示回退元数据 workno）
    pub steam_appid: Option<String>,
    pub executables: Vec<ExecutableRow>,
    pub updated_at: String,
}

/// 档案详情（含版本列表）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameDetail {
    #[serde(flatten)]
    pub row: GameRow,
    pub versions: Vec<GameVersionRow>,
    /// 拼接后的绝对路径（详情页"本机详情"）
    pub absolute_path: Option<String>,
    /// v0.3.0：关联的在线元数据（未获取为 None）
    #[serde(default)]
    pub metadata: Option<GameMetadata>,
    /// v0.6.0：按当前激活词表解析且去重后的展示标签（含标准 genre_id，供详情页点击直达筛选）
    #[serde(default)]
    pub meta_tag_items: Vec<TagItem>,
    /// v0.6.0 v2：「我的随笔」分段内容（独立存 `games.user_notes_json`，不参与元数据下载与合并）
    #[serde(default)]
    pub user_notes: Vec<MetadataDetailSection>,
}

/// 黑名单记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlocklistRow {
    pub id: i64,
    pub repository_id: i64,
    /// game / version
    pub kind: String,
    /// 档案：游戏标识层；版本：<游戏路径>/<版本目录名>
    pub relative_path: String,
    pub created_at: String,
}

/// 取消拉黑的结果（v1.1：删除记录后立即尝试恢复，不再等下次扫描）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnblockOutcome {
    /// 是否已立即恢复
    pub restored: bool,
    pub message: String,
}

/// 扫描结束摘要
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSummary {
    pub job_id: u64,
    pub repository_id: i64,
    pub found_count: u32,
    pub added: u32,
    pub updated: u32,
    pub missing: u32,
    pub warning_count: u32,
    /// 可见性明细（v1.1）
    pub root_loose_files: u32,
    pub truncated_with_version_dirs: u32,
    pub enum_failed: u32,
    /// v2.1：锚点写入失败的版本数（只读盘 / 网络 / 权限）
    pub anchor_failed: u32,
    pub scope: ScanScope,
}

// ---------------------------------------------------------------------------
// 缓存池 / 搬运（v2）
// 依据：DSPlans/Specs/MVPv2技术规格.md §3
// ---------------------------------------------------------------------------

/// 缓存池配置（持久化在 settings 表）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// 绝对路径；None = 未配置
    pub root: Option<String>,
    /// 逻辑配额（字节），不预分配磁盘
    pub quota_bytes: i64,
}

/// 容量快照：前端展示 + 预检计算共用
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheUsage {
    pub quota_bytes: i64,
    /// 已完成缓存 + 在途任务（含预留）
    pub used_bytes: i64,
    /// quota - used（可为负）
    pub free_bytes: i64,
    /// 池所在卷总容量
    pub disk_total_bytes: i64,
    /// 池所在卷剩余
    pub disk_free_bytes: i64,
    /// disk_total * 10%
    pub safety_bytes: i64,
    /// disk_free - safety（可为负）
    pub available_bytes: i64,
}

/// 搬运任务状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Queued,
    Running,
    Paused,
    /// v2.1：回写检测完成、等待用户勾选待回写文件（不占并发额度）
    WaitingConfirm,
    Error,
    Done,
    /// v2.1：任务被取消（保留历史行；例如待确认时程序退出）
    Cancelled,
}

impl TransferStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TransferStatus::Queued => "queued",
            TransferStatus::Running => "running",
            TransferStatus::Paused => "paused",
            TransferStatus::WaitingConfirm => "waiting_confirm",
            TransferStatus::Error => "error",
            TransferStatus::Done => "done",
            TransferStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(TransferStatus::Queued),
            "running" => Some(TransferStatus::Running),
            "paused" => Some(TransferStatus::Paused),
            "waiting_confirm" => Some(TransferStatus::WaitingConfirm),
            "error" => Some(TransferStatus::Error),
            "done" => Some(TransferStatus::Done),
            "cancelled" => Some(TransferStatus::Cancelled),
            _ => None,
        }
    }
}

/// 预检不通过的原因
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightReason {
    PoolNotConfigured,
    InvalidVersion,
    ArchiveUnsupported,
    AlreadyCached,
    QuotaExceeded,
    DiskExceeded,
}

/// 预检结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferPreflight {
    pub ok: bool,
    pub reason: Option<PreflightReason>,
    /// 本次要搬的字节（递归求和）
    pub required_bytes: i64,
    /// 配额余量（quota - used）
    pub available_quota_bytes: i64,
    /// 物理可用（disk_free - safety）
    pub available_disk_bytes: i64,
}

/// 校验失败原因分类（按后续处置动作划分）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyFailureReason {
    /// 目标文件写入后缺失（若为可执行文件，极可能被杀软隔离删除）
    Missing,
    /// Windows 安全软件显式拦截（OS 225 / 226）
    AvBlocked,
    /// 权限拒绝或安全策略拒访（PermissionDenied）
    AccessDenied,
    /// 文件正被其他进程占用（OS 32 / 33）
    Locked,
    /// 写入后文件大小与源端不一致
    SizeMismatch,
    /// 写入后 Blake3 哈希与源端不一致
    HashMismatch,
    /// 暂存区出现清单之外的多余文件
    UnexpectedExtra,
    /// 其他读取 I/O 错误
    IoError,
}

/// 单个校验失败文件的结构化明细
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedFileDetail {
    pub path: String,
    pub reason: VerifyFailureReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// 任务视图（IPC 返回）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferTaskView {
    pub task_id: i64,
    pub repository_id: i64,
    pub game_id: i64,
    /// v0.8.0：pull / writeback 必填；archive（整游戏入库）固定为 None
    pub version_id: Option<i64>,
    /// 仓库编号快照（如 R01）
    pub repo_no: String,
    pub game_name: String,
    pub version_label: String,
    /// 方向：pull（仓库→池）/ writeback（池→仓库 SakuAlter）/ archive（SSD 仓库→HDD 仓库）
    pub direction: String,
    /// 阶段键（v2.1）：transfer / inject / baseline / detect / waiting_confirm / extract / clean / store；
    /// v0.8.0 archive：writing / verifying / committing / cleaning
    pub stage: Option<String>,
    /// 该任务占用的并发额度（v2.1 并发池展示）
    pub concurrency: i64,
    pub total_bytes: i64,
    pub written_bytes: i64,
    pub total_files: i64,
    pub written_files: i64,
    pub status: TransferStatus,
    /// 最近 10s 速率
    pub speed_bps: i64,
    pub eta_secs: Option<i64>,
    pub error: Option<String>,
    pub failed_files: Vec<String>,
    /// 结构化校验失败明细（旧任务无此列时为空）
    #[serde(default)]
    pub failed_details: Vec<FailedFileDetail>,
    /// v0.8.0：archive 任务的目标 HDD 仓库
    #[serde(default)]
    pub target_repository_id: Option<i64>,
    /// v0.8.0：archive 源端清理方式（delete / move_to_cache）
    #[serde(default)]
    pub cleanup_mode: Option<String>,
    /// v0.8.0：archive 入池选定版本
    #[serde(default)]
    pub keep_version_id: Option<i64>,
    /// v0.8.0：非致命警告（如源目录被占用未删净）
    #[serde(default)]
    pub warning_message: Option<String>,
    /// true = 仅同步存档（不移出缓存）；false = 移出回写或其他任务
    #[serde(default)]
    pub keep_cache: bool,
}

/// 进度事件负载（节流 200ms）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferProgressEvent {
    pub task_id: i64,
    pub written_bytes: i64,
    pub total_bytes: i64,
    pub speed_bps: i64,
    pub eta_secs: Option<i64>,
    pub status: TransferStatus,
}

// ---------------------------------------------------------------------------
// v0.8.0：SSD → HDD 入库（archive）
// ---------------------------------------------------------------------------

/// 入库版本摘要（预检弹窗与后端落位共用）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveVersionBrief {
    pub version_id: i64,
    pub version_label: String,
    pub size_bytes: i64,
    pub relative_path: String,
}

/// 入库前置预检结果（一次性静态检查，不预留空间）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivePreflightResult {
    pub can_start: bool,
    pub block_reason: Option<String>,
    pub game_bytes: i64,
    pub target_free_bytes: i64,
    pub pending_target_bytes: i64,
    pub has_name_conflict: bool,
    pub target_is_compact: bool,
    pub source_is_compact: bool,
    pub can_move_to_cache: bool,
    pub cache_disabled_reason: Option<String>,
    pub versions: Vec<ArchiveVersionBrief>,
}

/// 入库落位计划（后端规划与提交阶段共用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivePlacement {
    pub target_repo_id: i64,
    pub source_is_compact: bool,
    /// 有重名冲突时为既有目标游戏 ID；无冲突时为 None（整游戏换仓库）
    pub target_game_id: Option<i64>,
    /// 目标仓库内游戏标识层相对路径
    pub target_game_rel: String,
    pub is_merge: bool,
    pub versions: Vec<ArchiveVersionPlacement>,
}

/// 单个入库版本的落位计划
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveVersionPlacement {
    pub version_id: i64,
    /// 目标仓库内版本相对路径（`<game_rel>/<new_dir_name>`）
    pub new_version_rel: String,
    /// 目标版本目录名（原版本名 / SakuCompact / 追加 `_2` 后缀）
    pub new_dir_name: String,
    pub new_version_label: String,
    /// 源暂存布局：标准型 = `Some(源版本目录名)`；紧凑型 = `None`（整个暂存根内容）
    pub source_staging_subdir: Option<String>,
}

/// 删除仓库前的预览（前端二次确认用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryDeletePreview {
    pub cache_count: i64,
    pub cache_bytes: i64,
    pub active_task_count: i64,
    /// v0.7.0：仓库存储类型（`ssd` 仓库不清理缓存池目录，前端据此调整提示）
    #[serde(default = "default_storage_type")]
    pub storage_type: String,
}

/// 删除档案 / 删除版本前的缓存联动预览（v0.7.0）
///
/// 前端据此判断是否拦截（运行中 / 在途任务）并在确认弹窗里醒目提示
/// 「会联动清理缓存池内的文件」，避免玩家误删打完补丁的缓存副本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteCachePreview {
    /// 受影响版本中已完成缓存（`cache_entries.status = 'ok'`）的条数
    pub cached_version_count: i64,
    /// 受影响缓存条目占用的字节数
    pub cached_bytes: i64,
    /// 受影响版本上处于活跃状态的搬运 / 回写任务数
    pub active_task_count: i64,
    /// 目标游戏（或版本）当前是否处于 `starting` / `playing`
    pub is_playing: bool,
}

/// 单个版本的缓存/搬运运行时状态（详情页按钮态机用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionState {
    pub version_id: i64,
    /// 已完成缓存（cache_entries.status = ok）
    pub cached: bool,
    /// 记录在但池内目录已失效
    pub cache_missing: bool,
    /// 当前任务（排队/搬运/暂停/出错/回写检测中…）
    pub task: Option<TransferTaskView>,
    /// v0.5.0：游玩状态机（`idle` / `starting` / `playing`）
    pub play_status: String,
}

/// v0.5.0：`play://state` 事件负载（状态变化才推送）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayStateEvent {
    pub version_id: i64,
    /// `idle` / `starting` / `playing`
    pub play_status: String,
    /// 仅结束类事件带原因：`timeout`（45s 内未扫到进程）
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// v2.1 变更组 / 锚点
// 依据：DSPlans/Specs/MVPv2.1技术规格.md §3
// ---------------------------------------------------------------------------

/// `.SakuAnchor.json` 内容（版本层身份指纹）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SakuAnchor {
    /// 生成时的应用版本（留痕，不做兼容判断）
    pub schema_version: String,
    pub game_uuid: String,
    pub version_uuid: String,
    /// Unix 秒
    pub created_at: i64,
}

/// 变更组文件引用（勾选确认 / 回写清单共用）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AlterRef {
    /// bg / ud
    pub scope: String,
    pub rel_path: String,
}

/// 勾选树叶子
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateFile {
    /// bg / ud
    pub scope: String,
    /// bg：相对版本层根；ud：相对 user_path
    pub rel_path: String,
    pub size_bytes: i64,
    pub mtime_ms: i64,
    /// 命中原因：hash / mtime（可同时命中）
    pub reason: Vec<String>,
    /// true = 已有变更组文件 hash 失配，必须回写且不可取消勾选
    pub required: bool,
}

/// 移出缓存前的候选集合
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WritebackCandidates {
    pub version_id: i64,
    pub game_name: String,
    pub version_label: String,
    pub files: Vec<CandidateFile>,
    /// 相对基线被删除的路径（仅展示，不参与回写）
    pub deleted: Vec<String>,
    pub user_path: Option<String>,
    /// ok / unset / unreachable
    pub user_path_state: String,
    /// false = 无基线（v2.1 之前的旧缓存），mtime 部分跳过
    pub baseline_ready: bool,
    /// false = 无变更组记录，hash 部分跳过
    pub alter_ready: bool,
    /// 未入库文件过多、未能逐项列出时的说明；None = 全部列出
    pub hidden_note: Option<String>,
    /// true = 仅同步存档（不移出缓存）；false = 移出回写
    #[serde(default)]
    pub keep_cache: bool,
    /// true = 缓存池内本体目录已丢失，本次仅检测外部用户目录（UD）变动
    #[serde(default)]
    pub bg_missing: bool,
}

/// 变更组摘要（详情页展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlterSummary {
    pub version_id: i64,
    pub bg_count: i64,
    pub ud_count: i64,
    pub bytes: i64,
    /// ok / missing / drift / none
    pub anchor_state: String,
    pub baseline_ready: bool,
    /// ok / unset / unreachable
    pub user_path_state: String,
    pub user_path: Option<String>,
}

/// `.waiting/<task_id>/manifest.json`（回写包）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WritebackManifest {
    pub schema: i64,
    pub task_id: i64,
    pub version_id: i64,
    pub repository_id: i64,
    pub game_rel: String,
    pub version_rel: String,
    pub user_path: Option<String>,
    pub created_at: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFile {
    pub scope: String,
    pub rel_path: String,
    pub hash: String,
    pub size_bytes: i64,
}

// ---------------------------------------------------------------------------
// v0.3.0：在线元数据 & 网络配置
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// "manual" | "system"
    pub proxy_mode: String,
    pub proxy_addr: String,
    pub download_video: bool,
    /// v0.4.0：允许自签证书（兼容 SteamTools 等加速器 MITM）；仅影响爬虫 HTTP 客户端
    #[serde(default)]
    pub allow_insecure_tls: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataSearchItem {
    pub workno: String,
    pub title: String,
    pub maker_name: Option<String>,
    pub work_type: Option<String>,
    pub thumb_url: Option<String>,
    pub intro: Option<String>,
    /// v0.4.0：数据源（内置 `steam` 或插件数据源 id），老数据缺省 `steam`
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_source() -> String {
    "steam".to_string()
}

/// v0.4.0：打开「下载在线元数据」弹窗时的游戏标识层自动识别结果（规格 L3.1）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHint {
    /// `steam` 或插件数据源 id；未命中编号时为 None（沿用当前数据源）
    pub suggested_source: Option<String>,
    /// 精确编号（命中时为空则自动直查）或清洗后的游戏名
    pub query: String,
    /// true = 命中编号可直接精确直查；false = 需要按关键词搜索
    pub auto_search: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetadataCreators {
    #[serde(default)]
    pub illust_by: Vec<String>,
    #[serde(default)]
    pub scenario_by: Vec<String>,
    #[serde(default)]
    pub voice_by: Vec<String>,
    #[serde(default)]
    pub music_by: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetadataImageAsset {
    pub url: String,
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetadataDetailSection {
    pub heading: Option<String>,
    pub body: String,
    #[serde(default)]
    pub images: Vec<MetadataImageAsset>,
    /// v0.6.0 v3：随笔段落 Markdown 渲染开关。
    ///
    /// 该结构被「我的随笔」（`games.user_notes_json`）与「详情介绍」（`game_metadata.details_json`）共用，
    /// `false` 时不写进 JSON，保证在线元数据 `details_json` 往返后形状不变。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub markdown: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetadataChangelogItem {
    pub version: Option<String>,
    pub date: Option<String>,
    pub body: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub markdown: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<MetadataImageAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetadataVideoAsset {
    pub url: String,
    pub local_path: Option<String>,
    pub title: Option<String>,
    /// 视频封面缩略图（视频封面缩略图（为未来多源铺路））
    ///
    /// `videos_json` 以整段 JSON 存储，老数据缺该字段时反序列化为 `None`，
    /// 无需 SQLite 迁移。
    #[serde(default)]
    pub thumb_url: Option<String>,
    /// 视频封面缩略图本地缓存（随元数据默认下载，不受「下载视频」开关控制）
    #[serde(default)]
    pub thumb_local: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameMetadata {
    pub game_id: i64,
    pub source: String,
    pub workno: Option<String>,
    pub title: Option<String>,
    pub work_type: Option<String>,
    pub age_category: Option<String>,
    pub series_name: Option<String>,
    pub maker_name: Option<String>,
    pub maker_id: Option<String>,
    pub release_date: Option<String>,
    pub rating: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 平台原始标签（只读；未命中统一词表的零散平台词落这里）
    ///
    /// 不进 `GameMetadataPatch`：编辑档案保存时原样保留库中值。
    #[serde(default)]
    pub raw_tags: Vec<String>,
    #[serde(default)]
    pub creators: MetadataCreators,
    #[serde(default)]
    pub details: Vec<MetadataDetailSection>,
    #[serde(default)]
    pub changelog: Vec<MetadataChangelogItem>,
    pub cover_url: Option<String>,
    pub cover_local: Option<String>,
    pub thumb_url: Option<String>,
    pub thumb_local: Option<String>,
    #[serde(default)]
    pub samples: Vec<MetadataImageAsset>,
    #[serde(default)]
    pub videos: Vec<MetadataVideoAsset>,
    #[serde(default)]
    pub source_url: Option<String>,
    pub updated_at: String,
}

/// 用户自定义网址条目（详情页「直达链接」Tab 与「编辑档案 → 档案正文 → 直达链接」）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GameCustomLink {
    pub name: String,
    pub url: String,
}

/// 详情页「直达链接」Tab 中的单个版本目录信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameVersionLinkInfo {
    pub version_id: i64,
    pub display_name: String,
    pub repo_path: Option<String>,
    pub cache_path: Option<String>,
}

/// 详情页「直达链接」Tab 聚合视图
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameDirectLinks {
    pub meta_dir: Option<String>,
    pub repo_root: Option<String>,
    pub repo_online: bool,
    pub versions: Vec<GameVersionLinkInfo>,
    pub auto_source_url: Option<String>,
    pub custom_links: Vec<GameCustomLink>,
}

/// 编辑档案弹窗提交的元数据补丁（v0.3.0_2）
///
/// 只覆盖用户可编辑的文字字段、段落与图集；缩略图 / 视频等资产不在补丁内，
/// 保存时沿用库中现有值，避免误清。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameMetadataPatch {
    pub title: Option<String>,
    pub workno: Option<String>,
    pub work_type: Option<String>,
    pub age_category: Option<String>,
    pub series_name: Option<String>,
    pub maker_name: Option<String>,
    pub maker_id: Option<String>,
    pub release_date: Option<String>,
    pub rating: Option<f64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub creators: MetadataCreators,
    #[serde(default)]
    pub details: Vec<MetadataDetailSection>,
    #[serde(default)]
    pub changelog: Vec<MetadataChangelogItem>,
    /// 主封面本地绝对路径；null = 无本地封面
    pub cover_local: Option<String>,
    /// 主封面远程 URL；使用本地封面时应传 null
    pub cover_url: Option<String>,
    /// 样本预览图（顺序即详情页灯箱顺序）
    #[serde(default)]
    pub samples: Vec<MetadataImageAsset>,
}

/// 导入图片的用途：详情段落 / 主封面 / 样本图 / 更新日志配图
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetaImageKind {
    Detail,
    Cover,
    Sample,
    Changelog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataConflictField {
    /// 字段键：workno / title / work_type / age_category / series_name / maker_name / maker_id /
    /// release_date / rating / tags / creators / details / changelog / cover / samples / videos
    pub key: String,
    pub label: String,
    /// "text" | "tags" | "media" | "fold" | "video"
    pub kind: String,
    pub old_display: String,
    pub new_display: String,
    #[serde(default)]
    pub old_tags: Vec<String>,
    #[serde(default)]
    pub new_tags: Vec<String>,
    pub old_thumb: Option<String>,
    pub new_thumb: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataFetchOutcome {
    /// "applied"（无冲突已直接保存，或完全相同静默跳过）| "conflict" | "cancelled"
    pub status: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub conflicts: Vec<MetadataConflictField>,
    pub auto_filled_count: usize,
    pub skipped_same_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataConflictChoice {
    pub key: String,
    /// "old" | "new"
    pub choice: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataProgressEvent {
    pub game_id: i64,
    pub stage: String,
    pub done: usize,
    pub total: usize,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub known_total_bytes: u64,
    #[serde(default)]
    pub speed_bps: u64,
    #[serde(default)]
    pub active_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoAvailability {
    pub url: String,
    pub local_path: Option<String>,
    pub local_ok: bool,
    pub title: Option<String>,
}

// ---------------------------------------------------------------------------
// v0.5.0：应用路径（设置 → 关于，点击直达）
// ---------------------------------------------------------------------------

/// 应用关键路径（均为绝对路径字符串，前端直接用于「在文件管理器中打开」）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppPathsInfo {
    /// `<app_data_dir>/sakugame.db`
    pub db_path: String,
    /// `SakuPlugin/` 插件库根目录
    pub plugin_dir: String,
    /// 本地元数据根目录
    pub meta_dir: String,
    /// `SakuLog/` 运行日志根目录
    pub log_dir: String,
}

// ---------------------------------------------------------------------------
// v0.7.0 v2：Git 版本更新检测（GitHub Releases）
// ---------------------------------------------------------------------------

/// 一次更新检查的结果（`releases/latest` 与当前应用版本的比对产物）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppUpdateInfo {
    /// 当前应用版本（与前端 `getVersion()` 同源）
    pub current_version: String,
    /// 最新发布版本（已剥离 tag 的 `v` / `V` 前缀）
    pub latest_version: String,
    /// 最新版本是否高于当前版本
    pub has_update: bool,
    /// GitHub Release 页面地址（点击用系统默认浏览器打开）
    pub release_url: String,
    /// Release 正文（可能为空）
    #[serde(default)]
    pub notes: Option<String>,
    /// 发布时间（ISO 8601 字符串）
    #[serde(default)]
    pub published_at: Option<String>,
}

// ---------------------------------------------------------------------------
// v0.9.0：缓存不足智能淘汰推荐
// ---------------------------------------------------------------------------

/// 人话理由胶囊
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionReasonChip {
    pub label: String,
    /// 语气：`pos` 保留理由 / `neg` 淘汰倾向 / `keep` 近期保护
    pub tone: String,
}

/// 缓存池中的单个淘汰候选（合为当前缓存池 100% 全集）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionCandidate {
    pub version_id: i64,
    pub game_id: i64,
    pub game_name: String,
    pub version_label: String,
    pub cover_path: Option<String>,
    pub size_bytes: i64,
    /// 算法 0-1 背包默认勾选
    pub recommended: bool,
    /// 最近 7 天内玩过（右栏「近期保护期」）
    pub in_protect_period: bool,
    /// 运行中 / 有活跃任务时不可选
    pub busy_reason: Option<String>,
    pub retention_score: f64,
    /// 人话理由胶囊（2~3 条；busy 条目为 1 条不可移出说明）
    pub reasons: Vec<EvictionReasonChip>,
    /// 5 维连续保留特征（保护期标志由 `in_protect_period` 独立承载，不进权重）
    pub features: [f64; 5],
}

/// 淘汰推荐计划
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionPlanResult {
    pub target_game_name: String,
    pub target_version_label: String,
    pub need_bytes: i64,
    pub avail_bytes: i64,
    pub gap_bytes: i64,
    /// 缓存池逻辑配额
    pub cache_cap_bytes: i64,
    /// 缓存池所在卷剩余空间
    pub disk_free_bytes: i64,
    /// 是否触发保护期降级补选
    pub protect_fallback_used: bool,
    /// 全清可移出缓存仍不足缺口
    pub need_expand: bool,
    /// 当前缓存池 100% 全集（左栏 + 右栏）
    pub candidates: Vec<EvictionCandidate>,
}

/// 用户确认移出时上报的 Pairwise 反馈
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvictionFeedbackPayload {
    pub recommended_ids: Vec<i64>,
    pub selected_ids: Vec<i64>,
    /// (version_id, 5 维特征)
    pub candidate_features: Vec<(i64, Vec<f64>)>,
}

// ---------------------------------------------------------------------------
// v0.9.0 Phase 3：多场景抽卡推荐
// ---------------------------------------------------------------------------

/// 抽卡筛选条件（不含元数据状态；空数组 = 该维度不筛）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RecommendFilter {
    /// 作品类型 +（组内 OR；归一化中文名）
    pub include_work_types: Vec<String>,
    /// 作品类型 -（命中即排除）
    pub exclude_work_types: Vec<String>,
    /// 发售年份 +（`"2024"` 形式，组内 OR）
    pub include_years: Vec<String>,
    pub exclude_years: Vec<String>,
    /// 年龄标签（组内 OR；归一化名）
    pub ages: Vec<String>,
    /// 标签 +（组内 AND，词表 ID）
    pub include_tags: Vec<String>,
    pub exclude_tags: Vec<String>,
    /// 版本语言 +（组内 OR；`__UNCONFIGURED__` = 未配置语言）
    pub include_languages: Vec<String>,
    pub exclude_languages: Vec<String>,
    /// 仓库 +（组内 OR；`local` / `cache` / `repo:<id>`）
    pub include_repos: Vec<String>,
    pub exclude_repos: Vec<String>,
}

/// 抽卡请求
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawRecommendRequest {
    /// `instant` / `immersive`
    pub mode: String,
    /// 1~10，默认 3
    pub count: usize,
    pub filter: RecommendFilter,
    /// 「换一批」时传上一批展示过的 game_id，优先避开
    pub exclude_game_ids: Vec<i64>,
}

impl Default for DrawRecommendRequest {
    fn default() -> Self {
        Self {
            mode: "instant".to_string(),
            count: 3,
            filter: RecommendFilter::default(),
            exclude_game_ids: Vec::new(),
        }
    }
}

/// 抽卡结果卡片
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendCardItem {
    pub game_id: i64,
    pub display_name: String,
    pub cover_path: Option<String>,
    pub maker_name: Option<String>,
    pub work_type: Option<String>,
    pub release_year: Option<i32>,
    pub age_category: Option<String>,
    pub languages: Vec<String>,
    /// 元数据标签词表 ID 列表（与筛选词表一致）
    pub tags: Vec<String>,
    pub rating: Option<f64>,
    #[serde(default)]
    pub rating_is_user: bool,
    /// `ssd_local` / `hdd_cached` / `hdd_cold`
    pub storage_kind: String,
    pub repo_name: String,
    pub size_bytes: i64,
    pub selected_version_id: Option<i64>,
    pub reasons: Vec<EvictionReasonChip>,
    pub score: f64,
}

/// 抽卡结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrawRecommendResult {
    pub pool_total: usize,
    pub library_total: usize,
    pub cooldown_count: usize,
    pub items: Vec<RecommendCardItem>,
}

/// 候选池计数（只做过滤与冷却统计，不写 shown 曝光）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendPoolCount {
    pub pool_total: usize,
    pub library_total: usize,
    pub cooldown_count: usize,
}

// ---------------------------------------------------------------------------
// v1.0.0：全局便签
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalNoteRow {
    pub id: i64,
    pub title: String,
    pub body: String,
    pub markdown: bool,
    pub pinned: bool,
    pub image_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalNotePatch {
    pub title: String,
    pub body: String,
    pub markdown: bool,
    pub pinned: bool,
    pub image_path: Option<String>,
}

// ---------------------------------------------------------------------------
// v22：游玩期用户目录变更监听候选
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedSubdir {
    pub rel_path: String,
    pub full_path: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub log_only: bool,
    pub sample_files: Vec<String>,
}

fn default_detect_source() -> String {
    "watch".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedUserPathCandidate {
    pub root_label: String,
    pub top_dir: String,
    pub rel_path: String,
    pub full_path: String,
    pub subdirs: Vec<DetectedSubdir>,
    pub file_count: usize,
    pub total_bytes: u64,
    pub log_only: bool,
    pub sample_files: Vec<String>,
    pub detected_at: String,
    #[serde(default = "default_detect_source")]
    pub source: String,
    #[serde(default)]
    pub engine: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionDetectedUserPaths {
    pub version_id: i64,
    pub checked_at: Option<String>,
    pub candidates: Vec<DetectedUserPathCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserPathProbeResult {
    pub version_id: i64,
    pub has_detector_plugins: bool,
    pub save_in_game_dir: bool,
    pub engine_name: Option<String>,
    pub repo_offline: bool,
    pub candidates: Vec<DetectedUserPathCandidate>,
    pub message: Option<String>,
}

/// 游玩期用户目录监听忽略名单条目（带来源与添加时间）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveWatchBlacklistEntry {
    pub pattern: String,
    /// `"default"`（内置默认）或 `"user"`（用户添加）
    pub source: String,
    /// RFC3339 时间戳；历史条目回填为启动时间
    pub added_at: String,
}
