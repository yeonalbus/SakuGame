# SakuGame v0.9.0

> 自 v0.8.0（2026-12-15）以来共 16 个提交。本版主题是**智能抽卡推荐与缓存池智能淘汰、浏览历史与库藏标签词云、主页紧凑双态筛选重构，以及面向公开测试的 `SakuLog/` 运行日志与崩溃落盘、关于页反馈入口与 NSIS 安装向导配置**。数据结构变化：schema v16 → v17，**平滑迁移**（`game_versions` 新增 `last_played_at`，新增 `algo_weights` / `eviction_events` / `recommend_feedback` 三张算法状态表与索引），升级仅需替换产物或覆盖安装。

## ✨ 新增功能

- **统一用户兴趣画像与智能抽卡推荐**（`src-tauri/src/db.rs`、`src-tauri/src/play_monitor.rs`、`src-tauri/src/recommend.rs`、`src-tauri/src/commands.rs`、`src-tauri/src/models.rs`、`src/views/RecommendView.vue`、`src/App.vue`、`src/components/Sidebar.vue`）：
  - 数据库升级至 schema v17：`game_versions` 新增 `last_played_at`（游玩监控心跳 tick 与退出 flush 时刷新），新增 `algo_weights` / `eviction_events` / `recommend_feedback` 三张算法状态表与索引。
  - 新增 `recommend.rs`：构建全库 TF-IDF（标签 / 社团 / 系列 / 作品类型）+ 隐式行为加权（游玩时长、次数、收藏、随笔）与时间衰减的用户兴趣画像，冷启动安全。
  - 实现即时 / 沉浸双模式抽卡推荐：贝叶斯评分先验、UCB 探索、MMR 多样性重排、7 天冷却、随机扰动与「换一批」避开上一批；注册 `draw_recommendations`、`count_recommend_pool`、`record_recommend_feedback`、`clear_recommend_cooldown` 命令，并新增默认 `#[ignore]` 的离线仿真基准 `tests/recommend_bench.rs`。
  - 前端替换侧栏「推荐」占位为 `RecommendView.vue`，由 `App.vue` 以 `v-show` 保活，从推荐页下钻详情后返回可保留筛选条件与本次抽卡结果。
- **缓存池智能淘汰推荐与入库/搬运衔接**（`src-tauri/src/recommend.rs`、`src-tauri/src/transfer.rs`、`src-tauri/src/commands.rs`、`src/components/EvictionRecommendDialog.vue`、`src/views/GameDetailView.vue`、`src/components/ArchiveToHddDialog.vue`）：
  - 基于 6 维保留特征与 64 MiB 粒度 0-1 背包最小价值损失求解生成推荐淘汰方案，支持 Pairwise 在线权重自学习、保护期分层降级、可解释理由胶囊及 14 天内回搬后悔信号闭环；新增 `get_eviction_plan`、`get_eviction_plan_for_bytes`、`submit_eviction_feedback`、`detect_cache_changes` 命令。
  - 新增 `EvictionRecommendDialog.vue` 并接入详情页搬运与「移入 HDD 仓库」入池分支：空间不足时展示缺口、推荐清理项与就地扩容入口；确认后按是否存在存档变动分流直接清理或 `WritebackDialog` 回写，完成后自动继续搬运。
- **浏览历史与库藏标签词云**（`src/views/HistoryView.vue`、`src/viewHistoryState.ts`、`src/views/WordCloudView.vue`、`src-tauri/src/plugins.rs`、`src/components/Sidebar.vue`）：
  - 新增「浏览历史」工具页，按今天 / 昨天 / 近 7 天 / 更早分组展示最近 100 条详情页访问记录，支持单条移除与清空。
  - 新增「库藏标签词云」工具页，采用拱面紧凑螺旋排版，支持内置 5 大组色系与插件词表 `GroupInfo.color` 分组配色、分层图例聚焦、来源与 Top N 过滤及点击直达主页筛选。
