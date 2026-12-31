# SakuGame 项目结构（PROJECT_TREE）

> 维护者：AI（`DSPlans/` 体系）。目录结构或文件职责发生变化时同步更新本文件（发布流程 §5）。
> 最近更新：2026-12-31（v1.0.0 发布准备）

## 一、根目录

```
SakuGame/
├── AGENTS.md            # AI 编码助手的项目级协作约定
├── README.md            # 项目介绍（珱垣维护，AI 只读）
├── CHANGELOG.md         # 版本变更日志（AI 维护）
├── index.html           # Vite 入口 HTML
├── package.json         # 前端依赖与脚本（pnpm）
├── pnpm-lock.yaml       # 前端锁文件
├── vite.config.ts       # Vite 构建配置
├── tsconfig.json        # TypeScript 配置
├── tsconfig.node.json   # Node 侧 TypeScript 配置
├── LICENSE              # 许可证
├── public/              # 静态资源
├── shared/              # 共享词表与映射（catalog.json / tag_mappings.json）
├── SakuPlugin/          # 运行时扩展插件目录（exe 同级自动创建，不入库；插件含词表与数据源）
├── SakuMeta/            # 运行时元数据缓存目录（exe 同级，不入库）
├── SakuLog/             # 运行时日志与崩溃落盘目录（exe 同级自动创建，按天轮转，不入库）
├── build-release.bat    # Windows 一键打包脚本（输出 release\SakuGame.exe）
├── src/                 # Vue 3 前端源码
├── src-tauri/           # Rust 后端源码（Tauri v2）
├── YeonPlans/           # 珱垣手写区：规划、笔记、协作方案（AI 只读）
├── DSPlans/             # AI 文档区：技术规格、方案、诊断、发布文档
├── dist/                # 前端构建产物（不入库）
├── node_modules/        # 依赖目录（不入库）
├── .obsidian/           # 本地 Obsidian 配置（不入库）
└── .vscode/             # 编辑器配置（仅 extensions.json 入库）
```

`DSPlans/` 内部结构见 `DSPlans/readme.md`（Specs / plans / Problems / research / VerNotes / YeonBriefs / YeonPlans-dsedit）。

## 二、前端 `src/`

