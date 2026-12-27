// 与 Rust 侧 models.rs 对应的类型（字段保持 snake_case，与 serde 输出一致）

export type GameType = "folder" | "archive";
/** v1.1：紧凑（游戏标识层自带可执行文件/压缩包）｜标准（由版本层组织） */
export type GameLayout = "compact" | "standard";
export type GameStatus = "ok" | "missing";
export type VersionSource = "scan" | "manual";
export type ScanScope = "full" | "single";
export type LocatorKind = "drive" | "ip" | "host";
export type ScanPhase = "idle" | "scanning" | "paused" | "finishing";
/** v0.7.0：仓库存储类型 —— hdd 走缓存池搬运后启动；ssd 原地直玩 */
export type StorageType = "hdd" | "ssd";

export interface RepositoryLocator {
  kind: LocatorKind | string;
  path_template: string;
  last_ok_at: string | null;
}

export interface RepositoryRow {
  id: number;
  name: string;
  share_name: string | null;
  relative_root: string;
  active_locator: string | null;
  is_offline: boolean;
  /** v0.7.0：仓库存储类型（老库默认 hdd） */
  storage_type: StorageType;
  last_scan_at: string | null;
  locators: RepositoryLocator[];
  resolved_path: string | null;
  missing_count: number;
  missing_resolved_count: number;
}

export interface MissingGameRow {
  id: number;
  repository_id: number;
  relative_path: string;
  display_name: string;
  game_code: string | null;
  missing_resolved: boolean;
  updated_at: string;
}

export interface NewLocator {
  kind: LocatorKind | string;
  path_template: string;
}

export interface NewRepository {
  name?: string | null;
  share_name?: string | null;
  relative_root: string;
  locators: NewLocator[];
  /** v0.7.0：仓库存储类型；后端缺省按 hdd 处理，老调用方不传也安全 */
  storage_type?: StorageType;
}

/** 档案行（= 游戏标识层，1 游戏 1 行） */
export interface GameRow {
  id: number;
  repository_id: number;
  relative_path: string;
  layout: GameLayout;
  display_name: string;
  game_code: string | null;
  cover_path: string | null;
  size_bytes: number;
  status: GameStatus;
  version_count: number;
  selected_version_id: number | null;
  selected_version_label: string | null;
  updated_at: string;
  meta_tags?: string[];
  meta_rating?: number | null;
  meta_cover_path?: string | null;
  /** v0.5.0：是否至少有一个版本已完成缓存（`cache_entries.status = 'ok'`） */
  has_cached_version: boolean;
  /** v0.5.0：作品编号（搜索字段） */
  meta_workno: string | null;
  /** v0.5.0：作品标题（搜索字段） */
  meta_title: string | null;
  /** v0.5.0：作品类型（首级筛选；值为标准中文名或历史短码） */
  meta_work_type: string | null;
  /** v0.5.0：年龄分级（首级筛选；`全年龄` / `R15` / `R18`） */
  meta_age_category: string | null;
  /** v0.5.0：发售年份（由 release_date 解析） */
  meta_release_year: number | null;
  /** v0.5.0：品牌名（搜索字段） */
  meta_maker_name: string | null;
  /** v0.5.0：品牌 ID（搜索字段） */
  meta_maker_id: string | null;
  /** v0.5.0：`tags_json` 原始词表 ID 列表（按 genre_id 精确筛选，含插件标签） */
  meta_tag_ids: string[];
  /** v0.5.0：创作者（原画 / 脚本 / 声优 / 音乐，搜索字段） */
  meta_creators: MetadataCreators | null;
  /** v0.5.0：档案时间（游戏级所有 `status='ok'` 版本锚点 `created_at` 的最新值，Unix 秒；无锚点为 null） */
  archive_time_secs: number | null;
  /** v0.5.0：发售日标准化键 `YYYYMMDD`（由 release_date 解析，仅排序用；无法解析为 null） */
  meta_release_date_key: number | null;
  /** v0.6.0：所属系列名（搜索字段） */
  meta_series_name: string | null;
  /** v0.6.0 v3：元数据获取状态（在线来源记录存在且非 `manual`） */
  meta_fetched: boolean;
  /** v0.6.0 v3：游戏级有效版本语言汇总（仅 `status='ok'` 版本，按语言词表顺序） */
  version_languages: string[];
  /** v0.7.0：所属仓库的存储类型（hdd = 缓存池搬运；ssd = 本机原地直玩） */
  repo_storage_type: StorageType;
  /** 用户评分（0.00 ~ 5.00），独立于元数据社区评分；存在时展示与推荐优先采用 */
  user_rating?: number | null;
}