- **公开测试排障与分发支持**（`src-tauri/src/logger.rs`、`src-tauri/src/lib.rs`、`src-tauri/src/commands.rs`、`src-tauri/src/models.rs`、`src/main.ts`、`src/views/SettingsView.vue`、`src-tauri/tauri.conf.json`、`build-release.bat`）：
  - 新增 `logger.rs`：按天写入 `<exe 同级>/SakuLog/sakugame-YYYY-MM-DD.log`（保留 14 天、单文件软上限 10 MiB），安装 `std::panic::set_hook` 记录崩溃位置与线程信息，并在 `App.vue`/`main.ts` 注册前端未捕获异常转发（`log_frontend_error`）。
  - 「设置 → 关于」新增「SakuGame 运行日志路径」点击直达与「前往 GitHub Issues 提交反馈」入口。
  - `tauri.conf.json` 配置中文 `currentUser` 模式 NSIS 安装向导，`build-release.bat --bundle` 同步收拢绿色版 `SakuGame.exe` 与 NSIS 安装包至 `release/`。

## 🛠️ 优化改进

- **主页紧凑双态筛选重构**（`src/components/DualStateFilterDropdown.vue`、`src/components/HomeFilterPanel.vue`、`src/homeFilterState.ts`、`src/styles.css`）：抽离通用 `+ 包含 / - 排除` 双态多选下拉组件供主页与推荐页共用，主页筛选面板重构为紧凑一行并清理失效的 `.lang-filter-*` 样式。
- **推荐页侧栏与返回状态保持**（`src/components/Sidebar.vue`、`src/App.vue`）：移除侧栏「推荐」占位标记，打通推荐页与详情页之间的往返状态保持。

## 🐛 Bug 修复

- **推荐页多根节点重叠修复**（`src/views/RecommendView.vue`）：修复 `RecommendView.vue` 存在多个根节点导致 `v-show` 切换失效、与主页内容重叠显示的问题。

## 📖 升级说明

- **数据 / 配置变化**：数据库 schema 由 v16 平滑迁移至 v17（`game_versions` 补齐 `last_played_at` 列并创建三张算法状态表），**不清空既有数据**；历史记录的 `last_played_at` 留空，画像引擎自动回退 `updated_at → created_at`。建议升级前常规备份 `%APPDATA%\com.saku.sakugame\sakugame.db`。
- **升级方式**：关闭旧版本后直接替换绿色版 `SakuGame.exe`，或运行新版 NSIS 安装包原地覆盖即可。

## ⚠️ 已知问题

- **不做无确认的池满静默淘汰**：缓存池满时弹出智能淘汰建议并由用户确认（有存档变更仍走勾选回写），不会静默删除缓存。
- **存档变更不随进程退出自动触发**：存档变更仍仅在移出缓存时检测一次。
- **不支持多变更组**：单变更组，无历史版本备份。
- **边缘路径自动化测试覆盖有限**：崩溃恢复、回写抢占、紧凑型全流程等主要依赖实机验证。
- **外部插件依赖本机环境与路径配置**：主程序默认内置 Steam 数据源；通过 `SakuPlugin/` 接入外部 Python 插件时需本机已安装可用的 Python 3（或手动指定解释器路径），使用启动器插件时需在插件设置中填写对应外部工具路径。
- **版本判定与手动版本边界**：扫描期版本目录直属只认 `.exe` 或压缩包（纯 `.bat`/`.cmd` 目录需通过「手动新建版本」兜底）；手动新建的版本不参与缺失判定；压缩包型版本在 HDD 搬运解压前及 SSD 仓库状态下均不可直接启动或指定启动项。
- **NSIS 安装路径限制**：`SakuMeta/`、`SakuPlugin/` 与 `SakuLog/` 位于 `SakuGame.exe` 同级目录，安装时请勿手动选入 `C:\Program Files\` 等受系统权限保护的目录。

## 📖 使用说明

- **安装 / 运行**：Windows 10 / 11 x64，需 WebView2 Runtime。推荐运行 `SakuGame_0.9.0_x64-setup.exe` 安装向导（默认装至 `%LOCALAPPDATA%\SakuGame`），也可直接使用绿色版 `SakuGame.exe`。
- **数据、插件与日志目录**：数据库位于 `%APPDATA%\com.saku.sakugame\sakugame.db`；本地元数据与随笔配图位于 `SakuMeta/`；扩展插件位于 `SakuPlugin/`；运行日志位于 `SakuLog/`；均可在「设置 → 关于」点击直达。
- **打包构建**：项目根目录提供 `build-release.bat`（默认输出绿色版 `release\SakuGame.exe`，传 `--bundle` 同步生成 NSIS 安装包并收拢到 `release\`）。
