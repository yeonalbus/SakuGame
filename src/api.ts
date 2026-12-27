import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  ActiveCatalog,
  ActiveProvider,
  AlterRef,
  AlterSummary,
  AppPathsInfo,
  AppUpdateInfo,
  ArchivePreflightResult,
  BlocklistRow,
  CacheConfig,
  CacheUsage,
  ChangelogDisplayStyle,
  CollectionRow,
  DeleteCachePreview,
  DrawRecommendRequest,
  DrawRecommendResult,
  EvictionFeedbackPayload,
  EvictionPlanResult,
  ExeCandidate,
  GameCustomLink,
  GameDetail,
  GameDirectLinks,
  GameMetadataPatch,
  GameRow,
  GlobalNotePatch,
  GlobalNoteRow,
  LauncherInfo,
  LaunchMode,
  MetadataConflictChoice,
  MetadataDetailSection,
  MetadataFetchOutcome,
  MetadataProgressEvent,
  MetadataSearchItem,
  MetaImageKind,
  MissingGameRow,
  NetworkConfig,
  NewRepository,
  PlayStateEvent,
  PluginInfo,
  PluginPythonStatus,
  RecommendFilter,
  RecommendMode,
  RecommendPoolCount,
  RepositoryDeletePreview,
  RepositoryRow,
  SaveWatchBlacklistEntry,
  ScanProgress,
  ScanSummary,
  SearchHint,
  TransferPreflight,
  TransferProgressEvent,
  TransferTaskView,
  UnblockOutcome,
  VersionState,
  VideoAvailability,
  UserPathProbeResult,
  VersionDetectedUserPaths,
  WritebackCandidates,
} from "./types";

