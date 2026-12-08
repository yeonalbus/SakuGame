# SakuGame

把 NAS 上的游戏仓库变成可浏览、可本地高速游玩的个人游戏库。

## 定位

桌面应用（**Tauri v2 + Rust 后端 + Vue 3 前端**）。核心场景：游戏仓库存放在 NAS（HDD）上，元数据浏览在本地进行，游玩时将选中版本搬运至本机 SSD 缓存池运行，退出移出时再将变更存档精确写回 NAS。

## 当前版本：v0.4.0

- **多定位仓库扫描建档**：配置多个仓库路径（支持 **盘符 / IP / 主机名** 三种定位方式，按可达性探测），自动识别标准型 / 紧凑型两层目录与压缩包，支持失效记录管理与黑名单
- **本地缓存池与精确回写**：搬运至本地 SSD 缓存池运行（支持队列、暂停/续传、L1 校验与锚点重定位）；游玩后移出缓存时自动检测游戏本体基线与用户存档目录变动，勾选后回写仓库 `SakuAlter`
- **在线元数据与扩展插槽（`SakuPlugin/`）**：内置 Steam 在线元数据检索、网络代理配置与字段级冲突对比覆写；支持通过 `SakuPlugin/` 插件（`plugin.json` + Python 3 CLI）按需扩展外部数据源与词表
- **统一语义词表与视频流式预览**：年龄分级、作品类型与标签收口为有限集单行下拉选择，支持无损分层保存；详情页与灯箱支持 `hls.js` PV 流式播放及三级视频缩略图兜底
- **三区详情页与全套档案编辑**：三区 Hero 布局与循环灯箱；「编辑档案」弹窗支持基础信息、封面与图集、详情与日志、版本与用户路径的可视化编辑
- **多类型与自定义启动项**：支持 `.exe` / `.bat` / `.cmd` 自动候选及任意扩展名（`.lnk` / `.html` / `.jar` / `.swf` 等）手动指定，按扩展名自动分派启动方式
- **无边框暗色界面**：自定义暗色标题栏与全局暗色滚动条

## 项目结构

```
├── YeonPlans/      产品规划（作者撰稿，AI 只读）
├── DSPlans/        工程文档与发布说明（VerNotes 随仓库同步）
├── src/            Vue 3 前端
├── src-tauri/      Rust 后端（Tauri v2）
├── shared/         公开语义词表与跨平台标签映射
├── build-release.bat  Windows 一键打包脚本
└── public/         静态资源
```

## 开发与打包

前置：Node 20+ / pnpm / Rust stable (MSVC) / WebView2 Runtime

```bash
pnpm install
pnpm tauri dev        # 开发模式
pnpm tauri build      # 全量构建（含安装包）
build-release.bat     # 一键构建绿色版 release\SakuGame.exe（可加 --bundle 生成安装包）
```

## 文档索引

| 文档 | 说明 |
| --- | --- |
| `CHANGELOG.md` | 跨版本变更历史 |
| `DSPlans/VerNotes/RELEASE_NOTES_v0.4.0.md` | v0.4.0 详实技术版发布说明 |
| `DSPlans/VerNotes/wiki.md` | 用户操作与排障手册 |
| `PROJECT_TREE.md` | 源码目录与功能定位索引 |