/** 版本内的可执行文件 */
export interface ExecutableRow {
  id: number;
  relative_path: string;
  file_name: string;
  size_bytes: number;
  is_selected: boolean;
  source: VersionSource;
  /** 上次重扫已找不到该文件 */
  invalid: boolean;
}

/** v0.7.0 v2：版本启动方式（direct 原生直启 / steam 内置 Steam / plugins 插件启动器链） */
export type LaunchMode = "direct" | "steam" | "plugins";

/** 版本行 */
export interface GameVersionRow {
  id: number;
  game_id: number;
  relative_path: string;
  version_label: string;
  display_name: string;
  note: string | null;
  game_type: GameType;
  size_bytes: number;
  source: VersionSource;
  status: GameStatus;
  /** v2.1：用户目录绝对路径；null = 未配置 */
  user_path: string | null;
  /** v0.5.0：累计游玩次数（单次会话 > 30s 才 +1） */
  play_count: number;
  /** v0.5.0：累计游玩时长（秒；≤ 30s 的会话只加时长不加次数） */
  play_duration_secs: number;
  /** v0.6.0 v2：版本语言（多选；默认 6 项 + 自定义词表，存 languages_json） */
  languages: string[];
  /** v0.7.0 v2：版本启动方式（存 launch_mode，旧库默认 direct） */
  launch_mode: LaunchMode;
  /** v0.7.0 v2：插件启动器组合（`<plugin_id>:<launcher_id>` 列表，存 launcher_ids_json） */
  launcher_ids: string[];
  /** v0.7.0 v2：Steam AppID（null = 回退元数据 workno） */
  steam_appid: string | null;
  executables: ExecutableRow[];
  updated_at: string;
}

/** v0.6.0：详情页展示用标签项（标准 `genre_id` + 展示名，供点击直达筛选） */
export interface TagItem {
  id: string;
  name: string;
}

export interface GameDetail extends GameRow {
  versions: GameVersionRow[];
  absolute_path: string | null;
  metadata?: GameMetadata | null;
  /** v0.6.0：按当前激活词表解析且去重后的展示标签（含标准 genre_id） */
  meta_tag_items?: TagItem[];
  /** v0.6.0 v2：「我的随笔」分段内容（独立存 games.user_notes_json，不参与元数据下载与合并） */
  user_notes: MetadataDetailSection[];
}

export interface BlocklistRow {
  id: number;
  repository_id: number;
  kind: "game" | "version";
  relative_path: string;
  created_at: string;
}

/** 取消拉黑的结果：restored = 是否已立即恢复到列表 / 主页 */
export interface UnblockOutcome {
  restored: boolean;
  message: string;
}

/** 手动配置时的可执行文件候选 */
export interface ExeCandidate {
  relative_path: string;
  file_name: string;
  size_bytes: number;
}

export interface ScanProgress {
  job_id: number;
  repository_id: number;
  done: number;
  total: number;
  found_games: number;
  current: string | null;
  phase: ScanPhase;
  warnings: number;
  scope: ScanScope;
}

export interface ScanSummary {
  job_id: number;
  repository_id: number;
  found_count: number;
  added: number;
  updated: number;
  missing: number;
  warning_count: number;
  root_loose_files: number;
  truncated_with_version_dirs: number;
  enum_failed: number;
  /** v2.1：锚点写入失败的版本数（只读盘 / 网络 / 权限） */
  anchor_failed: number;
  scope: ScanScope;
}

export interface AppErrorPayload {
  kind: string;
  message: string;
}

// ---- v2：缓存池 / 搬运 ----

/** v2.1：waiting_confirm = 回写检测完成、等待勾选，不占并发额度 */
export type TransferStatus =
  | "queued"
  | "running"
  | "paused"
  | "waiting_confirm"
  | "error"
  | "done"
  | "cancelled";