| 文件 | 职责 |
| --- | --- |
| `main.ts` | 应用入口：创建 Vue 应用并挂载 |
| `App.vue` | 根组件：无边框标题栏、视图切换（主页 / 搬运 / 收藏架书架墙 / 详情 / 设置 / v0.9.0 推荐页）、统一数据源（`repositories` + 全库 `games` + `collections` + `homeScope` 含本机 SSD 范围 + 侧栏计数，监听扫描完成、搬运结束与游玩状态刷新）、下钻来源高亮（含推荐页来源）与滚动记忆清理、v0.7.0 启动延迟 3s 静默更新检测与提示条 |
| `confirm.ts` | 全局二次确认弹窗服务 |
| `maskClose.ts` | 全局 `v-mask-close` 指令：校验 `pointerdown` 与 `click` 双端同靶，防止框选文本滑出遮罩时误关弹窗 |
| `textareaHeight.ts` | 全局 `v-textarea-height` 指令：按编辑框类型（`detail` / `notes` / `changelog` / `memo`）独立记忆并恢复纵向高度 |
| `writeback.ts` | 缓存回写与目录找回前置辅助逻辑（供详情页与主页共用） |
| `api.ts` | Tauri IPC 封装：仓库（含类型编辑与删除预览）、档案/版本删除预览、档案/版本与语言/启动配置、自定义语言词表与 Markdown 默认开关、可执行文件、黑名单、扫描、缓存池、搬运、v0.8.0 SSD → HDD 整游戏入库（预检 / 启动 / 重试失败文件）、v0.9.0 智能淘汰推荐（计划 / 反馈 / 变更预检）与抽卡推荐（抽卡 / 计数 / 反馈 / 清空冷却）、启动、在线元数据、我的随笔与配图导入、启动器插件列表、版本更新检测、失效记录、应用路径与文件管理器直达、收藏架 CRUD（8 个命令）+ 事件（`scan://*` / `transfer://*` / `cache://usage` / `play://state`） |
| `types.ts` | 与 Rust `models.rs` 对应的 TS 类型（snake_case 字段，与 serde 输出一致），含 `HomeScope`（含 `local`）、`StorageType`、`LaunchMode`、`LauncherInfo`、`AppUpdateInfo`、`ArchivePreflightResult`、`DeleteCachePreview`、`AppPathsInfo`、`CollectionRow`、`PlayStateEvent`、`TagItem`、版本语言与随笔字段，以及 v0.9.0 淘汰候选 / 推荐卡 / 筛选请求等类型 |
| `homeFilterState.ts` | 主页筛选状态：模块级持久的搜索草稿 / 已生效词 / 历史（localStorage 10 条）/ 六维筛选（作品类型 / 年份 / 标签 / 版本语言均支持 `+`/`-` 双态，含元数据状态与年龄）/ 面板展开；词表归一、跨字段 AND 搜索、`matchesScope` 统一范围口径与 `jumpTo*` 覆盖式直达函数 |
| `homeSortState.ts` | v0.5.0 主页排序状态与比较器引擎：编号 / 标题名 / 档案时间 / 发售日四维度、顺序/逆序切换、缺失值沉底、`localStorage` 持久化 |
| `homeSelectionState.ts` | v0.5.0 主页多选状态与批量操作辅助 |
| `collectionSortState.ts` | v0.5.0 收藏架书架墙排序状态与比较器 |
| `collectionPin.ts` | v0.6.0 置顶收藏夹共享判定逻辑（供 Sidebar 与 App 统一消费） |
| `scrollMemory.ts` | v0.6.0 滚动位置记忆：共享 `.main` 容器注册表与单槽下钻返回位置恢复 |
| `viewHistoryState.ts` | 详情页浏览历史状态（`localStorage` 持久化，去重置顶，上限 100 条） |
| `noteMarkdown.ts` | v0.6.0 随笔 Markdown 子集渲染引擎（先转义后解析，防 XSS） |
| `styles.css` | 全局样式（含无边框暗色标题栏、全局暗色滚动条、进度条、容量环、任务卡片、详情页三区 Hero、编辑档案与元数据/启动项弹窗、侧栏 / 搜索栏 / 筛选面板 / 排序胶囊 / 书架墙 / 随笔 Markdown 与语言多选样式；v0.9.0 新增智能淘汰弹窗与推荐页样式，并清理失效的 `.lang-filter-*` 残留样式） |
| `vite-env.d.ts` | Vite 类型声明 |
| `components/TitleBar.vue` | 无边框暗色自定义标题栏（拖动、最小化、最大化/还原、关闭） |
| `components/Sidebar.vue` | 左侧导航：仓库 / 收藏架 / 工具 / 系统分组、树形缩进、内联图标与计数徽章、超 2 个仓库折叠展开、全部 / 本机（0 项隐藏）/ 缓存 / 仓库N / 收藏架范围入口 |
| `components/HomeSearchBar.vue` | v0.5.0 主页搜索栏：搜索历史下拉（空格增量拼接、单条删除、清空、Esc / 外部点击收起）、Enter 或「搜索」提交、独立清空只清搜索 |
| `components/DualStateFilterDropdown.vue` | 通用 `+ 包含 / - 排除` 双态多选下拉组件（支持分组、计数、关键字搜索与对齐方向配置） |
| `components/HomeFilterPanel.vue` | 主页筛选栏：计数胶囊 + 筛选按钮角标、紧凑一行展开面板（4 项双态下拉 + 平铺年龄 / 元数据状态）、草稿同步确认与重置（无收起态摘要条） |
| `components/HomeSortControl.vue` | v0.5.0 主页两段式排序胶囊：维度选择 + 顺序/逆序切换 |
| `components/GameCard.vue` | 游戏卡片：封面、编号角标、多版本角标、右下角互斥角标（本机 / 缓存）、长标题自适应缩字号、多选勾选态、快捷下载元数据按钮 |
| `components/LanguageMultiSelect.vue` | v0.6.0 版本语言多选下拉组件：触发框单行溢出 `+N` 收拢、默认 6 项 + 自定义项（含删除确认）+ 底部新增输入 |
| `components/LaunchConfigDialog.vue` | v0.6.0 启动项配置小弹窗：弹窗内纯暂存（切换选中 / 深层扫描 / 手动指定 / 复活失效项），保存才落库 |
| `components/MarkdownSubsetCard.vue` | v0.6.0 随笔 Markdown 格式子集展示与点击速查弹层 |
| `components/ImportImageUrlDialog.vue` | 通用「导入在线图片」弹窗：单图 URL 校验、提交下载与错误展示，供全项目图像导入复用 |
| `components/RepositoryForm.vue` | 仓库添加/编辑表单组件（名称、定位项、存储类型 HDD/SSD 校验与配置） |
| `components/SettingsIgnoreListSubpage.vue` | 设置二级页：黑名单与游玩期目录监听忽略名单管理（支持重置默认） |
| `components/ArchiveToHddDialog.vue` | v0.8.0 SSD → HDD 整游戏入库配置弹窗：目标 HDD 仓库选择、预检容量/冲突/紧凑型升格提示、源目录处理方式（删除或单版本移入缓存池）；v0.9.0 缓存池容量不足时提供「智能清理腾出空间」入口并在清理后刷新预检 |
| `components/EditArchiveDialog.vue` | 「编辑档案」弹窗：基础信息、所属收藏夹勾选、封面与图集、档案正文（详情介绍 / 我的随笔子页签，独立脏标记与保存，支持 Markdown 三态预览）、版本与语言/启动项管理（SSD 隐藏用户路径与变更组/基线）、v0.7.0 第 5 页签「插件配置」（原生直启 / 内置 Steam / 启动器组合与实时执行链路预览），带脏标记与放弃确认 |
| `components/MetadataDialog.vue` | v0.3.0 在线元数据弹窗：按编号/关键词检索、字段级冲突对比与覆写 |
| `components/MissingGamesDialog.vue` | v0.3.0 仓库失效记录管理弹窗：查看缺失档案与「已找回」划线标记 |
| `components/ConfirmDialog.vue` | 全局二次确认弹窗组件 |
| `components/WritebackDialog.vue` | v2.1 变更组勾选弹窗：按「游戏本体 / 用户路径」分组的树形勾选、`required` 文件锁定、删除项展示、确认回写 / 中止 |
| `components/EvictionRecommendDialog.vue` | v0.9.0 缓存不足智能淘汰推荐弹窗：缺口进度、左右双栏保护期 / 保护期外候选、0-1 背包预选与手动调整、就地扩容、确认后上报反馈并逐项清理（无变动 `remove_cache`，有变动走 `WritebackDialog` 回写并等待完成） |
| `views/HomeView.vue` | 主页卡片墙：消费 App 传入的全库档案，固定顶栏 + 独立滚动区，三层管线（六维首级筛选 → 次级范围 → 搜索词）+ 排序后渲染；支持多选批量、卡片快捷下载元数据与返回滚动记忆恢复 |
| `views/CollectionWallView.vue` | 收藏架书架墙主视图：收藏架搜索、排序、置顶、自定义封面、重命名、删除、手动排序与返回滚动记忆恢复 |
| `views/GameDetailView.vue` | 详情页：三区 Hero 布局、区域 3 双栏启动区（左固定操作台 + 轻量启动方式徽标 / 右概览与启动配置迷你 Tab 含红点提示）、SSD 状态机适配、v0.8.0「移入 HDD 仓库」入口与启动互斥、v0.9.0 搬运配额不足时唤起智能淘汰弹窗并自动继续搬运、删除预览联动缓存清理预警、循环灯箱、版本切换即时持久化、元数据点击直达、「我的随笔」Tab、入口弹窗、单档案重扫 |
| `views/TransferView.vue` | 搬运页：按状态分组、方向徽章（搬运 / 回写 / v0.8.0 入库）、四步流水线、全局并发池条、进度 / 速率 / ETA、校验失败文件单文件重试与放弃清理、批量操作与返回滚动记忆恢复 |
| `views/SettingsView.vue` | 设置页：缓存池（双向路径重叠校验）、仓库管理（HDD/SSD 类型选择、编辑仓库与删除预览）、网络代理、扩展插槽（含「启动器 ×N」徽章与 `file`/`select` 控件）、随笔 Markdown 默认开关与格式子集速查、扫描控制、扫描告警明细、黑名单、关于（含 GitHub Releases 手动更新检查） |
| `views/RecommendView.vue` | v0.9.0 智能抽卡推荐页：顶部一体控制台（候选池计数 / 脏态提示 / 重置筛选 / 六维筛选 / 即时·沉浸模式 / 抽 1·3·5 / 抽卡按钮）、结果卡片网格（存储角标、评分、标签、理由胶囊、直接启动 / 搬运并游玩 / 详情 / 暂不感兴趣）、清空冷却；由 App 以 `v-show` 保活以保留筛选与抽卡结果 |
| `views/HistoryView.vue` | 浏览历史页：按今天 / 昨天 / 近 7 天 / 更早分组展示最近 100 条详情页浏览记录，支持单条移除与清空 |
| `views/WordCloudView.vue` | 库藏标签词云页：拱面紧凑螺旋词云（内置 5 大组色系 + 插件 `color` 透传兜底 `#6ca4ff`）、来源与 Top N 过滤、图例聚焦与点击直达主页筛选 |
| `views/NotesView.vue` | 全局便签页（工具栏最下方「便签」）：便利贴卡片墙、置顶排序、搜索与仅置顶筛选、复用「我的随笔」Markdown 子集与默认开关、单张配图落盘 `SakuMeta/Notes/`、全文阅读与灯箱 |
| `assets/vue.svg` | Vite 模板图标（可清理） |