export const api = {
  // 仓库
  listRepositories: () => invoke<RepositoryRow[]>("list_repositories"),
  checkRepository: (repositoryId: number) =>
    invoke<RepositoryRow>("check_repository", { repositoryId }),
  addRepository: (payload: NewRepository) => invoke<number>("add_repository", { payload }),
  updateRepository: (repositoryId: number, payload: NewRepository) =>
    invoke<void>("update_repository", { repositoryId, payload }),
  deleteRepository: (repositoryId: number) =>
    invoke<void>("delete_repository", { repositoryId }),

  // 档案
  listGames: (repositoryId?: number | null) =>
    invoke<GameRow[]>("list_games", { repositoryId: repositoryId ?? null }),
  getGame: (gameId: number) => invoke<GameDetail>("get_game", { gameId }),
  updateGame: (
    gameId: number,
    displayName: string,
    gameCode: string | null,
    coverPath: string | null,
  ) => invoke<void>("update_game", { gameId, displayName, gameCode, coverPath }),
  setGameUserRating: (gameId: number, userRating: number | null) =>
    invoke<void>("set_game_user_rating", { gameId, userRating }),
  deleteGame: (gameId: number) => invoke<void>("delete_game", { gameId }),
  listMissingGames: (repositoryId: number) =>
    invoke<MissingGameRow[]>("list_missing_games", { repositoryId }),
  setMissingGameResolved: (gameId: number, resolved: boolean) =>
    invoke<void>("set_missing_game_resolved", { gameId, resolved }),
  deleteMissingGame: (gameId: number) =>
    invoke<void>("delete_missing_game", { gameId }),

  // 版本
  /** v0.6.0 v2：`languages` 省略 / 传 null 时后端保持原值，避免误清空语言 */
  updateVersion: (
    versionId: number,
    displayName: string,
    note: string | null,
    languages?: string[] | null,
  ) =>
    invoke<void>("update_version", {
      versionId,
      displayName,
      note,
      languages: languages ?? null,
    }),
  /** v0.5.0：手动编辑游玩次数与累计时长（秒）；启动中 / 游玩中会被后端拒绝 */
  updateVersionPlayStats: (versionId: number, playCount: number, playDurationSecs: number) =>
    invoke<void>("update_version_play_stats", { versionId, playCount, playDurationSecs }),
  setSelectedVersion: (gameId: number, versionId: number) =>
    invoke<void>("set_selected_version", { gameId, versionId }),
  setSelectedExecutable: (versionId: number, executableId: number) =>
    invoke<void>("set_selected_executable", { versionId, executableId }),
  deleteVersion: (versionId: number) => invoke<void>("delete_version", { versionId }),
  createManualVersion: (
    gameId: number,
    relativePath: string,
    executableRelativePath: string,
    displayName?: string | null,
    languages?: string[] | null,
  ) =>
    invoke<number>("create_manual_version", {
      gameId,
      relativePath,
      executableRelativePath,
      displayName: displayName ?? null,
      languages: languages ?? null,
    }),
  addManualExecutable: (versionId: number, relativePath: string) =>
    invoke<number>("add_manual_executable", { versionId, relativePath }),
  deleteManualExecutable: (versionId: number, executableId: number) =>
    invoke<void>("delete_manual_executable", { versionId, executableId }),
  listExecutableCandidates: (repositoryId: number, relativePath: string, maxDepth?: number) =>
    invoke<ExeCandidate[]>("list_executable_candidates", {
      repositoryId,
      relativePath,
      maxDepth: maxDepth ?? null,
    }),

  // ---- 版本语言与自定义语言（v0.6.0 v2）----
  /** 全局自定义语言词表；默认 6 项是前端内置常量，不在此列表内 */
  getCustomLanguages: () => invoke<string[]>("get_custom_languages"),
  addCustomLanguage: (name: string) => invoke<string[]>("add_custom_language", { name }),
  /** 删除确认弹窗用：统计全库（含失效记录）多少个版本正在使用该语言 */
  countVersionsUsingLanguage: (name: string) =>
    invoke<number>("count_versions_using_language", { name }),
  /** 删除自定义语言，并级联清除所有版本上的该语言 */
  deleteCustomLanguage: (name: string) => invoke<string[]>("delete_custom_language", { name }),

  // ---- 界面偏好设置（v0.6.0 v3）----
  /** 「Markdown 渲染默认开关」：仅作用于新建随笔段落，缺省 false */
  getMarkdownDefaultEnabled: () => invoke<boolean>("get_markdown_default_enabled"),
  setMarkdownDefaultEnabled: (enabled: boolean) =>
    invoke<boolean>("set_markdown_default_enabled", { enabled }),
  getChangelogDisplayStyle: () =>
    invoke<ChangelogDisplayStyle>("get_changelog_display_style"),
  setChangelogDisplayStyle: (style: ChangelogDisplayStyle) =>
    invoke<ChangelogDisplayStyle>("set_changelog_display_style", { style }),
  getSteamChangelogTypes: () => invoke<number[]>("get_steam_changelog_types"),
  setSteamChangelogTypes: (types: number[]) =>
    invoke<number[]>("set_steam_changelog_types", { types }),
  getCloseToTray: () => invoke<boolean>("get_close_to_tray"),
  setCloseToTray: (enabled: boolean) =>
    invoke<boolean>("set_close_to_tray", { enabled }),
  confirmExitApp: () => invoke<void>("confirm_exit_app"),

  // 黑名单
  listBlocklist: () => invoke<BlocklistRow[]>("list_blocklist"),
  unblock: (blocklistId: number) => invoke<UnblockOutcome>("unblock", { blocklistId }),

  // 扫描
  startScan: (repositoryId: number) => invoke<number>("start_scan", { repositoryId }),
  startScanAll: () => invoke<number>("start_scan_all"),
  scanSingleGame: (gameId: number) => invoke<number>("scan_single_game", { gameId }),
  pauseScan: () => invoke<void>("pause_scan"),
  resumeScan: () => invoke<void>("resume_scan"),
  cancelScan: () => invoke<void>("cancel_scan"),
  scanStatus: () => invoke<ScanProgress | null>("scan_status"),

  // ---- 缓存池（v2）----
  getCacheConfig: () => invoke<[CacheConfig, CacheUsage]>("get_cache_config"),
  setCacheConfig: (root: string | null, quotaBytes: number) =>
    invoke<void>("set_cache_config", { root, quotaBytes }),
  getCacheUsage: () => invoke<CacheUsage>("get_cache_usage"),
  // ---- v0.9.0：缓存不足智能淘汰推荐 ----
  getEvictionPlan: (versionId: number) =>
    invoke<EvictionPlanResult>("get_eviction_plan", { versionId }),
  getEvictionPlanForBytes: (
    targetGameName: string,
    targetVersionLabel: string,
    needBytes: number,
  ) =>
    invoke<EvictionPlanResult>("get_eviction_plan_for_bytes", {
      targetGameName,
      targetVersionLabel,
      needBytes,
    }),
  submitEvictionFeedback: (payload: EvictionFeedbackPayload) =>
    invoke<number[]>("submit_eviction_feedback", { payload }),
  // ---- v0.9.0 Phase 3：智能抽卡推荐 ----
  drawRecommendations: (req: DrawRecommendRequest) =>
    invoke<DrawRecommendResult>("draw_recommendations", { req }),
  countRecommendPool: (filter: RecommendFilter) =>
    invoke<RecommendPoolCount>("count_recommend_pool", { filter }),
  recordRecommendFeedback: (
    gameId: number,
    mode: RecommendMode,
    action: "shown" | "clicked" | "launched" | "dismissed",
  ) => invoke<void>("record_recommend_feedback", { gameId, mode, action }),
  clearRecommendCooldown: () => invoke<number>("clear_recommend_cooldown"),
  preflightTransfer: (versionId: number) =>
    invoke<TransferPreflight>("preflight_transfer", { versionId }),

  // ---- 搬运（v2）----
  startTransfer: (versionId: number) => invoke<number>("start_transfer", { versionId }),
  listTransfers: () => invoke<TransferTaskView[]>("list_transfers"),
  getVersionTransfer: (versionId: number) =>
    invoke<TransferTaskView | null>("get_version_transfer", { versionId }),
  getVersionStates: (gameId: number) => invoke<VersionState[]>("get_version_states", { gameId }),
  pauseTransfer: (taskId: number) => invoke<void>("pause_transfer", { taskId }),
  resumeTransfer: (taskId: number) => invoke<void>("resume_transfer", { taskId }),
  cancelTransfer: (taskId: number) => invoke<void>("cancel_transfer", { taskId }),
  retryTransfer: (taskId: number) => invoke<number>("retry_transfer", { taskId }),
  removeCache: (versionId: number) => invoke<void>("remove_cache", { versionId }),

  // ---- v0.8.0：SSD → HDD 整游戏入库（archive）----
  preflightArchiveGame: (
    gameId: number,
    targetRepoId: number,
    keepVersionId: number | null = null,
  ) =>
    invoke<ArchivePreflightResult>("preflight_archive_game", {
      gameId,
      targetRepoId,
      keepVersionId,
    }),
  startArchiveGame: (
    gameId: number,
    targetRepoId: number,
    cleanupMode: "delete" | "move_to_cache",
    keepVersionId: number | null = null,
  ) =>
    invoke<number>("start_archive_game", {
      gameId,
      targetRepoId,
      cleanupMode,
      keepVersionId,
    }),
  retryArchiveFailedFiles: (taskId: number) =>
    invoke<number>("retry_archive_failed_files", { taskId }),

  // ---- 变更组 / 回写（v2.1）----
  startWriteback: (versionId: number, keepCache = false, allowMissingCache = false) =>
    invoke<number>("start_writeback", { versionId, keepCache, allowMissingCache }),
  getWritebackPlan: (taskId: number) =>
    invoke<WritebackCandidates>("get_writeback_plan", { taskId }),
  /** v0.9.0：移出缓存前预检存档变更（纯读，不建任务） */
  detectCacheChanges: (versionId: number) =>
    invoke<WritebackCandidates>("detect_cache_changes", { versionId }),
  confirmWriteback: (taskId: number, selection: AlterRef[]) =>
    invoke<void>("confirm_writeback", { taskId, selection }),
  abortWriteback: (taskId: number) => invoke<void>("abort_writeback", { taskId }),
  setVersionUserPath: (versionId: number, path: string | null) =>
    invoke<void>("set_version_user_path", { versionId, path }),
  getAlterSummary: (versionId: number) =>
    invoke<AlterSummary>("get_alter_summary", { versionId }),
  // ---- v22：游玩期用户目录监听 ----
  getVersionDetectedUserPaths: (versionId: number) =>
    invoke<VersionDetectedUserPaths>("get_version_detected_user_paths", { versionId }),
  probeVersionUserPaths: (versionId: number) =>
    invoke<UserPathProbeResult>("probe_version_user_paths", { versionId }),
  dismissDetectedUserPath: (versionId: number, fullPath: string) =>
    invoke<void>("dismiss_detected_user_path", { versionId, fullPath }),
  getSaveWatchBlacklist: () =>
    invoke<SaveWatchBlacklistEntry[]>("get_save_watch_blacklist"),
  addSaveWatchBlacklistPattern: (pattern: string) =>
    invoke<SaveWatchBlacklistEntry[]>("add_save_watch_blacklist_pattern", { pattern }),
  removeSaveWatchBlacklistPattern: (pattern: string) =>
    invoke<SaveWatchBlacklistEntry[]>("remove_save_watch_blacklist_pattern", { pattern }),
  resetSaveWatchBlacklist: () =>
    invoke<SaveWatchBlacklistEntry[]>("reset_save_watch_blacklist"),
  ignoreSaveWatchTopDir: (topDir: string, versionId?: number | null) =>
    invoke<SaveWatchBlacklistEntry[]>("ignore_save_watch_top_dir", {
      topDir,
      versionId: versionId ?? null,
    }),

  // ---- 启动 / 仓库（v2）----
  launchGame: (gameId: number) => invoke<void>("launch_game", { gameId }),
  getRepositoryDeletePreview: (repositoryId: number) =>
    invoke<RepositoryDeletePreview>("get_repository_delete_preview", { repositoryId }),
  /** v0.7.0：删档前的缓存联动预览（运行中 / 在途任务 / 待清理缓存） */
  getGameDeletePreview: (gameId: number) =>
    invoke<DeleteCachePreview>("get_game_delete_preview", { gameId }),
  /** v0.7.0：删版本前的缓存联动预览 */
  getVersionDeletePreview: (versionId: number) =>
    invoke<DeleteCachePreview>("get_version_delete_preview", { versionId }),

  // ---- 在线元数据 & 网络（v0.3.0）----
  getNetworkConfig: () => invoke<NetworkConfig>("get_network_config"),
  setNetworkConfig: (config: NetworkConfig) => invoke<void>("set_network_config", { config }),
  /** v0.4.0：多源搜索（source = 内置 steam 或插件数据源 id） */
  searchMetadata: (source: string, keyword: string) =>
    invoke<MetadataSearchItem[]>("search_metadata", { source, keyword }),
  /** v0.4.0：多源抓取（source = 内置 steam 或插件数据源 id） */
  fetchMetadata: (
    gameId: number,
    source: string,
    workno: string,
    forceOverwrite = false,
    steamChangelogTypes: number[] | null = null,
  ) =>
    invoke<MetadataFetchOutcome>("fetch_metadata", {
      gameId,
      source,
      workno,
      forceOverwrite,
      steamChangelogTypes,
    }),
  /** v0.4.0：打开弹窗时自动识别目录编号 / 清洗游戏名 */
  detectGameSearchHint: (gameId: number) =>
    invoke<SearchHint>("detect_game_search_hint", { gameId }),
  cancelMetadataFetch: () => invoke<void>("cancel_metadata_fetch"),
  resolveMetadataConflict: (sessionId: string, choices: MetadataConflictChoice[]) =>
    invoke<void>("resolve_metadata_conflict", { sessionId, choices }),
  cancelMetadataConflict: (sessionId: string) =>
    invoke<void>("cancel_metadata_conflict", { sessionId }),
  checkGameVideos: (gameId: number) =>
    invoke<VideoAvailability[]>("check_game_videos", { gameId }),

  // ---- 编辑档案弹窗（v0.3.0_2）----
  updateGameMetadata: (gameId: number, patch: GameMetadataPatch) =>
    invoke<void>("update_game_metadata", { gameId, patch }),
  importGameMetaImage: (gameId: number, sourcePath: string, kind: MetaImageKind) =>
    invoke<string>("import_game_meta_image", { gameId, sourcePath, kind }),
  importGameMetaImageFromUrl: (gameId: number, url: string, kind: MetaImageKind) =>
    invoke<string>("import_game_meta_image_from_url", { gameId, url, kind }),
  /**
   * v0.6.0 v2：保存「我的随笔」——只写 `games.user_notes_json`，绝不触碰在线元数据
   * （未下载过元数据的档案同样可保存）；落库后后端清理未被引用的孤立配图。
   */
  updateGameUserNotes: (gameId: number, notes: MetadataDetailSection[]) =>
    invoke<MetadataDetailSection[]>("update_game_user_notes", { gameId, notes }),
  /** v0.6.0 v2：导入随笔本地配图，返回落盘路径（独立于在线元数据媒体目录） */
  importUserNoteImage: (gameId: number, sourcePath: string) =>
    invoke<string>("import_user_note_image", { gameId, sourcePath }),
  /** 从在线链接下载随笔配图并落盘，返回本地路径 */
  importUserNoteImageFromUrl: (gameId: number, url: string) =>
    invoke<string>("import_user_note_image_from_url", { gameId, url }),

  // ---- 扩展插槽（v0.4.0 Phase C）----
  openPluginDir: () => invoke<void>("open_plugin_dir"),
  scanPlugins: () => invoke<PluginInfo[]>("scan_plugins"),
  listPlugins: () => invoke<PluginInfo[]>("list_plugins"),
  setPluginEnabled: (id: string, enabled: boolean) =>
    invoke<PluginInfo[]>("set_plugin_enabled", { id, enabled }),
  setPluginConfig: (id: string, config: unknown) =>
    invoke<void>("set_plugin_config", { id, config }),
  pluginPythonStatus: (refresh = false) =>
    invoke<PluginPythonStatus>("plugin_python_status", { refresh }),
  setPluginPythonPath: (path: string) => invoke<void>("set_plugin_python_path", { path }),
  getActiveCatalog: () => invoke<ActiveCatalog>("get_active_catalog"),
  getActiveProviders: () => invoke<ActiveProvider[]>("get_active_providers"),
  getPluginLogs: (id: string) => invoke<string | null>("get_plugin_logs", { id }),

  // ---- v0.7.0 v2：启动器插件（协议 §2 / §5）----
  /** 已启用插件提供的启动器清单（含 `configured` / `missingConfigKeys` 就绪状态） */
  listActiveLaunchers: () => invoke<LauncherInfo[]>("list_active_launchers"),
  /**
   * 保存版本级启动配置：`direct` / `steam` / `plugins`。
   * `plugins` 模式要求 `launcherIds` 非空，且遵守 standalone 全互斥、hook 最多 1 个。
   */
  setVersionLaunchConfig: (
    versionId: number,
    launchMode: LaunchMode,
    launcherIds: string[],
    steamAppId: string | null,
  ) =>
    invoke<void>("set_version_launch_config", {
      versionId,
      launchMode,
      launcherIds,
      steamAppid: steamAppId,
    }),

  // ---- v0.5.0：应用路径 / 文件管理器直达 ----
  getAppPaths: () => invoke<AppPathsInfo>("get_app_paths"),
  backupDatabase: (destPath: string) => invoke<number>("backup_database", { destPath }),
  /** v0.9.0：将前端未捕获异常转发至 `SakuLog/` */
  logFrontendError: (
    level: "INFO" | "WARN" | "ERROR",
    source: string,
    message: string,
  ) => invoke<void>("log_frontend_error", { level, source, message }).catch(() => {}),
  /** v0.7.0 v2：检查 GitHub Releases 是否有新版本（启动静默 / 关于页手动共用） */
  checkAppUpdate: () => invoke<AppUpdateInfo>("check_app_update"),
  /** `select = true` 时在文件管理器中定位并高亮目标（用于 `.db` 文件） */
  openInExplorer: (path: string, select = false) =>
    invoke<void>("open_in_explorer", { path, select }),
  openRepositoryPath: (repositoryId: number) =>
    invoke<void>("open_repository_path", { repositoryId }),
  /** `target = "repo"` 打开版本仓库目录，`"cache"` 打开缓存池目录 */
  openVersionPath: (versionId: number, target: "repo" | "cache") =>
    invoke<void>("open_version_path", { versionId, target }),
  getGameDirectLinks: (gameId: number) =>
    invoke<GameDirectLinks>("get_game_direct_links", { gameId }),
  updateGameCustomLinks: (gameId: number, links: GameCustomLink[]) =>
    invoke<GameCustomLink[]>("update_game_custom_links", { gameId, links }),

  // ---- v0.5.0：收藏架（多收藏夹） ----
  listCollections: () => invoke<CollectionRow[]>("list_collections"),
  createCollection: (name: string) => invoke<CollectionRow>("create_collection", { name }),
  renameCollection: (collectionId: number, name: string) =>
    invoke<void>("rename_collection", { collectionId, name }),
  deleteCollection: (collectionId: number) =>
    invoke<void>("delete_collection", { collectionId }),
  reorderCollections: (orderedIds: number[]) =>
    invoke<void>("reorder_collections", { orderedIds }),
  /** 返回实际新增条数（已存在的关系不重复计数） */
  addGamesToCollection: (collectionId: number, gameIds: number[]) =>
    invoke<number>("add_games_to_collection", { collectionId, gameIds }),
  /** 返回实际移出条数 */
  removeGamesFromCollection: (collectionId: number, gameIds: number[]) =>
    invoke<number>("remove_games_from_collection", { collectionId, gameIds }),
  /** 单游戏覆盖设置所属收藏夹（编辑档案保存时使用） */
  setGameCollections: (gameId: number, collectionIds: number[]) =>
    invoke<void>("set_game_collections", { gameId, collectionIds }),
  /** 置顶 / 取消置顶收藏夹到侧栏（最多 5 个） */
  setCollectionPinned: (collectionId: number, pinned: boolean) =>
    invoke<void>("set_collection_pinned", { collectionId, pinned }),
  /** 为收藏夹设置自定义封面（导入 SakuMeta\bookshelf） */
  setCollectionCover: (collectionId: number, sourcePath: string) =>
    invoke<string>("set_collection_cover", { collectionId, sourcePath }),
  /** 从在线链接设置收藏夹自定义封面（下载并导入 SakuMeta\bookshelf） */
  setCollectionCoverFromUrl: (collectionId: number, url: string) =>
    invoke<string>("set_collection_cover_from_url", { collectionId, url }),
  /** 清除收藏夹自定义封面，恢复默认 */
  clearCollectionCover: (collectionId: number) =>
    invoke<void>("clear_collection_cover", { collectionId }),

  // ---- v1.0.0：全局便签 ----
  listGlobalNotes: () => invoke<GlobalNoteRow[]>("list_global_notes"),
  createGlobalNote: (patch: GlobalNotePatch) =>
    invoke<GlobalNoteRow>("create_global_note", { patch }),
  updateGlobalNote: (noteId: number, patch: GlobalNotePatch) =>
    invoke<GlobalNoteRow>("update_global_note", { noteId, patch }),
  toggleGlobalNotePin: (noteId: number, pinned: boolean) =>
    invoke<GlobalNoteRow>("toggle_global_note_pin", { noteId, pinned }),
  deleteGlobalNote: (noteId: number) =>
    invoke<void>("delete_global_note", { noteId }),
  importGlobalNoteImage: (sourcePath: string) =>
    invoke<string>("import_global_note_image", { sourcePath }),
  importGlobalNoteImageFromUrl: (url: string) =>
    invoke<string>("import_global_note_image_from_url", { url }),
};