export type PreflightReason =
  | "pool_not_configured"
  | "invalid_version"
  | "archive_unsupported"
  | "already_cached"
  | "quota_exceeded"
  | "disk_exceeded";

export interface CacheConfig {
  /** 绝对路径；null = 未配置 */
  root: string | null;
  quota_bytes: number;
}

export interface CacheUsage {
  quota_bytes: number;
  used_bytes: number;
  free_bytes: number;
  disk_total_bytes: number;
  disk_free_bytes: number;
  safety_bytes: number;
  available_bytes: number;
}

// ---- v0.9.0：缓存不足智能淘汰推荐 ----

export interface EvictionReasonChip {
  label: string;
  /** pos 保留理由 / neg 淘汰倾向 / keep 近期保护 */
  tone: "pos" | "neg" | "keep";
}

export interface EvictionCandidate {
  version_id: number;
  game_id: number;
  game_name: string;
  version_label: string;
  cover_path: string | null;
  size_bytes: number;
  /** 算法 0-1 背包默认勾选 */
  recommended: boolean;
  /** 最近 7 天内玩过（右栏「近期保护期」） */
  in_protect_period: boolean;
  /** 运行中 / 有活跃任务时不可选 */
  busy_reason: string | null;
  retention_score: number;
  reasons: EvictionReasonChip[];
  /** 5 维连续保留特征（保护期标志独立不进权重） */
  features: number[];
}

export interface EvictionPlanResult {
  target_game_name: string;
  target_version_label: string;
  need_bytes: number;
  avail_bytes: number;
  gap_bytes: number;
  cache_cap_bytes: number;
  disk_free_bytes: number;
  protect_fallback_used: boolean;
  need_expand: boolean;
  /** 当前缓存池 100% 全集（左栏 + 右栏） */
  candidates: EvictionCandidate[];
}

export interface EvictionFeedbackPayload {
  recommended_ids: number[];
  selected_ids: number[];
  /** [version_id, 5 维特征] */
  candidate_features: [number, number[]][];
}

// ---- v0.9.0 Phase 3：多场景抽卡推荐 ----

export type RecommendMode = "instant" | "immersive";

/** 抽卡筛选条件（空数组 = 该维度不筛） */
export interface RecommendFilter {
  /** 作品类型 +（组内 OR；归一化中文名） */
  include_work_types: string[];
  exclude_work_types: string[];
  /** 发售年份 +（"2024" 形式，组内 OR） */
  include_years: string[];
  exclude_years: string[];
  /** 年龄标签（组内 OR） */
  ages: string[];
  /** 标签 +（组内 AND，词表 ID） */
  include_tags: string[];
  exclude_tags: string[];
  /** 版本语言 +（组内 OR；__UNCONFIGURED__ = 未配置语言） */
  include_languages: string[];
  exclude_languages: string[];
  /** 仓库 +（组内 OR；local / cache / repo:<id>） */
  include_repos: string[];
  exclude_repos: string[];
}

export interface DrawRecommendRequest {
  mode: RecommendMode;
  /** 1~10，默认 3 */
  count: number;
  filter: RecommendFilter;
  /** 「换一批」时传上一批展示过的 game_id，优先避开 */
  exclude_game_ids: number[];
}

export interface RecommendCardItem {
  game_id: number;
  display_name: string;
  cover_path: string | null;
  maker_name: string | null;
  work_type: string | null;
  release_year: number | null;
  age_category: string | null;
  languages: string[];
  /** 元数据标签词表 ID 列表（与筛选词表一致） */
  tags: string[];
  rating: number | null;
  rating_is_user?: boolean;
  /** ssd_local = 本机 SSD 即玩；hdd_cached = 已缓存即玩；hdd_cold = 未缓存需搬运 */
  storage_kind: "ssd_local" | "hdd_cached" | "hdd_cold";
  repo_name: string;
  size_bytes: number;
  selected_version_id: number | null;
  reasons: EvictionReasonChip[];
  score: number;
}

export interface DrawRecommendResult {
  pool_total: number;
  library_total: number;
  cooldown_count: number;
  items: RecommendCardItem[];
}

