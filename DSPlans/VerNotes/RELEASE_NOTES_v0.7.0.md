# SakuGame v0.7.0

> 自 v0.6.0（2026-12-13）以来共 10 个提交。本版主题是**本机 SSD 仓库原地直玩与删除/冲突安全边界、启动器插件扩展链与 Steam 协议启动、GitHub Releases 版本更新检测，以及详情页启动区左操作台 + 右迷你 Tab 双栏重构**。数据结构变化：schema v13 → v15，**平滑迁移**（`repositories` 新增 `storage_type` 列、`game_versions` 新增 `launch_mode` / `launcher_ids_json` / `steam_appid` 列；启动时自动补齐，不清空既有数据），升级仅需替换产物。

## ✨ 新增功能

- **本机 SSD 仓库原地直玩与安全边界**（`src-tauri/src/db.rs`、`src-tauri/src/cache.rs`、`src-tauri/src/commands.rs`、`src-tauri/src/transfer.rs`、`src-tauri/src/anchor.rs`、`src/homeFilterState.ts`、`src/components/Sidebar.vue`、`src/components/GameCard.vue`、`src/views/SettingsView.vue`、`src/views/GameDetailView.vue`、`src/components/EditArchiveDialog.vue`）：
  - 数据库升级至 schema v14，`repositories` 新增 `storage_type`（`hdd` / `ssd`，默认 `hdd`）。
  - `cache::paths_overlap` 按路径分量执行双向重叠校验，接入建库、改库与缓存池配置三个入口；切换仓库类型前硬拦截已缓存版本、在途任务与运行中游戏。
  - 新增 `get_game_delete_preview` 与 `get_version_delete_preview`，删档案 / 删版本 / 删仓库均先拦截运行中游戏与在途任务，再按 `storage_type` 决定是否联动清理缓存池副本（SSD 仓库绝不碰缓存池）。
  - `launch_game` 按仓库类型分流：SSD 仓库原地解析启动目标，不查 `cache_entries` 且无需配置缓存池，并对仓库未连接、版本目录缺失与压缩包未就绪（`ArchiveUnsupported`）给出明确拦截；`preflight_transfer` / `start_transfer` / `remove_cache` / `start_writeback` 入口及 `transfer.rs` 兜底拒绝 SSD 仓库。
  - 设置页新增 HDD/SSD 类型选择与「编辑仓库」流程；侧栏在「全部」与「缓存」之间新增「本机」范围（`localCount === 0` 时整体隐藏并自动回退），主页卡片右下角新增互斥角标（「本机」/「缓存」）。
- **启动器插件扩展链与 Steam 协议启动**（`src-tauri/src/db.rs`、`src-tauri/src/plugins.rs`、`src-tauri/src/play_monitor.rs`、`src-tauri/src/commands.rs`、`src/components/EditArchiveDialog.vue`、`src/views/SettingsView.vue`、`src/views/GameDetailView.vue`）：
  - 数据库升级至 schema v15，`game_versions` 新增 `launch_mode`（`direct` / `steam` / `plugins`）、`launcher_ids_json` 与 `steam_appid`。
  - `plugins.rs` 扩展 `capabilities.launchers`（`LauncherDef` / `ConditionalArg` / `monitor`）与 `settings_schema` 的 `file` / `select` 控件；新增 `list_active_launchers` 与 `set_version_launch_config` 命令。
  - 新增 `resolve_launcher_chain` 分层求值引擎：校验启动器存在性、`standalone` 与 `hook` 互斥及 `required_config` 就绪状态，按 `env → hook` 顺序从内向外展开 `{{exe}}` / `{{target_exe}}` / `{{target_args}}` / `{{exe_dir}}` / `{{version_dir}}` / `{{config.<key>}}` 占位符，并按协议合并 `cwd` 与 `monitor`。
  - `launch_game` 支持三种模式：`direct`（原生直启）、`steam`（通过 `steam://rungameid/<appid>` 启动，AppID 优先取版本覆写、其次取元数据编号，启动超时 120s）与 `plugins`（按链求值后 `spawn`，`monitor = none` 时不计入游玩监控）；`PlayMonitor` 新增 `start_with_timeout` 支持会话级超时（下限钳制 10s）。
  - 「编辑档案」新增第 5 页签「插件配置」，支持原生直启、内置 Steam 与已启用启动器组合配置，并在底部实时预览执行链路；设置页插件卡片新增「启动器 ×N」徽章与文件浏览/下拉配置控件。
- **GitHub Releases 版本更新检测**（`src-tauri/src/commands.rs`、`src/App.vue`、`src/views/SettingsView.vue`）：
  - 后端新增 `AppUpdateInfo`、`is_newer_version` / `parse_latest_release` 纯函数与异步命令 `check_app_update`（复用 `metadata::get_network_config` 与 `build_client`，10s 超时，403 限流返回可读原因），当前版本取 Tauri 运行时 `package_info`。
  - 前端 `App.vue` 在挂载后延迟 3s 静默检测，网络/超时错误静默忽略，仅发现新版本时展示顶部克制提示条（点击系统浏览器打开 Release 页，× 关闭本次不落盘）；「设置 → 关于」新增「更新检查」按钮与结果状态。

## 🛠️ 优化改进

- **详情页启动区双栏重构**（`src/views/GameDetailView.vue`、`src/styles.css`）：将详情页区域 3 重构为「左固定操作台（版本选择下拉 + 主操作按钮 + 轻量启动方式徽标）｜右迷你 Tab 面板（概览 / 启动配置，未配置或启动项失效时显示红点提示）」，让启动操作与语言、启动项、启动方式配置分区更清晰。

## 🐛 Bug 修复

- **扫描期补齐 SSD 锚点目录骨架**（`src-tauri/src/anchor.rs`）：`ensure_anchor` 固定补齐 `SakuAlter/BG` 与 `UD` 空目录骨架（已存在则原样保留，不触碰内容），解决纯 SSD 仓库不经搬运流程导致目录骨架缺失的问题。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v13 平滑迁移至 v15（`repositories` 补 `storage_type` 默认 `'hdd'`；`game_versions` 补 `launch_mode` / `launcher_ids_json` / `steam_appid`），**不清空既有数据**，可幂等执行；建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **升级方式**：关闭旧版本后直接替换可执行文件（`SakuGame.exe`）或重新运行安装包覆盖安装即可。

## ⚠️ 已知问题

- **不做缓存池满的自动淘汰**：池满时直接拒绝搬运，需手动移出缓存。
- **存档变更不随进程退出自动触发**：存档变更仍仅在点击「移出缓存」时检测一次；暂未单独记录「上次游玩时间」。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占搬运、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机环境与路径配置**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时需本机已安装可用的 Python 3（或手动指定解释器路径），使用启动器插件时需在插件设置中填写对应外部工具路径。
- **版本判定与手动版本边界**：扫描期版本目录直属只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在 HDD 搬运解压前及 SSD 仓库状态下均不可直接启动或指定启动项。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。绿色版双击 `SakuGame.exe` 即可运行，或通过 `msi` / `nsis` 安装包安装。
- **数据与插件目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔配图缓存位于 `SakuMeta/`；扩展插件位于程序同级 `SakuPlugin/`（首次启动自动创建）；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 可额外生成安装包）。