## 三、后端 `src-tauri/`

| 路径 | 职责 |
| --- | --- |
| `Cargo.toml` / `Cargo.lock` | Rust 依赖与锁文件 |
| `build.rs` | 构建脚本（tauri-build） |
| `tauri.conf.json` | Tauri 应用配置：窗口、构建命令、打包图标 |
| `capabilities/default.json` | 主窗口权限清单（core / opener / dialog） |
| `icons/` | 应用图标（打包用） |
| `src/main.rs` | 程序入口 |
| `src/lib.rs` | 模块声明 + Tauri Builder 装配、命令注册 |
| `src/commands.rs` | Tauri 命令层：仓库 CRUD（含类型切换拦截、路径重叠校验与删除预览）、档案/版本删除预览与联动缓存清理、档案 / 版本读写（含语言、随笔与启动配置）、自定义语言词表与 Markdown 默认开关、可执行文件配置、黑名单、扫描控制、缓存池配置、预检、搬运控制、v0.8.0 SSD → HDD 整游戏入库（`preflight_archive_game` / `start_archive_game` / `retry_archive_failed_files`）、v0.9.0 智能淘汰推荐（`get_eviction_plan` / `get_eviction_plan_for_bytes` / `submit_eviction_feedback` / `detect_cache_changes`）与抽卡推荐（`draw_recommendations` / `count_recommend_pool` / `record_recommend_feedback` / `clear_recommend_cooldown`）、从缓存池移除、启动（HDD 缓存 / SSD 原地 / Steam 协议 / 启动器插件链，与入库双向互斥）、版本运行时状态、在线元数据与手动编辑/图片导入、启动器列表查询、GitHub Releases 更新检查（`check_app_update`）、失效档案管理、应用路径与文件管理器直达、收藏架 CRUD（8 个命令）与游玩次数/时长编辑 |
| `src/play_monitor.rs` | v0.5.0 游玩统计引擎（v0.7.0 扩展会话级超时）：启动后按版本目录前缀监控进程（`EnumProcesses` + `QueryFullProcessImageNameW`）、防休眠心跳、退场防抖、>30s 计次、45s 增量落盘与退出 flush、`start_with_timeout`（下限 10s）；v0.9.0 在 `add_play_stats` 同步刷新 `last_played_at`（手动编辑统计不刷新）；联动 `save_watch` 在未配置 `user_path` 时自动启停用户目录监听 |
| `src/save_watch.rs` | 游玩期用户目录变更监听：无提权 Win32 `ReadDirectoryChangesW` 异步监听 6 个 Known Folder、顶层目录黑名单（含 `*` 前缀通配）、多会话共享与自动回收、按根目录特征与父子折叠归约候选目录、纯日志标记、游戏退出后台短线程交叉验证合并（路线一 + `save_detectors` 引擎指纹） |
| `src/metadata.rs` | v0.3.0 元数据模块：Steam 商店页检索/详情、插件数据源分发、代理客户端、媒体本地化与冲突比对管线 |
| `src/catalog.rs` | v0.4.0 词表引擎：静态 `core` 公开词表（分级 / 作品类型 / 语义标签）+ `RwLock` 运行时激活词表与跨平台标签映射 |
| `src/plugins.rs` | v0.4.0 扩展插槽引擎（v0.7.0 扩展启动器）：`SakuPlugin/` 扫描与 `plugin.json` 清单解析、插件词表/映射按启用状态并入激活词表、Python 短进程 JSON CLI、插件配置（含 `file`/`select` 控件）与数据源注册、`capabilities.launchers` 分层启动链求值（`resolve_launcher_chain`）、`capabilities.save_detectors` 引擎指纹探测执行（5s 硬超时） |
| `src/scanner.rs` | 扫描器：两层枚举（游戏标识层 → 版本标识层）、版本大小递归统计（含子目录）、压缩白名单与分卷聚合、排除名单、根级目录排除、可见性告警 |
| `src/store.rs` | 两层结构幂等落库：游戏 + 版本 + 可执行文件，重扫保护矩阵，黑名单跳过 |
| `src/db.rs` | SQLite 持久化层（WAL、外键、schema v22：含基础与算法状态表、`global_notes`、传输明细与仅同步标记、直达链接、用户评分及存档探测候选字段） |
| `src/cache.rs` | 缓存池：配置读写与校验（`paths_overlap` 双向重叠校验、有缓存时锁路径）、槽位号分配（最小可用号）、容量记账（已用 / 预留 / 安全线）、预检（拒绝 SSD 仓库）、池内路径约定（`R{槽位}`）、对账（`missing` 标记）、从缓存池移除与联动清理 |
| `src/hdd_writer.rs` | v0.8.0 HDD 串行写入与校验引擎：staging 写入、全量 Blake3 回读校验、进度与失败文件清单产出 |
| `src/transfer.rs` | 搬运机：任务创建与预留（兜底拒绝 SSD 仓库）、调度线程（全局 32 通道 + 按文件数定档 4/8/16/32，v2.1 回写优先 + v0.8.0 入库调度 + 可抢占搬运）、staging 复制与进度、L1 校验、原子 rename、注入与基线阶段、暂停 / 恢复 / 取消、失败重试、崩溃恢复、回写与整游戏入库执行器（紧凑型升格、`SakuMeta` 迁移、删源或单版本入池）；v0.9.0 入队成功后触发 14 天内回搬后悔信号 |
| `src/anchor.rs` | v2.1 锚点：`.SakuAnchor.json` 读写与原子写、锚点校验 / 重建、固定补齐 `SakuAlter/BG` 与 `UD` 空目录骨架、扫描后整仓同步、版本层根定位（`last_known_path` → 全库锚点兜底 → 仓库定位项） |
| `src/alter.rs` | v2.1 变更组：注入（BG/UD 覆盖 + 指纹）、mtime 基线、检测（hash 严格 + mtime 宽松取并集）、`.waiting` 回写包（提取 / 清理 / 回写 / 崩溃恢复）、摘要 |
| `src/models.rs` | 数据模型：两层结构 DTO（`GameRow` / `GameVersionRow` / `ExecutableRow` / `BlocklistRow`）+ 扫描器内部结构 + v2 缓存池 / 搬运 DTO + v2.1 锚点 / 变更组 / 回写 DTO + v0.8.0 入库 DTO + v0.9.0 智能淘汰 / 抽卡推荐 DTO |
| `src/recommend.rs` | v0.9.0 算法引擎：全库 TF-IDF + 时间衰减用户兴趣画像；缓存淘汰推荐（6 维特征、0-1 背包最小价值损失、保护期分层、理由胶囊、Pairwise 在线权重、回搬后悔信号）；多场景抽卡推荐（即时/沉浸打分、贝叶斯评分先验、UCB、MMR、7 天冷却、随机扰动、候选池计数） |
| `src/locator.rs` | 仓库定位：盘符 → IP → 主机名可达性探测 |
| `src/logger.rs` | v0.9.0 运行日志与崩溃落盘：`<exe 同级>/SakuLog/sakugame-YYYY-MM-DD.log`（14 天保留、10 MiB 软上限、panic hook 与前端异常转发） |
| `src/state.rs` | 全局状态：数据库句柄、扫描槽、搬运机引擎、退出放行标记 |
| `src/tray.rs` | v1.0.0 系统托盘：托盘图标与右键菜单（显示主界面 / 打开便签 / 查看搬运队列 / 暂停或恢复全部搬运 / 实时状态 / 退出保护）、单实例窗口唤起 |
| `src/error.rs` | 统一错误类型 `AppError`（含 v2 缓存池 / 搬运 / 启动、v2.1 回写 / 用户路径 / 锚点变体，Tauri 命令统一返回 `Result<T, AppError>`） |
| `tests/real_repo_scan.rs` | 真实仓库扫描验收测试（默认 `#[ignore]`，手动触发） |
| `tests/recommend_bench.rs` | v0.9.0 毕设离线仿真基准（默认 `#[ignore]`，手动触发；对比 FIFO / LRU / LFU / 静态贪心与本系统完整方案及消融，CSV 导出到系统临时目录） |
| `gen/schemas/` | Tauri 生成的权限 schema（不入库） |
| `target/` | Cargo 构建产物（不入库） |