export interface RecommendPoolCount {
  pool_total: number;
  library_total: number;
  cooldown_count: number;
}

export interface TransferPreflight {
  ok: boolean;
  reason: PreflightReason | null;
  required_bytes: number;
  available_quota_bytes: number;
  available_disk_bytes: number;
}

export type VerifyFailureReason =
  | "missing"
  | "av_blocked"
  | "access_denied"
  | "locked"
  | "size_mismatch"
  | "hash_mismatch"
  | "unexpected_extra"
  | "io_error";

export interface FailedFileDetail {
  path: string;
  reason: VerifyFailureReason;
  detail?: string | null;
}

export interface TransferTaskView {
  task_id: number;
  repository_id: number;
  game_id: number;
  /** v0.8.0：pull / writeback 必填；archive（整游戏入库）固定为 null */
  version_id: number | null;
  repo_no: string;
  game_name: string;
  version_label: string;
  /** pull = 仓库→池；writeback = 池→仓库 SakuAlter；archive = SSD 仓库→HDD 仓库（整游戏入库） */
  direction: "pull" | "writeback" | "archive";
  /**
   * v2.1 阶段键：transfer / inject / baseline / detect / waiting_confirm / extract / clean / store；
   * v0.8.0 archive：writing / verifying / committing / cleaning
   */
  stage: string | null;
  /** 该任务占用的并发额度 */
  concurrency: number;
  total_bytes: number;
  written_bytes: number;
  total_files: number;
  written_files: number;
  status: TransferStatus;
  speed_bps: number;
  eta_secs: number | null;
  error: string | null;
  failed_files: string[];
  failed_details?: FailedFileDetail[];
  /** v0.8.0：archive 任务的目标 HDD 仓库 */
  target_repository_id: number | null;
  /** v0.8.0：archive 源端清理方式（delete / move_to_cache） */
  cleanup_mode: "delete" | "move_to_cache" | null;
  /** v0.8.0：archive 入池选定版本 */
  keep_version_id: number | null;
  /** v0.8.0：非致命警告（如删源被占用未删净） */
  warning_message: string | null;
  /** true = 仅同步存档（不移出缓存）；false = 移出回写或其他任务 */
  keep_cache?: boolean;
}

export interface TransferProgressEvent {
  task_id: number;
  written_bytes: number;
  total_bytes: number;
  speed_bps: number;
  eta_secs: number | null;
  status: TransferStatus;
}

// ---- v0.8.0：SSD → HDD 入库（archive）----

/** 入库版本摘要（预检弹窗与后端落位共用） */
export interface ArchiveVersionBrief {
  version_id: number;
  version_label: string;
  size_bytes: number;
  relative_path: string;
}

/** 入库前置预检结果（纯读，不预留空间） */
export interface ArchivePreflightResult {
  can_start: boolean;
  block_reason: string | null;
  game_bytes: number;
  target_free_bytes: number;
  pending_target_bytes: number;
  has_name_conflict: boolean;
  target_is_compact: boolean;
  source_is_compact: boolean;
  can_move_to_cache: boolean;
  cache_disabled_reason: string | null;
  versions: ArchiveVersionBrief[];
}

/** v0.5.0：游玩状态机（`idle` 未运行 / `starting` 已拉起待扫到进程 / `playing` 计时中） */
export type PlayStatus = "idle" | "starting" | "playing";

/** 详情页按钮态机用的版本运行时状态 */
export interface VersionState {
  version_id: number;
  cached: boolean;
  cache_missing: boolean;
  task: TransferTaskView | null;
  /** v0.5.0：游玩状态（启动中 / 游玩中时禁用启动与移出缓存） */
  play_status: PlayStatus;
}

/** v0.5.0：`play://state` 事件负载 */
export interface PlayStateEvent {
  version_id: number;
  play_status: PlayStatus;
  /** 仅结束类事件带原因：`timeout` = 45s 内未扫到游戏进程 */
  reason: "timeout" | string | null;
}

export interface RepositoryDeletePreview {
  cache_count: number;
  cache_bytes: number;
  active_task_count: number;
  /** v0.7.0：仓库存储类型（ssd 仓库不清理缓存池目录，提示文案需区别对待） */
  storage_type: StorageType;
}

