# SakuGame v0.10.0

> 自 v0.9.0（2026-12-15）以来共 30 个提交。本版是 `v1.0.0` 前的最后一个功能收官版本，主题为**游玩期外部存档自动监听与引擎指纹探测、工具栏全局便签、系统托盘与单实例、缓存池仅同步存档、更新日志升级与 Steam 日志精准抓取、主页右键菜单与用户评分、数据库一键备份、设置页与侧栏 UI 重构及「莹冰」雪花新图标**，同时将开源协议切换为 AGPL-3.0。数据结构变化：schema v17 → v22，**平滑迁移**，升级仅需替换产物或覆盖安装。

## ✨ 新增功能

- **游玩期外部存档自动监听与引擎指纹探测**（`src-tauri/src/save_watch.rs`、`src-tauri/src/plugins.rs`、`src-tauri/src/play_monitor.rs`、`src-tauri/src/commands.rs`、`src/components/SettingsIgnoreListSubpage.vue`、`src/views/GameDetailView.vue`）：
  - 新增 `save_watch.rs`：对未配置 `user_path` 的版本，在游戏启动后自动开启无提权 Win32 `ReadDirectoryChangesW` 异步监听，覆盖 6 个系统 Known Folders；内置顶层目录黑名单（支持 `*` 前缀通配）、多会话共享与自动回收，以及基于根目录特征和父子折叠的候选目录归约算法。
  - 新增 `capabilities.save_detectors` 引擎指纹探测插槽（5s 硬超时），游戏退出后在后台短线程与监听结果交叉验证并合并写入 `game_versions.detected_user_paths_json` / `save_watch_checked_at`（schema v22）。
  - 详情页「用户路径」旁新增自动探测抽屉（支持采纳、忽略、直达目录）；移出缓存、仅同步存档及智能淘汰前自动触发探测，存在疑似外部存档目录时弹出防呆确认。
  - 设置页新增独立二级页 `SettingsIgnoreListSubpage.vue` 管理黑名单与监听忽略名单，支持重置默认。
- **工具栏全局便签**（`src/views/NotesView.vue`、`src-tauri/src/db.rs`、`src-tauri/src/commands.rs`、`src-tauri/src/metadata.rs`）：
  - schema v18 新增 `global_notes` 表与置顶排序索引；侧栏「工具」分组新增「便签」入口与数量徽章。
  - 采用便利贴卡片墙布局，支持关键字搜索、「全部 / 仅置顶」筛选、快捷置顶、全文阅读弹窗、图片灯箱，以及复用「我的随笔」的 Markdown 子集渲染与未保存脏态确认；每条支持附带 1 张配图落盘至 `SakuMeta/Notes/` 并自动清理孤立图片。
- **系统托盘与单实例唤起**（`src-tauri/src/tray.rs`、`src-tauri/src/lib.rs`、`src-tauri/src/state.rs`、`src/views/SettingsView.vue`）：
  - 点击右上角关闭按钮默认隐藏至系统托盘后台常驻（「设置 → 常规」可切换为直接退出）；托盘菜单支持「显示主界面 / 打开便签 / 查看搬运队列 / 暂停或恢复全部搬运 / 实时状态 / 退出 SakuGame」，存在活跃或待确认搬运任务时自动唤起主窗口二次确认。
  - 接入 `tauri-plugin-single-instance` 单实例保护，托盘驻留期间再次启动直接唤起已有窗口。
- **缓存池仅同步存档与详情页启动区重构**（`src-tauri/src/transfer.rs`、`src-tauri/src/alter.rs`、`src/views/GameDetailView.vue`、`src/components/WritebackDialog.vue`）：
  - schema v19 为 `transfer_tasks` 新增 `keep_cache` 列，支持「仅同步存档」将缓存内游戏/用户路径变更回写至仓库而不移出缓存，并在回写完成后刷新基线。
  - 重构详情页区域 3 为双栏工作台（左侧固定操作台 + 启动方式徽标 / 右侧概览与启动配置迷你 Tab 含红点提示）。
- **更新日志升级与 Steam 日志精准抓取**（`src-tauri/src/metadata.rs`、`src/views/GameDetailView.vue`、`src/components/EditArchiveDialog.vue`）：
  - 升级档案更新日志展示与编辑体验；新增 Steam 新闻/更新日志精准抓取与 BBCode 解析支持。