## 四、功能定位索引

| 功能 | 前端 | 后端 |
| --- | --- | --- |
| 仓库配置（定位 / 名称 / 共享名 / 存储类型 HDD·SSD） | `SettingsView.vue` | `commands.rs`、`locator.rs`、`cache.rs`（`paths_overlap`） |
| 扫描建档（开始 / 暂停 / 恢复 / 取消） | `SettingsView.vue` | `scanner.rs`、`store.rs`、`commands.rs` |
| 单档案重扫 | `GameDetailView.vue` | `commands.rs`（`scan_single_game`）、`scanner.rs`（`scan_one_game`） |
| 扫描可见性告警 | `SettingsView.vue` | `scanner.rs`（`ScanWarnings`）、`commands.rs`（`ScanSummary`） |
| 卡片墙 | `HomeView.vue`、`GameCard.vue` | `commands.rs`（`list_games`，1 游戏 1 行） |
| 主页范围、搜索筛选与排序 | `App.vue`、`Sidebar.vue`、`HomeView.vue`、`HomeSearchBar.vue`、`HomeFilterPanel.vue`、`HomeSortControl.vue`、`homeFilterState.ts`、`homeSortState.ts`、`scrollMemory.ts` | `commands.rs`（`list_games` 扩展缓存状态、排序键、元数据状态、版本语言聚合与搜索字段）、`catalog`（`shared/catalog/catalog.json`） |
| 收藏架书架墙与多选批量（v0.5.0） | `CollectionWallView.vue`、`Sidebar.vue`、`HomeView.vue`、`EditArchiveDialog.vue`、`collectionSortState.ts`、`homeSelectionState.ts` | `commands.rs`（8 个收藏架命令）、`db.rs`（`collections` / `collection_games`） |
| 游玩次数与时长统计（v0.5.0） | `GameDetailView.vue`、`EditArchiveDialog.vue`、`App.vue` | `play_monitor.rs`、`commands.rs`（`launch_game` / `update_version_play_stats`）、事件 `play://state` |
| 路径点击直达（v0.5.0） | `EditArchiveDialog.vue`、`SettingsView.vue` | `commands.rs`（`get_app_paths` / `open_in_explorer` / `open_repository_path` / `open_version_path`）、`tauri-plugin-opener` |
| 档案编辑与我的随笔（v0.6.0） | `GameDetailView.vue`、`EditArchiveDialog.vue`、`ImportImageUrlDialog.vue`、`noteMarkdown.ts`、`MarkdownSubsetCard.vue` | `commands.rs`（`get_game` / `update_game_metadata` / `import_game_meta_image` / `import_game_meta_image_from_url` / `update_game_user_notes` / `import_user_note_image` / `import_user_note_image_from_url`）、`metadata.rs` |
| 在线元数据、快捷下载与代理 | `GameDetailView.vue`、`MetadataDialog.vue`、`GameCard.vue`、`SettingsView.vue` | `metadata.rs`、`commands.rs` |
| 扩展插槽（插件启停 / Python 环境 / 词表与数据源） | `SettingsView.vue`、`MetadataDialog.vue`、`EditArchiveDialog.vue` | `plugins.rs`、`catalog.rs`、`commands.rs` |
| 版本语言、启动项配置与失效复活（v0.6.0） | `EditArchiveDialog.vue`、`LaunchConfigDialog.vue`、`LanguageMultiSelect.vue` | `commands.rs`、`store.rs`、`db.rs`（自定义语言词表） |
| 失效档案管理 | `SettingsView.vue`、`MissingGamesDialog.vue` | `commands.rs`、`db.rs`（`games.missing_resolved`） |
| 档案 / 版本删除（预览 + 联动清理）与黑名单 | `GameDetailView.vue`、`SettingsView.vue` | `commands.rs`（`get_game_delete_preview` / `get_version_delete_preview`）、`cache.rs`、`db.rs`（`blocklist` 表） |
| 缓存池配置（路径 / 容量 / 单位 / 容量图） | `SettingsView.vue` | `commands.rs`（`get_cache_config` / `set_cache_config`）、`cache.rs` |
| 容量预检与记账 | `GameDetailView.vue` | `commands.rs`（`preflight_transfer` / `get_cache_usage`）、`cache.rs` |
| 搬运（排队 / 暂停 / 恢复 / 取消 / 重试） | `GameDetailView.vue`、`TransferView.vue` | `transfer.rs`、`commands.rs`、事件 `transfer://progress` / `transfer://state` |
| SSD → HDD 整游戏入库（v0.8.0） | `ArchiveToHddDialog.vue`、`GameDetailView.vue`、`TransferView.vue` | `commands.rs`（`preflight_archive_game` / `start_archive_game` / `retry_archive_failed_files`）、`hdd_writer.rs`、`transfer.rs` |
| 移出缓存（检测 + 勾选回写） | `GameDetailView.vue`、`TransferView.vue`、`WritebackDialog.vue` | `commands.rs`（`start_writeback` / `get_writeback_plan` / `confirm_writeback` / `abort_writeback`）、`alter.rs`、`transfer.rs` |
| 缓存不足智能淘汰推荐（v0.9.0） | `EvictionRecommendDialog.vue`、`GameDetailView.vue`、`ArchiveToHddDialog.vue` | `recommend.rs`、`commands.rs`（`get_eviction_plan` / `get_eviction_plan_for_bytes` / `submit_eviction_feedback` / `detect_cache_changes`）、`transfer.rs`（回搬后悔信号） |
| 智能抽卡推荐页（v0.9.0） | `RecommendView.vue`、`App.vue`、`Sidebar.vue`、`DualStateFilterDropdown.vue` | `commands.rs`（`draw_recommendations` / `count_recommend_pool` / `record_recommend_feedback` / `clear_recommend_cooldown`）、`recommend.rs` |
| 浏览历史 | `HistoryView.vue`、`viewHistoryState.ts`、`App.vue`、`Sidebar.vue` | — |
| 库藏标签词云 | `WordCloudView.vue`、`App.vue`、`Sidebar.vue`、`homeFilterState.ts` | `plugins.rs`（`GroupInfo.color` 透传） |
| 全局便签 | `NotesView.vue`、`ImportImageUrlDialog.vue`、`App.vue`、`Sidebar.vue`、`noteMarkdown.ts`、`MarkdownSubsetCard.vue` | `commands.rs`（`list_global_notes` / `create_global_note` / `update_global_note` / `toggle_global_note_pin` / `delete_global_note` / `import_global_note_image` / `import_global_note_image_from_url`）、`metadata.rs`（`SakuMeta/Notes/`）、`db.rs`（`global_notes`） |
| 系统托盘与单实例唤起 | `App.vue`、`SettingsView.vue`、`api.ts` | `tray.rs`、`lib.rs`（`tauri-plugin-single-instance` + `CloseRequested` 拦截）、`commands.rs`（`get_close_to_tray` / `set_close_to_tray` / `confirm_exit_app`）、`transfer.rs`（状态同步） |
| 用户兴趣画像与在线权重（v0.9.0） | — | `recommend.rs`、`db.rs`（`algo_weights` / `eviction_events` / `recommend_feedback`）、`play_monitor.rs`（`last_played_at`） |
| 变更组注入与 mtime 基线 | —（搬运阶段自动） | `alter.rs`、`transfer.rs`、事件 `transfer://state` |
| 用户路径配置 | `GameDetailView.vue`、`EditArchiveDialog.vue`、`WritebackDialog.vue`、`SettingsView.vue` | `commands.rs`（`set_version_user_path` / `get_version_detected_user_paths` / `get_save_watch_blacklist` / `set_save_watch_blacklist` / `reset_save_watch_blacklist` / `ignore_save_watch_top_dir`）、`anchor.rs`、`save_watch.rs` |
| 锚点与移动后重定位 | —（搬运时自动） | `anchor.rs`、`commands.rs`（`preflight_transfer` / `start_transfer`） |
| 启动游戏（HDD 缓存 / SSD 原地 / Steam / 插件链） | `GameDetailView.vue`、`EditArchiveDialog.vue` | `commands.rs`（`launch_game` / `set_version_launch_config`）、`plugins.rs`（`resolve_launcher_chain`）、`play_monitor.rs` |
| GitHub Releases 版本更新检测（v0.7.0） | `App.vue`、`SettingsView.vue` | `commands.rs`（`check_app_update`）、`metadata.rs` |
| 无边框自定义标题栏 | `App.vue`、`TitleBar.vue` | `tauri.conf.json`（`decorations: false`） |
| 仓库删除（连带清理池内文件） | `SettingsView.vue` | `commands.rs`（`get_repository_delete_preview` / `delete_repository`）、`cache.rs` |
| 应用配置（窗口 / 权限 / 图标 / 打包） | — | `tauri.conf.json`、`capabilities/`、`icons/` |