/** v0.7.0：删档 / 删版本前的缓存联动预览 */
export interface DeleteCachePreview {
  /** 受影响版本中已完成缓存的条数 */
  cached_version_count: number;
  /** 受影响缓存条目占用的字节数 */
  cached_bytes: number;
  /** 受影响版本上处于活跃状态的搬运 / 回写任务数 */
  active_task_count: number;
  /** 目标游戏（或版本）当前是否处于 starting / playing */
  is_playing: boolean;
}

// ---- v2.1：变更组 / 锚点 / 回写 ----

/** 变更组文件引用（勾选确认 / 回写选择） */
export interface AlterRef {
  /** bg = 游戏本体；ud = 用户路径 */
  scope: "bg" | "ud" | string;
  rel_path: string;
}

/** 勾选树叶子 */
export interface CandidateFile {
  scope: "bg" | "ud" | string;
  /** bg：相对版本层根；ud：相对 user_path */
  rel_path: string;
  size_bytes: number;
  mtime_ms: number;
  /** hash / mtime（可同时命中） */
  reason: string[];
  /** true = 已有变更组文件 hash 失配，必须回写且不可取消勾选 */
  required: boolean;
}

/** 移出缓存前的候选集合 */
export interface WritebackCandidates {
  version_id: number;
  game_name: string;
  version_label: string;
  files: CandidateFile[];
  /** 相对基线被删除的路径（仅展示） */
  deleted: string[];
  user_path: string | null;
  user_path_state: "ok" | "unset" | "unreachable" | string;
  /** false = 无基线（v2.1 之前的旧缓存），mtime 部分跳过 */
  baseline_ready: boolean;
  /** false = 无变更组记录，hash 部分跳过 */
  alter_ready: boolean;
  /** 未入库文件过多未能逐项列出时的说明；null = 全部列出 */
  hidden_note: string | null;
  /** true = 仅同步存档（不移出缓存）；false = 移出回写 */
  keep_cache?: boolean;
  /** true = 缓存池内本体目录已丢失，本次仅检测外部用户目录（UD）变动 */
  bg_missing?: boolean;
}

/** 变更组摘要（详情页配置抽屉） */
export interface AlterSummary {
  version_id: number;
  bg_count: number;
  ud_count: number;
  bytes: number;
  /** ok / missing / drift / none */
  anchor_state: string;
  baseline_ready: boolean;
  user_path_state: string;
  user_path: string | null;
}

/** v22：游玩期用户目录变更监听子目录汇总 */
export interface DetectedSubdir {
  rel_path: string;
  full_path: string;
  file_count: number;
  total_bytes: number;
  log_only: boolean;
  sample_files: string[];
}

/** v22：游玩期用户目录变更监听候选根 */
export interface DetectedUserPathCandidate {
  root_label: string;
  top_dir: string;
  rel_path: string;
  full_path: string;
  subdirs: DetectedSubdir[];
  file_count: number;
  total_bytes: number;
  log_only: boolean;
  sample_files: string[];
  detected_at: string;
  source?: "both" | "watch" | "fingerprint" | string;
  engine?: string | null;
}

/** v22：版本最近游玩捕获到的疑似用户目录清单 */
export interface VersionDetectedUserPaths {
  version_id: number;
  checked_at: string | null;
  candidates: DetectedUserPathCandidate[];
}

/** v22：用户路径自动探测返回 */
export interface UserPathProbeResult {
  version_id: number;
  has_detector_plugins: boolean;
  save_in_game_dir: boolean;
  engine_name: string | null;
  repo_offline: boolean;
  candidates: DetectedUserPathCandidate[];
  message: string | null;
}

/** 游玩期用户目录监听忽略名单条目（带来源与添加时间） */
export interface SaveWatchBlacklistEntry {
  pattern: string;
  source: "default" | "user";
  added_at: string;
}

export type ViewKey =
  | "home"
  | "collections"
  | "transfer"
  | "settings"
  | "detail"
  | "recommend"
  | "history"
  | "wordcloud"
  | "notes";

