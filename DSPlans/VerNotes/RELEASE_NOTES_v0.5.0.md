# SakuGame v0.5.0

> 自 v0.4.0（2026-12-08）以来共 28 个提交。本版主题是**导航栏与全库统一数据源重做、主页搜索 / 四维筛选 / 两段式排序、收藏架书架墙与多选批量管理、版本游玩次数与时长统计，以及路径直达与搬运/Steam 体验优化**。数据结构变化：schema v8 → v12，**平滑迁移**（`game_versions` 新增 `play_count` / `play_duration_secs` / `anchor_created_at` 列，新增 `collections` / `collection_games` 表及 `pinned` / `cover_path` 列，启动时自动补齐，不清空既有数据），升级仅需替换产物。

## ✨ 新增功能

- **侧栏重做与全库统一数据源**（`src/App.vue`、`src/components/Sidebar.vue`、`src-tauri/src/commands.rs`）：
  - 重做左侧导航栏（仓库 / 工具 / 系统分组、全部 / 缓存 / 仓库 N 范围入口与计数徽章、超 2 个仓库自动折叠展开）。
  - 扩展 `list_games` 档案行搜索筛选与缓存状态字段，前端统一以全库 `games` 作为单一数据源，在不同范围间切换可即时过滤。
- **主页三层搜索、四维筛选与两段式排序**（`src/views/HomeView.vue`、`src/components/HomeSearchBar.vue`、`src/components/HomeFilterPanel.vue`、`src/components/HomeSortControl.vue`、`src/homeFilterState.ts`、`src/homeSortState.ts`）：
  - 搜索栏支持跨字段 AND 匹配、10 条 `localStorage` 搜索历史下拉（空格增量拼接、单条删除、清空、Esc/外部点击收起）与独立清空。
  - 筛选浮层面板支持作品类型 / 年份 / 年龄分级 / 标签四维过滤（标签仅列库内出现项，支持 `+` AND 与 `-` NOT ANY），并支持收起态生效条件摘要条。
  - 顶栏新增两段式排序胶囊（支持编号 / 标题名 / 档案时间 / 发售日，顺序/逆序切换，缺失值永远沉底，状态持久化至 `localStorage`）与轻量化数量胶囊；后端同步补齐 `anchor_created_at`（schema v10）与发售日排序键。
- **收藏架（书架墙）与主页多选批量操作**（`src-tauri/src/db.rs`、`src-tauri/src/commands.rs`、`src/views/CollectionWallView.vue`、`src/collectionSortState.ts`、`src/homeSelectionState.ts`、`src/components/EditArchiveDialog.vue`）：
  - 数据库升级至 schema v11–v12：新增 `collections` 与 `collection_games` 表支持多对多归属，并支持 `pinned`（置顶）与 `cover_path`（自定义封面），提供 8 个收藏架 IPC 命令。
  - 新增书架墙主视图，支持收藏架搜索、排序、置顶、自定义封面、重命名、删除与手动排序；侧栏同步接入收藏架分组。
  - 主页新增多选模式与底部批量操作条（批量加入/移出收藏夹）；「编辑档案」弹窗接入所属收藏夹勾选。
- **版本游玩次数与时长统计**（`src-tauri/src/play_monitor.rs`、`src-tauri/src/db.rs`、`src/views/GameDetailView.vue`、`src/components/EditArchiveDialog.vue`）：
  - 数据库升级至 schema v9：`game_versions` 新增 `play_count` 与 `play_duration_secs` 字段。
  - 新增 `play_monitor` 进程监控引擎，仅在点击「启动游戏」后按版本缓存目录前缀匹配进程 `.exe` 完整路径判活（Windows `EnumProcesses` + `QueryFullProcessImageNameW`，无需管理员权限）；支持心跳累加（单次上限 10s 防休眠暴涨）、45s 启动超时、连续 3 次未扫到退场防抖、单次会话 >30s 计次、每 45s 增量落盘及应用退出 flush。
  - 详情页与「编辑档案」弹窗接入游玩次数/时长展示与手动编辑。
- **路径点击直达文件管理器**（`src-tauri/src/commands.rs`、`src/components/EditArchiveDialog.vue`、`src/views/SettingsView.vue`）：
  - 新增 `get_app_paths`、`open_in_explorer`、`open_repository_path`、`open_version_path` 命令。
  - 「编辑档案」版本状态相对路径/所在位置、设置页仓库可达路径及关于页三条数据目录（数据库、插件库、本地元数据）均支持点击直达系统文件管理器。

## 🛠️ 优化改进

- **搬运前枚举合并与异步化启动**（`src-tauri/src/transfer.rs`）：合并搬运前重复目录扫描为单次枚举并异步化启动，减少大体积目录搬运前的界面等待。
- **Steam 详情图文混排与配图放大**（`src-tauri/src/metadata.rs`、`src/views/GameDetailView.vue`）：优化 Steam 详情分段图文混排与配图尺寸展示，支持配图点击放大预览。
- **主页固定顶栏与独立滚动区**（`src/views/HomeView.vue`、`src/styles.css`）：将主页顶栏从 sticky 方案改造为固定头部 + 独立滚动区，提升筛选面板展开与长列表滚动体验。

## 🐛 Bug 修复

- **Steam 评分抓取修复**（`src-tauri/src/metadata.rs`）：修复 Steam 评分抓取失败问题，接入官方 `appreviews` 接口获取评测统计。
- **回写与变更后状态同步刷新**（`src-tauri/src/transfer.rs`、`src/App.vue`、`src/views/GameDetailView.vue`）：补全回写各阶段与调度启动、移出缓存完成的状态事件推送，并在详情页变更元数据或档案后同步刷新主页列表与缓存视图。
- **插件控制台黑窗与正则兼容**（`src-tauri/src/plugins.rs`、`src/components/MetadataDialog.vue`）：隐藏插件 Python 短进程控制台窗口，并兼容前端 `(?i)` 正则标志。
- **排序、筛选与书架墙 UI 修复**（`src/homeSortState.ts`、`src/components/HomeFilterPanel.vue`、`src/components/HomeSearchBar.vue`、`src/views/CollectionWallView.vue`）：修正编号与档案时间/发售日默认降序方向、书架墙顶栏排序下拉框撑满整行导致竖排的问题、筛选面板标签下拉与触发框同宽左对齐，以及搜索历史下拉交互与提交后自动收起逻辑。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v8 平滑迁移至 v12（`game_versions` 补列、`collections` 与 `collection_games` 建表），**不清空既有数据**，可幂等执行；建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **升级方式**：关闭旧版本后直接替换可执行文件（`SakuGame.exe`）或重新运行安装包覆盖安装即可。

## ⚠️ 已知问题

- **不做缓存池满的自动淘汰**：池满时直接拒绝搬运，需手动移出缓存。
- **存档变更不随进程退出自动触发**：虽已新增游玩统计进程监控，但存档变更仍仅在点击「移出缓存」时检测一次；暂未单独记录「上次游玩时间」。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占搬运、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机 Python 3**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时，需本机已安装可用的 Python 3（或手动指定解释器路径）。
- **版本判定与手动版本边界**：扫描期版本目录直属仍只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在搬运解压前禁用启动项指定。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。绿色版双击 `SakuGame.exe` 即可运行，或通过 `msi` / `nsis` 安装包安装。
- **数据与插件目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据缓存位于 `SakuMeta/`；扩展插件位于程序同级 `SakuPlugin/`（首次启动自动创建）；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 可额外生成安装包）。