- **主页右键菜单、用户评分、直达链接与在线图片导入**（`src/views/HomeView.vue`、`src/views/GameDetailView.vue`、`src/components/ImportImageUrlDialog.vue`、`src/components/GameCard.vue`）：
  - 主页卡片新增右键菜单（线性 SVG 图标）与快捷流转操作；主页顶栏新增仓库扫描按钮并支持全部仓库串行扫描。
  - schema v21 新增 `games.user_rating`，区分用户评分与社区评分展示，支持卡片右键快捷打分。
  - schema v20 新增 `game_metadata.source_url` 与 `games.custom_links_json`，详情页支持直达链接展示与编辑，并统一随笔配图目录；全项目图像导入统一接入 `ImportImageUrlDialog.vue` 在线图片下载。
- **数据库安全一键备份与仓库自定义名称**（`src-tauri/src/commands.rs`、`src/views/SettingsView.vue`、`src/components/RepositoryForm.vue`）：
  - 「设置 → 关于」新增数据库安全一键备份；重构仓库配置表单并支持自定义仓库名称。
- **新应用图标与开源协议切换**（`public/favicon.png`、`src-tauri/icons/`、`LICENSE`）：
  - 更新「莹冰」雪花主题应用图标与网页 favicon；项目开源协议切换为 AGPL-3.0。

## 🛠️ 优化改进

- **搬运校验失败原因细分**（`src-tauri/src/transfer.rs`、`src-tauri/src/hdd_writer.rs`、`src/views/TransferView.vue`）：schema v19 新增 `transfer_tasks.failed_details` 字段，细分校验失败原因并补齐结构化展示与日志落盘。
- **设置页与侧栏 UI 重构**（`src/views/SettingsView.vue`、`src/components/Sidebar.vue`、`src/styles.css`）：收敛「常规」设置页，优化侧栏布局与搬运状态胶囊，统一设置页控件与保存反馈。

## 🐛 Bug 修复

- **版本改名识别与缺失清理**（`src-tauri/src/store.rs`）：按锚点识别版本目录改名，自动清理无用户数据的缺失版本。
- **外部存档探测与同步边界修复**（`src-tauri/src/save_watch.rs`、`src-tauri/src/transfer.rs`）：修复版本探测目录查询列名与仓库路径拼接错误；修复移出缓存与智能清理前自动触发外部存档探测；同步存档存在疑似用户目录时弹出确认并支持直达目录。
- **Steam BBCode 解析修复**（`src-tauri/src/metadata.rs`）：修复 Steam 更新日志语言参数、带属性 `img`/`p` 标签、列表项嵌套 `p`/`[*]` 及换行标题解析问题。
- **构建资源触发修复**（`src-tauri/build.rs`）：图标变更时自动触发 `build.rs` 重新嵌入资源。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v17 平滑迁移至 v22，**不清空既有数据**，历史档案、元数据、收藏架、随笔、缓存与配置全部保留。
- **升级方式**：关闭旧版本后直接替换绿色版 `SakuGame.exe`，或运行新版 NSIS 安装包原地覆盖即可。

## ⚠️ 已知问题

- **游戏目录内原地存档变更不随进程退出自动触发**：独立外部用户目录（`user_path`）已支持游玩期自动监听与交叉验证；游戏目录内部（`BG`）的存档变更仍仅在移出缓存 / 仅同步存档 / 智能淘汰时检测一次。
- **不做无确认的池满静默淘汰**：缓存池满时弹窗给出智能淘汰建议并由用户确认，不会静默删除缓存。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机环境与路径配置**：主程序默认内置 Steam 数据源；接入外部 Python 插件需本机 Python 3，使用启动器插件需在设置中配置对应工具路径。
- **版本判定与手动版本边界**：扫描期版本目录直属只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本不可直接启动或指定启动项。
- **NSIS 安装路径限制**：`SakuMeta/`、`SakuPlugin/` 与 `SakuLog/` 位于 `SakuGame.exe` 同级目录，安装时请勿选入 `C:\Program Files\` 等受系统权限保护的目录。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。推荐运行 `SakuGame_0.10.0_x64-setup.exe` 安装向导（默认装至 `%LOCALAPPDATA%\SakuGame`），也可直接使用绿色版 `SakuGame.exe`。
- **数据、插件与日志目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔/便签配图位于 `SakuMeta/`；扩展插件位于 `SakuPlugin/`；运行日志位于 `SakuLog/`；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 同步生成 NSIS 安装包并收拢到 `release\`）。