/**
 * v0.5.0：主页次级筛选范围（只影响最终呈现，不参与首级筛选）
 *
 * - `all`：全部有效档案
 * - `local`：本机 SSD 档案（所属仓库 `storage_type = 'ssd'`，原地直玩；v0.7.0）
 * - `cache`：至少有一个版本已缓存到 HDD 缓存池（v0.7.0 起严格要求 `storage_type = 'hdd'`）
 * - `repo`：指定仓库下的档案
 * - `collection`：指定收藏夹内的档案（v0.5.0 收藏架）
 */
export type HomeScope =
  | { kind: "all" }
  | { kind: "local" }
  | { kind: "cache" }
  | { kind: "repo"; repoId: number }
  | { kind: "collection"; collectionId: number };

/** v0.5.0：收藏夹（多对多归属；`game_ids` 仅含 `status = 'ok'` 的有效档案） */
export interface CollectionRow {
  id: number;
  name: string;
  /** 手动排序序号（`reorder_collections` 维护） */
  sort_order: number;
  /** 是否置顶到侧边栏（最多 5 个） */
  pinned: boolean;
  /** 自定义封面绝对路径（存于 `SakuMeta\bookshelf`；null 时回退首款游戏封面或首字占位） */
  cover_path: string | null;
  created_at: string;
  updated_at: string;
  game_ids: number[];
}

/** v0.5.0：侧边栏收藏夹列表排序方式 */
export type CollectionSortMode = "title" | "created_at" | "manual";

/** v0.5.0：应用关键路径（设置 → 关于，点击直达文件管理器） */
export interface AppPathsInfo {
  /** `<app_data_dir>/sakugame.db` */
  db_path: string;
  /** `SakuPlugin/` 插件库根目录 */
  plugin_dir: string;
  /** 本地元数据根目录 */
  meta_dir: string;
  /** `SakuLog/` 运行日志根目录 */
  log_dir: string;
}

/** v0.7.0 v2：一次版本更新检查的结果（GitHub Releases 最新发布 vs 当前版本） */
export interface AppUpdateInfo {
  /** 当前应用版本（与 getVersion() 同源） */
  current_version: string;
  /** 最新发布版本（已剥离 tag 的 v 前缀） */
  latest_version: string;
  /** 最新版本是否高于当前版本 */
  has_update: boolean;
  /** GitHub Release 页面地址（用系统默认浏览器打开） */
  release_url: string;
  /** Release 正文（可能为空） */
  notes: string | null;
  /** 发布时间（ISO 8601） */
  published_at: string | null;
}

// ---- v0.3.0：在线元数据 & 网络配置 ----

export interface NetworkConfig {
  proxy_mode: "manual" | "system" | string;
  proxy_addr: string;
  download_video: boolean;
  /** v0.4.0：允许自签证书（兼容 SteamTools 等加速器 MITM），默认关闭 */
  allow_insecure_tls: boolean;
}

export interface MetadataSearchItem {
  workno: string;
  title: string;
  maker_name: string | null;
  work_type: string | null;
  thumb_url: string | null;
  intro: string | null;
  /** 数据源：内置 steam 或插件数据源 id（如插件数据源 id） */
  source: string;
}

/** v0.4.0：打开「下载在线元数据」弹窗时的标识层自动识别结果（规格 L3.1） */
export interface SearchHint {
  /** 命中的数据源 id（steam 或插件数据源）；未命中编号时为 null */
  suggested_source: string | null;
  /** 精确编号（命中时）或清洗后的游戏名 */
  query: string;
  /** true = 命中编号，可直接精确直查 */
  auto_search: boolean;
}

export interface MetadataCreators {
  illust_by: string[];
  scenario_by: string[];
  voice_by: string[];
  music_by: string[];
}

export interface MetadataImageAsset {
  url: string;
  local_path: string | null;
}

export interface MetadataDetailSection {
  heading: string | null;
  body: string;
  images: MetadataImageAsset[];
  /** v0.6.0 v3：随笔段落 Markdown 渲染开关（「详情介绍」恒为 false） */
  markdown?: boolean;
}

export type ChangelogDisplayStyle = "auto" | "compact" | "article";
export type ProviderChangelogStyle = "compact" | "article";