## 五、数据流概览

设置页添加仓库 → 可达性探测（`locator.rs`）→ 开始扫描（`scanner.rs` 两层枚举产出「游戏 + 版本」）→ 幂等落库（`store.rs` → SQLite：`games` / `game_versions` / `game_version_executables` / `game_version_files`，黑名单条目跳过）→ 事件 `scan://progress` / `scan://finished`（含告警明细）→ 主页卡片墙刷新（1 游戏 1 卡）；详情页的「档案重扫」走同一扫描槽，只刷新单个档案。

设置页配置缓存池 → 详情页点「搬运」→ `preflight_transfer`（池配置 / 配额 / 安全线 / 压缩包 / 已缓存）→ `start_transfer` 递归求和 + 预留 + 入队 → 调度线程按 32 通道与文件数档位调入 → 工作线程池写入 `.staging/<task_id>/` → L1 校验 → 原子 rename 到 `池根/R{槽位号}/游戏标识层[/版本标识层 | /SakuCompact]` → 写 `cache_entries` → 事件 `transfer://progress`（200ms 节流）/ `transfer://state` → 详情页与搬运页同步；「启动」从池内路径拉起，全程不探测仓库；「从缓存池移除」删副本并归还容量。

v0.9.0 推荐链路：`play_monitor.rs` 落库最近游玩时间后，`recommend.rs` 基于全库标签 / 社团 / 系列 / 作品类型与隐式行为构建兴趣画像；推荐页调用 `draw_recommendations`（贝叶斯先验 + UCB + 噪声 → MMR 重排）并写 `recommend_feedback` 曝光；缓存池配额不足时 `get_eviction_plan` 产出全集候选与 0-1 背包预选，用户确认后 `submit_eviction_feedback` 更新 `eviction` 权重并逐项移出（有变更走回写），后续 14 天内回搬触发后悔信号微调权重。