export function onScanProgress(cb: (p: ScanProgress) => void): Promise<UnlistenFn> {
  return listen<ScanProgress>("scan://progress", (e) => cb(e.payload));
}

export function onScanFinished(cb: (s: ScanSummary) => void): Promise<UnlistenFn> {
  return listen<ScanSummary>("scan://finished", (e) => cb(e.payload));
}

export function onScanFailed(
  cb: (p: { job_id: number; message: string }) => void,
): Promise<UnlistenFn> {
  return listen<{ job_id: number; message: string }>("scan://failed", (e) => cb(e.payload));
}

export function onTransferProgress(
  cb: (p: TransferProgressEvent) => void,
): Promise<UnlistenFn> {
  return listen<TransferProgressEvent>("transfer://progress", (e) => cb(e.payload));
}

export function onTransferState(
  cb: (t: TransferTaskView | null) => void,
): Promise<UnlistenFn> {
  return listen<TransferTaskView | null>("transfer://state", (e) => cb(e.payload));
}

export function onCacheUsage(cb: (u: CacheUsage) => void): Promise<UnlistenFn> {
  return listen<CacheUsage>("cache://usage", (e) => cb(e.payload));
}

export function onMetadataProgress(
  cb: (p: MetadataProgressEvent) => void,
): Promise<UnlistenFn> {
  return listen<MetadataProgressEvent>("metadata://progress", (e) => cb(e.payload));
}