export interface MetadataChangelogItem {
  version: string | null;
  date: string | null;
  body: string;
  markdown?: boolean;
  images?: MetadataImageAsset[];
}

export interface MetadataVideoAsset {
  url: string;
  local_path: string | null;
  title: string | null;
  /** 视频封面缩略图（未来多源复用；老数据为 null） */
  thumb_url?: string | null;
  /** 视频封面缩略图本地缓存（随元数据下载，不受「下载视频」开关控制） */
  thumb_local?: string | null;
}

export interface GameMetadata {
  game_id: number;
  source: string;
  workno: string | null;
  title: string | null;
  work_type: string | null;
  age_category: string | null;
  series_name: string | null;
  maker_name: string | null;
  maker_id: string | null;
  release_date: string | null;
  rating: number | null;
  /** 标签 ID 数组（历史 3 位数字 id 如 "326"，或 Steam 通用词 `st_<tagid>` 如 "st_1628"），展示时经词表渲染为中文原名 */
  tags: string[];
  /** 平台原始标签（只读；未命中统一词表的零散平台词），不进编辑补丁 */
  raw_tags: string[];
  creators: MetadataCreators;
  details: MetadataDetailSection[];
  changelog: MetadataChangelogItem[];
  cover_url: string | null;
  cover_local: string | null;
  thumb_url: string | null;
  thumb_local: string | null;
  samples: MetadataImageAsset[];
  videos: MetadataVideoAsset[];
  source_url?: string | null;
  updated_at: string;
}

/** 详情页「直达链接」自定义网址条目 */
export interface GameCustomLink {
  name: string;
  url: string;
}

/** 详情页「直达链接」版本目录信息 */
export interface GameVersionLinkInfo {
  version_id: number;
  display_name: string;
  repo_path: string | null;
  cache_path: string | null;
}

/** 详情页「直达链接」聚合结构 */
export interface GameDirectLinks {
  meta_dir: string | null;
  repo_root: string | null;
  repo_online: boolean;
  versions: GameVersionLinkInfo[];
  auto_source_url: string | null;
  custom_links: GameCustomLink[];
}

/** 编辑档案弹窗提交的元数据补丁（v0.3.0_2）：文字字段、段落与图集；不含缩略图 / 视频 */
export interface GameMetadataPatch {
  title: string | null;
  workno: string | null;
  work_type: string | null;
  age_category: string | null;
  series_name: string | null;
  maker_name: string | null;
  maker_id: string | null;
  release_date: string | null;
  rating: number | null;
  tags: string[];
  creators: MetadataCreators;
  details: MetadataDetailSection[];
  changelog: MetadataChangelogItem[];
  cover_local: string | null;
  cover_url: string | null;
  samples: MetadataImageAsset[];
}

/** 导入图片的用途：详情段落配图 / 主封面 / 样本图 / 更新日志配图 */
export type MetaImageKind = "detail" | "cover" | "sample" | "changelog";

export interface MetadataConflictField {
  key: string;
  label: string;
  kind: "text" | "tags" | "media" | "fold" | "video" | string;
  old_display: string;
  new_display: string;
  old_tags: string[];
  new_tags: string[];
  old_thumb: string | null;
  new_thumb: string | null;
}

export interface MetadataFetchOutcome {
  status: "applied" | "conflict" | "cancelled" | string;
  session_id: string | null;
  conflicts: MetadataConflictField[];
  auto_filled_count: number;
  skipped_same_count: number;
}

export interface MetadataConflictChoice {
  key: string;
  choice: "old" | "new";
}

export interface MetadataProgressEvent {
  game_id: number;
  stage: string;
  done: number;
  total: number;
  downloaded_bytes: number;
  known_total_bytes: number;
  speed_bps: number;
  active_count: number;
}

export interface VideoAvailability {
  url: string;
  local_path: string | null;
  local_ok: boolean;
  title: string | null;
}

// ---------------------------------------------------------------------------
// v0.4.0 扩展插槽（Phase C）
// ---------------------------------------------------------------------------

export interface PluginSubSource {
  id: string;
  badge: string;
  changelogStyle?: ProviderChangelogStyle;
}