## 六、数据模型（v1.0.0 / schema v18）

| 表 | 含义 |
| --- | --- |
| `repositories` | 仓库配置：名称、盘符 / IP / 主机名定位项、共享名、v0.7.0 `storage_type`（`hdd` / `ssd`） |
| `games` | 游戏档案（= 仓库根的直接子目录），含形态、名称、编号、封面、当前选中版本、`game_uuid` 锚点身份、`missing_resolved`、`user_notes_json` |
| `game_metadata` | v0.3.0 / v0.4.0 元数据表：在线/手动档案基础信息、制作人、标准标签 ID、平台原始标签（`raw_tags_json`）、详情段落、更新日志、样本图集、PV 视频与缩略图及来源标记 |
| `game_versions` | 版本（= 游戏目录的直接子目录；紧凑型为游戏目录自身），含目录原名、显示名、备注、来源（scan / manual）、状态、`version_uuid` / `last_known_path` / `anchor_hash` / `user_path`、`play_count` / `play_duration_secs` / `anchor_created_at`、`languages_json`、v0.7.0 `launch_mode` / `launcher_ids_json` / `steam_appid`、v0.9.0 `last_played_at` |
| `collections` / `collection_games` | v0.5.0 收藏架与多对多归属表（含 `pinned` 置顶与 `cover_path` 自定义封面） |
| `game_version_executables` | 版本内的候选 / 手填可执行文件，`is_selected` 为启动项，`invalid` 表示重扫后已找不到 |
| `game_version_files` | 版本内的压缩包文件（分卷按 `group_key` 聚合）；v2 不支持压缩包搬运，仅保留识别信息 |
| `blocklist` | 删除的档案与版本（`kind` = game / version），重扫时跳过 |
| `transfer_tasks` | 搬运 / 回写 / 入库任务（进行中与历史）：仓库编号快照、源 / 池内相对路径、总量、已写、档位、`direction`（`pull`/`writeback`/`archive`）、`stage`、状态、失败清单、v0.8.0 `target_repository_id`/`cleanup_mode`/`keep_version_id`/`warning_message` |
| `cache_entries` | 缓存记录（每版本一条）：池内相对路径、体积、文件数、`ok` / `missing`（对账标记） |
| `alter_files` | v2.1 变更组文件：`scope`（bg / ud）、相对路径、大小、blake3 指纹（回写后更新） |
| `mtime_baseline` | v2.1 mtime 基线：`scope`、相对路径、大小、mtime（毫秒），注入后整体覆盖写 |
| `writeback_packages` | v2.1 回写包：检测候选 / 确认清单（JSON）、阶段、与 `.waiting/<task_id>/` 对应 |
| `algo_weights` | v0.9.0 算法权重：`model_key`（`eviction` / `rec_instant` / `rec_immersive`）→ `weights_json` 与 `updated_at` |
| `eviction_events` | v0.9.0 淘汰与后悔追踪：版本 / 游戏、`action`（`recommended_accepted` / `user_unpicked` / `user_picked` / `re_cached`）、特征 JSON 快照与时间 |
| `recommend_feedback` | v0.9.0 抽卡曝光与反馈：游戏、`mode`、`action`（`shown` / `clicked` / `launched` / `dismissed`）、`cooldown_until` 与时间 |
| `global_notes` | v1.0.0 全局便签：标题、正文、`markdown` 开关、`pinned` 置顶标记、`image_path`（`SakuMeta/Notes/`）与创建/更新时间 |

## 七、维护提示

- 新增 / 删除目录、文件职责变化时更新本文件；发版时按 `DSPlans/VerNotes/RELEASE_PROCESS.md` §5 核对。
- `gen/schemas/` 由 `pnpm tauri dev` / `pnpm tauri build` 自动生成，不纳入版本控制。