/** v0.5.0：游玩状态变化（starting / playing / idle，结束类事件可能带 reason） */
export function onPlayState(cb: (p: PlayStateEvent) => void): Promise<UnlistenFn> {
  return listen<PlayStateEvent>("play://state", (e) => cb(e.payload));
}

/** v1.0.0：系统托盘菜单直达页面 */
export function onTrayNavigate(cb: (target: "notes" | "transfer") => void): Promise<UnlistenFn> {
  return listen<"notes" | "transfer">("tray://navigate", (e) => cb(e.payload));
}

/** v1.0.0：存在活跃搬运任务时退出前的确认请求 */
export function onTrayConfirmExit(cb: (activeCount: number) => void): Promise<UnlistenFn> {
  return listen<number>("tray://confirm-exit", (e) => cb(e.payload));
}

/** 读取后端 AppError 的 kind 标识 */
export function errorKind(err: unknown): string | null {
  if (err && typeof err === "object" && "kind" in err) {
    const k = (err as { kind: unknown }).kind;
    return typeof k === "string" ? k : null;
  }
  return null;
}

/** 把后端 AppError（{ kind, message }）转成可读文本 */
export function errorText(err: unknown): string {
  if (typeof err === "string") return err;
  if (err && typeof err === "object" && "message" in err) {
    return String((err as { message: unknown }).message);
  }
  return String(err);
}

export function formatBytes(bytes: number): string {
  if (!bytes || bytes < 0) return "-";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v >= 100 ? v.toFixed(0) : v.toFixed(1)} ${units[i]}`;
}