export interface PluginProviderInfo {
  id: string;
  label: string;
  pluginId: string;
  changelogStyle?: ProviderChangelogStyle;
  subSources: PluginSubSource[];
}

export interface PluginCatalogInfo {
  badge: string;
  tags: number;
  mappings: number;
}

/** `type === "select"` 的单个下拉选项（协议 §4） */
export interface PluginSettingOption {
  value: string;
  label: string;
}

export interface PluginSettingDef {
  key: string;
  label: string;
  /** text | password | boolean | file | select */
  type: string;
  default: unknown;
  placeholder?: string;
  /** `type === "file"`：文件选择过滤扩展名（如 `["exe"]`） */
  file_filters?: string[];
  /** `type === "select"`：静态下拉选项 */
  options?: PluginSettingOption[];
}

/** 启动器参数项：字面量模板串，或「配置项非空时才追加」的条件参数组（协议 §2.2） */
export type PluginLauncherArg =
  | string
  | {
      /** 形如 `config.<key>` */
      when_set: string;
      values: string[];
    };

/** 启动器游玩监控配置（协议 §2.4） */
export interface PluginLauncherMonitor {
  /** version_dir | none */
  mode: string;
  start_timeout_secs: number;
}

/** 插件清单声明的启动器（协议 §2.1，字段名沿用 plugin.json 的 snake_case） */
export interface PluginLauncherDef {
  id: string;
  label: string;
  description?: string;
  /** env | hook | standalone */
  layer: string;
  executable: string;
  args?: PluginLauncherArg[];
  /** exe_dir | tool_dir | version_dir */
  cwd?: string;
  supported_exts?: string[];
  require_game_exe?: boolean;
  required_config?: string[];
  monitor?: PluginLauncherMonitor;
}

/** v0.7.0 v2：已启用插件提供的启动器（后端 `LauncherInfo`，camelCase） */
export interface LauncherInfo {
  /** `<plugin_id>:<launcher_id>` */
  key: string;
  pluginId: string;
  pluginName: string;
  launcherId: string;
  label: string;
  description: string;
  /** env | hook | standalone */
  layer: string;
  /** exe_dir | tool_dir | version_dir */
  cwd: string;
  supportedExts: string[];
  requireGameExe: boolean;
  /** version_dir | none */
  monitorMode: string;
  startTimeoutSecs: number;
  /** requiredConfig 是否已全部配置非空 */
  configured: boolean;
  missingConfigKeys: string[];
}

export interface PluginInfo {
  id: string;
  name: string;
  version: string;
  description: string;
  dir: string;
  enabled: boolean;
  error: string | null;
  catalog: PluginCatalogInfo | null;
  providers: PluginProviderInfo[];
  /** v0.7.0 v2：插件声明的启动器（卡片「启动器 ×N」徽章用） */
  launchers: PluginLauncherDef[];
  saveDetectors?: { id: string; label: string; description?: string }[];
  settingsSchema: PluginSettingDef[];
  config: Record<string, unknown>;
}

export interface PluginPythonStatus {
  available: boolean;
  program: string;
  prefixArgs: string[];
  version: string;
  custom: boolean;
}

export interface ActiveTagInfo {
  id: string;
  name: string;
  plugin: string | null;
  aliases: string[];
}

export interface ActiveGroupInfo {
  key: string;
  label: string;
  /** core | r18 */
  scope: string;
  pluginId: string | null;
  badge: string | null;
  color?: string | null;
  pluginColor?: string | null;
  tags: ActiveTagInfo[];
}

export interface ActiveCatalog {
  groups: ActiveGroupInfo[];
}

export interface ActiveProvider {
  id: string;
  label: string;
  pluginId: string;
  pluginName: string;
  badge: string | null;
  changelogStyle?: ProviderChangelogStyle;
  subSources: PluginSubSource[];
  urlPatterns: string[];
  idPatterns: string[];
}

export interface GlobalNoteRow {
  id: number;
  title: string;
  body: string;
  markdown: boolean;
  pinned: boolean;
  image_path: string | null;
  created_at: string;
  updated_at: string;
}

export interface GlobalNotePatch {
  title: string;
  body: string;
  markdown: boolean;
  pinned: boolean;
  image_path: string | null;
}
