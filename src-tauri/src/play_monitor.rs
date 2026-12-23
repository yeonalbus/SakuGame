//! v0.5.0 v2：版本游玩次数与游玩时长统计（进程扫描 + 心跳计时）。
//!
//! 依据 `YeonPlans/版本规划/0.5.0/0.5.0设计规划_v2草案1.0.md`：
//! - 只在用户点了「启动游戏」之后才监控（不做常驻全库扫描）；
//! - 以「版本缓存目录前缀」匹配进程 `.exe` 完整路径判活（`PROCESS_QUERY_LIMITED_INFORMATION`，无需管理员）；
//! - 计时从**首次扫到进程**开始（不是点击按钮），心跳累加 `min(实际秒数, 10)` 防休眠暴涨；
//! - `starting` 超过 45s 未扫到 → 结束会话并回 idle（reason = timeout）；
//! - `playing` 连续 3 次扫不到才判定结束（退场防抖，空窗不计时）；
//! - 单次会话 > 30s 才 `play_count += 1`，时长一律累计（≤ 30s 只加时长）；
//! - 游玩中每 45s 增量落盘，应用退出时把剩余增量 flush 掉；
//! - 会话按 `version_id` 存 Map，多版本并发互不干扰。

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::params;

use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::models::PlayStateEvent;
use crate::save_watch::SaveWatchManager;

// ---------------------------------------------------------------------------
// 常量（阈值口径集中在此，便于单测直接引用）
// ---------------------------------------------------------------------------

/// 轮询间隔（草案要求 2~3 秒）
pub const TICK_SECS: u64 = 2;
/// `starting` 未扫到进程的最长等待（草案 30~60s 区间，取中值 45s）
pub const START_TIMEOUT_SECS: i64 = 45;
/// v0.7.0 v2：`starting` 超时下限（启动器插件声明的 `start_timeout_secs` 小于该值一律钳到 10s）
pub const MIN_START_TIMEOUT_SECS: i64 = 10;
/// 单次心跳最大累加秒数（防休眠 / 睡眠导致时长暴涨）
pub const HEARTBEAT_CAP_SECS: i64 = 10;
/// 退场防抖：连续扫不到的次数（每次 2~3s，合计约 6~9s）
pub const EXIT_CONFIRM_TICKS: u32 = 3;
/// 计次阈值：本次会话时长必须 **> 30s** 才算一次游玩
pub const COUNT_THRESHOLD_SECS: i64 = 30;
/// 游玩期间增量落盘间隔（草案 30~60 秒）
pub const FLUSH_INTERVAL_SECS: i64 = 45;

/// 事件名（前端 `onPlayState` 监听）
pub const EVENT_STATE: &str = "play://state";

pub const STATUS_IDLE: &str = "idle";
pub const STATUS_STARTING: &str = "starting";
pub const STATUS_PLAYING: &str = "playing";

/// `starting` 超时未扫到进程的结束原因（前端据此 toast「未检测到游戏进程」）
pub const REASON_TIMEOUT: &str = "timeout";

// ---------------------------------------------------------------------------
// 会话与纯状态机
// ---------------------------------------------------------------------------

/// 一次启动留下的计时会话
pub struct PlaySession {
    pub version_id: i64,
    /// 版本缓存目录（小写、反斜杠、带尾部 `\`），进程路径前缀匹配用
    pub root_prefix: String,
    /// `starting` / `playing`
    pub status: &'static str,
    /// 会话创建时刻（`starting` 超时判定基准）
    pub started: Instant,
    /// 上一次心跳时刻（delta 计算基准）
    pub last_tick: Instant,
    /// 上一次落盘时刻
    pub last_flush: Instant,
    /// 本次会话累计时长（秒）
    pub session_secs: i64,
    /// 已落库的时长（避免重复累加）
    pub persisted_secs: i64,
    /// 连续扫不到的次数（退场防抖用）
    pub miss_ticks: u32,
    /// 本次会话是否已计过次数
    pub counted: bool,
    /// v0.7.0 v2：本次会话的 `starting` 超时秒数（启动器插件可覆盖默认 45s；下限 10s）
    pub start_timeout_secs: i64,
}

impl PlaySession {
    /// 新建会话：`starting` 态，尚未开始计时
    ///
    /// `start_timeout_secs` 为本次会话的 `starting` 超时（插件启动器可声明更长等待，
    /// 如 MTool 首次注入较慢；小于 `MIN_START_TIMEOUT_SECS` 一律钳到下限）。
    pub fn new(
        version_id: i64,
        root_prefix: String,
        start_timeout_secs: i64,
        now: Instant,
    ) -> Self {
        PlaySession {
            version_id,
            root_prefix,
            status: STATUS_STARTING,
            started: now,
            last_tick: now,
            last_flush: now,
            session_secs: 0,
            persisted_secs: 0,
            miss_ticks: 0,
            counted: false,
            start_timeout_secs: start_timeout_secs.max(MIN_START_TIMEOUT_SECS),
        }
    }

    /// 未落盘的增量秒数
    pub fn pending_secs(&self) -> i64 {
        (self.session_secs - self.persisted_secs).max(0)
    }
}

/// 一次心跳的推进结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepEvent {
    /// `starting` → `playing`（推 play://state）
    Started,
    /// `starting` 超过 45s 未扫到 → 会话结束（reason = timeout）
    Timeout,
    /// `playing` 退场防抖确认 → 会话结束
    Ended,
}

/// 心跳推进产物：要落库的增量 + 状态变化 + 会话是否结束
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    /// 需要累加到 `play_duration_secs` 的秒数
    pub add_secs: i64,
    /// 需要 `play_count += 1`
    pub incr_count: bool,
    /// 状态变化（None = 无变化，不推事件）
    pub event: Option<StepEvent>,
    /// 会话已结束（调用方负责移除）
    pub finished: bool,
}

/// 会话收尾：把剩余增量与计次标记一次结清（幂等：重复调用不会重复累加）
fn finalize(s: &mut PlaySession) -> (i64, bool) {
    let pending = s.pending_secs();
    s.persisted_secs = s.session_secs;
    let mut incr = false;
    if !s.counted && s.session_secs > COUNT_THRESHOLD_SECS {
        s.counted = true;
        incr = true;
    }
    (pending, incr)
}

/// 推进一个会话一次（纯逻辑，单测直接调用）
///
/// * `alive`：本次扫描是否在该版本缓存目录下发现了存活进程；
/// * `now`：本次心跳时刻（测试可注入伪造时间）。
pub fn step(s: &mut PlaySession, alive: bool, now: Instant) -> StepOutcome {
    let mut out = StepOutcome::default();
    // 心跳 delta：封顶 10s，避免休眠 / 卡顿导致时长暴涨
    let dt = (now.saturating_duration_since(s.last_tick).as_secs() as i64).min(HEARTBEAT_CAP_SECS);
    // 每次都刷新基准：空窗（扫不到的若干个 tick）不计入时长
    s.last_tick = now;

    match s.status {
        STATUS_STARTING => {
            if alive {
                // 首次扫到进程 → 开始计时（从此刻起，不从点击启动算起）
                s.status = STATUS_PLAYING;
                s.session_secs = 0;
                s.persisted_secs = 0;
                s.miss_ticks = 0;
                s.last_flush = now;
                out.event = Some(StepEvent::Started);
            } else if now.saturating_duration_since(s.started).as_secs() as i64
                >= s.start_timeout_secs
            {
                out.event = Some(StepEvent::Timeout);
                out.finished = true;
            }
        }
        STATUS_PLAYING => {
            if alive {
                s.miss_ticks = 0;
                s.session_secs += dt;
                if !s.counted && s.session_secs > COUNT_THRESHOLD_SECS {
                    // 首次跨过 30s：次数标记与未落盘增量立刻写库，避免崩溃后重复加次
                    let (pending, incr) = finalize(s);
                    out.add_secs = pending;
                    out.incr_count = incr;
                    s.last_flush = now;
                } else if now.saturating_duration_since(s.last_flush).as_secs() as i64
                    >= FLUSH_INTERVAL_SECS
                {
                    out.add_secs = s.pending_secs();
                    s.persisted_secs = s.session_secs;
                    s.last_flush = now;
                }
            } else {
                s.miss_ticks += 1;
                if s.miss_ticks >= EXIT_CONFIRM_TICKS {
                    out.event = Some(StepEvent::Ended);
                    out.finished = true;
                }
            }
        }
        _ => {}
    }

    if out.finished {
        let (pending, incr) = finalize(s);
        out.add_secs += pending;
        out.incr_count |= incr;
    }
    out
}

// ---------------------------------------------------------------------------
// 路径匹配
// ---------------------------------------------------------------------------

/// 目录绝对路径 → 前缀口径（小写、反斜杠、带尾部 `\`）
pub fn normalize_dir_prefix(path: &Path) -> String {
    let mut s = path.to_string_lossy().replace('/', "\\").to_lowercase();
    while s.ends_with('\\') {
        s.pop();
    }
    if s.is_empty() {
        return String::new();
    }
    s.push('\\');
    s
}

/// 进程镜像路径 → 比较口径（小写、反斜杠）
pub fn normalize_image_path(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

/// 是否存在以该版本缓存目录为前缀的进程镜像
pub fn prefix_alive(prefix: &str, images: &[String]) -> bool {
    !prefix.is_empty() && images.iter().any(|p| p.starts_with(prefix))
}

// ---------------------------------------------------------------------------
// 进程扫描（Win32，低权限即可）
// ---------------------------------------------------------------------------

/// 枚举当前全部进程的 `.exe` 完整路径（已归一化为小写反斜杠）。
///
/// 取不到路径的进程（系统进程 / 权限不足）直接跳过，不影响判定。
#[cfg(windows)]
pub fn scan_image_paths() -> Vec<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::EnumProcesses;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// 单次最多枚举的进程数（超出的进程等下一轮）
    const MAX_PIDS: usize = 4096;
    /// `QueryFullProcessImageNameW` 需要的宽字符缓冲（约 32K 字符，覆盖长路径）
    const BUF_U16: usize = 32 * 1024;

    let mut out = Vec::new();
    let mut pids = vec![0u32; MAX_PIDS];
    let mut needed: u32 = 0;
    let ok = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (MAX_PIDS * std::mem::size_of::<u32>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return out;
    }
    let count = (needed as usize / std::mem::size_of::<u32>()).min(MAX_PIDS);
    let mut buf = vec![0u16; BUF_U16];
    for &pid in &pids[..count] {
        if pid == 0 {
            continue;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                continue;
            }
            let mut size = BUF_U16 as u32;
            let got = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
            CloseHandle(handle);
            if got == 0 || size == 0 {
                continue;
            }
            let path = String::from_utf16_lossy(&buf[..size as usize]);
            if !path.is_empty() {
                out.push(normalize_image_path(&path));
            }
        }
    }
    out
}

/// 非 Windows 平台不做进程追踪（本项目仅发布 Windows 版）
#[cfg(not(windows))]
pub fn scan_image_paths() -> Vec<String> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// 监控器
// ---------------------------------------------------------------------------

struct MonitorInner {
    sessions: Mutex<HashMap<i64, PlaySession>>,
    /// supervisor 休眠门闸（无活跃会话时阻塞在这个 Condvar 上，不空转）
    gate: Mutex<()>,
    wake: Condvar,
    /// 事件出口（由 `lib.rs` 注入 Tauri 发射器；本模块不直接依赖 tauri）
    sink: Mutex<Option<Arc<dyn Fn(PlayStateEvent) + Send + Sync>>>,
    running: AtomicBool,
}

/// 游玩监控器（挂在 `AppState` 上；按 `version_id` 维护会话 Map）
pub struct PlayMonitor {
    db: Arc<Db>,
    inner: Arc<MonitorInner>,
    save_watch: Arc<SaveWatchManager>,
}

impl PlayMonitor {
    pub fn new(db: Arc<Db>) -> Self {
        PlayMonitor {
            db,
            inner: Arc::new(MonitorInner {
                sessions: Mutex::new(HashMap::new()),
                gate: Mutex::new(()),
                wake: Condvar::new(),
                sink: Mutex::new(None),
                running: AtomicBool::new(false),
            }),
            save_watch: Arc::new(SaveWatchManager::new()),
        }
    }

    /// 注入事件出口并启动 supervisor 线程（幂等，只在 setup 里调一次）
    pub fn attach(&self, sink: Arc<dyn Fn(PlayStateEvent) + Send + Sync>) {
        {
            let mut slot = self.inner.sink.lock().unwrap();
            *slot = Some(sink);
        }
        if self.inner.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let db = Arc::clone(&self.db);
        let save_watch = Arc::clone(&self.save_watch);
        std::thread::spawn(move || supervisor_loop(inner, db, save_watch));
    }

    /// 当前状态（无会话即 idle）
    pub fn status(&self, version_id: i64) -> String {
        self.inner
            .sessions
            .lock()
            .map(|s| {
                s.get(&version_id)
                    .map(|x| x.status.to_string())
                    .unwrap_or_else(|| STATUS_IDLE.to_string())
            })
            .unwrap_or_else(|_| STATUS_IDLE.to_string())
    }

    /// 是否处于 `starting` / `playing`
    pub fn busy(&self, version_id: i64) -> bool {
        self.status(version_id) != STATUS_IDLE
    }

    /// 互斥校验（三种入口共用口径）
    pub fn ensure_idle(&self, version_id: i64, busy: AppError) -> AppResult<()> {
        if self.busy(version_id) {
            Err(busy)
        } else {
            Ok(())
        }
    }

    /// 重复启动拦截
    pub fn ensure_launchable(&self, version_id: i64) -> AppResult<()> {
        self.ensure_idle(version_id, AppError::LaunchBusy)
    }

    /// 「移出缓存」拦截
    pub fn ensure_cache_removable(&self, version_id: i64) -> AppResult<()> {
        self.ensure_idle(version_id, AppError::CacheRemoveWhilePlaying)
    }

    /// 游玩数据编辑拦截
    pub fn ensure_stats_editable(&self, version_id: i64) -> AppResult<()> {
        self.ensure_idle(version_id, AppError::PlayStatsLocked)
    }

    /// 注册新会话：`starting` 态并立刻推送事件（使用默认 45s `starting` 超时）
    pub fn start(&self, version_id: i64, version_root: &Path) {
        self.start_with_timeout(version_id, version_root, START_TIMEOUT_SECS);
    }

    /// 注册新会话并指定 `starting` 超时秒数（v0.7.0 v2：启动器插件 / Steam 启动可放宽等待）。
    ///
    /// 超时下限由 `MIN_START_TIMEOUT_SECS` 兜住（`PlaySession::new` 内钳制）。
    pub fn start_with_timeout(&self, version_id: i64, version_root: &Path, timeout_secs: i64) {
        let now = Instant::now();
        let prefix = normalize_dir_prefix(version_root);
        {
            let mut sessions = match self.inner.sessions.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            sessions.insert(
                version_id,
                PlaySession::new(version_id, prefix, timeout_secs, now),
            );
        }
        self.save_watch.start_if_unset(&self.db, version_id);
        self.emit(version_id, STATUS_STARTING, None);
        self.notify_supervisor();
    }

    /// 唤醒 supervisor（新会话加入 / 需要立刻推进）
    fn notify_supervisor(&self) {
        let _guard = self.inner.gate.lock().unwrap();
        self.inner.wake.notify_all();
    }

    fn emit(&self, version_id: i64, status: &str, reason: Option<&str>) {
        let sink = match self.inner.sink.lock() {
            Ok(g) => g.clone(),
            Err(_) => None,
        };
        if let Some(sink) = sink {
            sink(PlayStateEvent {
                version_id,
                play_status: status.to_string(),
                reason: reason.map(|r| r.to_string()),
            });
        }
    }

    /// 推进一轮（一次进程枚举供全部会话共用）
    fn tick(&self) {
        let now = Instant::now();
        let mut updates: Vec<(i64, i64, bool)> = Vec::new();
        let mut events: Vec<(i64, &'static str, Option<&'static str>)> = Vec::new();
        let mut ended_vids: Vec<i64> = Vec::new();
        let mut timeout_vids: Vec<i64> = Vec::new();

        {
            let mut sessions = match self.inner.sessions.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            if sessions.is_empty() {
                return;
            }
            let images = scan_image_paths();
            let mut finished: Vec<i64> = Vec::new();
            for (vid, session) in sessions.iter_mut() {
                let alive = prefix_alive(&session.root_prefix, &images);
                let outcome = step(session, alive, now);
                if outcome.add_secs > 0 || outcome.incr_count {
                    updates.push((*vid, outcome.add_secs, outcome.incr_count));
                }
                match outcome.event {
                    Some(StepEvent::Started) => events.push((*vid, STATUS_PLAYING, None)),
                    Some(StepEvent::Timeout) => {
                        events.push((*vid, STATUS_IDLE, Some(REASON_TIMEOUT)));
                        finished.push(*vid);
                        timeout_vids.push(*vid);
                    }
                    Some(StepEvent::Ended) => {
                        events.push((*vid, STATUS_IDLE, None));
                        finished.push(*vid);
                        ended_vids.push(*vid);
                    }
                    None => {}
                }
            }
            for vid in finished {
                sessions.remove(&vid);
            }
        }

        // 落库与事件推送都在锁外做（数据库写入可能阻塞，不能压着会话锁）
        for (vid, secs, incr) in updates {
            let _ = add_play_stats(&self.db, vid, secs, incr);
        }
        for vid in ended_vids {
            self.save_watch.finish_and_persist(&self.db, vid, true);
        }
        for vid in timeout_vids {
            self.save_watch.cancel_session(vid);
        }
        for (vid, status, reason) in events {
            self.emit(vid, status, reason);
        }
    }

    /// 应用退出钩子：把所有会话的剩余增量 flush 落库并清空会话
    pub fn flush_all_on_exit(&self) {
        let now = Instant::now();
        let mut updates: Vec<(i64, i64, bool)> = Vec::new();
        let mut ended_vids: Vec<i64> = Vec::new();
        let mut cancel_vids: Vec<i64> = Vec::new();
        {
            let mut sessions = match self.inner.sessions.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            for (vid, session) in sessions.iter_mut() {
                if session.status == STATUS_PLAYING {
                    // 退出前把最后一次心跳也算上（同样封顶 10s）
                    let dt = (now.saturating_duration_since(session.last_tick).as_secs() as i64)
                        .min(HEARTBEAT_CAP_SECS);
                    session.session_secs += dt;
                    let (pending, incr) = finalize(session);
                    if pending > 0 || incr {
                        updates.push((*vid, pending, incr));
                    }
                    ended_vids.push(*vid);
                } else {
                    cancel_vids.push(*vid);
                }
            }
            sessions.clear();
        }
        for (vid, secs, incr) in updates {
            let _ = add_play_stats(&self.db, vid, secs, incr);
        }
        for vid in ended_vids {
            self.save_watch.finish_and_persist(&self.db, vid, false);
        }
        for vid in cancel_vids {
            self.save_watch.cancel_session(vid);
        }
    }
}

/// supervisor：有活跃会话时按 2s 心跳，无会话时阻塞休眠（不空转）
fn supervisor_loop(inner: Arc<MonitorInner>, db: Arc<Db>, save_watch: Arc<SaveWatchManager>) {
    let monitor = PlayMonitor {
        db,
        inner,
        save_watch,
    };
    loop {
        let idle = match monitor.inner.sessions.lock() {
            Ok(s) => s.is_empty(),
            Err(_) => return,
        };
        if idle {
            // 无活跃会话：挂在门闸上等通知（注册新会话时被唤醒）
            let guard = monitor.inner.gate.lock().unwrap();
            drop(monitor.inner.wake.wait(guard));
            continue;
        }
        std::thread::sleep(Duration::from_secs(TICK_SECS));
        monitor.tick();
    }
}

// ---------------------------------------------------------------------------
// 落库
// ---------------------------------------------------------------------------

/// 增量累加到版本的游玩统计（`count` = 本次会话是否已够 30s 需要 +1 次）
///
/// v0.9.0：与统计增量同一条 UPDATE 刷新 `last_played_at`（心跳 tick 与退出 flush 共用），
/// 闪退也能保留最近游玩时间；手动编辑 `update_version_play_stats` 不经过此处、不刷新该时间戳。
pub fn add_play_stats(db: &Db, version_id: i64, secs: i64, count: bool) -> AppResult<()> {
    let add_secs = secs.max(0);
    let add_count = if count { 1i64 } else { 0 };
    db.with(|conn| {
        conn.execute(
            "UPDATE game_versions
                SET play_count = play_count + ?1, play_duration_secs = play_duration_secs + ?2,
                    last_played_at = ?3
              WHERE id=?4",
            params![add_count, add_secs, Db::now(), version_id],
        )?;
        Ok(())
    })
}

/// 编辑校验：次数 / 时长必须为非负整数
pub fn validate_play_stats(play_count: i64, play_duration_secs: i64) -> AppResult<()> {
    if play_count < 0 {
        return Err(AppError::InvalidInput("游玩次数不能为负数".into()));
    }
    if play_duration_secs < 0 {
        return Err(AppError::InvalidInput("游玩时长不能为负数".into()));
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
            "sakugame_play_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        let db = Db::open(&path).unwrap();
        // 造一条最小版本行（统计列的默认值与累加行为）
        db.with(|c| {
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
                "INSERT INTO game_versions(id, game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at)
                 VALUES(1,1,'G/Ver','Ver','Ver','folder',0,'scan','ok','x','x')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        (db, dir)
    }

    fn read_stats(db: &Db) -> (i64, i64) {
        db.with(|c| {
            Ok(c.query_row(
                "SELECT play_count, play_duration_secs FROM game_versions WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap()
    }

    fn read_last_played_at(db: &Db) -> Option<String> {
        db.with(|c| {
            Ok(c.query_row(
                "SELECT last_played_at FROM game_versions WHERE id=1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    }

    fn playing_session(now: Instant) -> PlaySession {
        let mut s = PlaySession::new(
            1,
            "d:\\cache\\r01\\g\\ver\\".into(),
            START_TIMEOUT_SECS,
            now,
        );
        s.status = STATUS_PLAYING;
        s
    }

    /// starting：首次扫到进程才开始计时，并推送 Started
    #[test]
    fn starting_switches_to_playing_on_first_alive() {
        let base = Instant::now();
        let mut s = PlaySession::new(1, "d:\\cache\\".into(), START_TIMEOUT_SECS, base);
        assert_eq!(s.status, STATUS_STARTING);

        let out = step(&mut s, false, base + Duration::from_secs(2));
        assert_eq!(out.event, None, "未扫到不算失败，也还没到 45s");
        assert_eq!(s.session_secs, 0);

        let out = step(&mut s, true, base + Duration::from_secs(4));
        assert_eq!(out.event, Some(StepEvent::Started));
        assert_eq!(s.status, STATUS_PLAYING);
        assert_eq!(s.session_secs, 0, "计时从首次扫到开始，不从点击启动算起");

        let out = step(&mut s, true, base + Duration::from_secs(6));
        assert_eq!(s.session_secs, 2);
        assert_eq!(out.add_secs, 0, "未到 45s 落盘点不写库");
    }

    /// starting 超过 45s 仍未扫到 → 结束会话（reason=timeout），不产生时长
    #[test]
    fn starting_times_out_after_45s() {
        let base = Instant::now();
        let mut s = PlaySession::new(1, "d:\\cache\\".into(), START_TIMEOUT_SECS, base);
        for t in (2..=44).step_by(2) {
            let out = step(&mut s, false, base + Duration::from_secs(t));
            assert!(!out.finished, "45s 内不得提前判定超时（{t}s）");
        }
        let last = step(&mut s, false, base + Duration::from_secs(46));
        assert_eq!(last.event, Some(StepEvent::Timeout));
        assert!(last.finished);
        assert_eq!(last.add_secs, 0);
        assert!(!last.incr_count, "超时会话不计次");
    }

    /// v0.7.0 v2：启动器可放宽 `starting` 超时（MTool 首次注入较慢 → 120s）
    #[test]
    fn custom_start_timeout_is_honored() {
        let base = Instant::now();
        let mut s = PlaySession::new(1, "d:\\cache\\".into(), 120, base);
        assert_eq!(s.start_timeout_secs, 120);

        // 45s 早已超过默认阈值，但本会话按 120s 等待
        for t in (2..=118).step_by(2) {
            let out = step(&mut s, false, base + Duration::from_secs(t));
            assert!(!out.finished, "自定义 120s 内不得提前超时（{t}s）");
        }
        let last = step(&mut s, false, base + Duration::from_secs(120));
        assert_eq!(last.event, Some(StepEvent::Timeout));
        assert!(last.finished);

        // 下限钳制：小于 10s 一律按 10s 处理，避免插件写出 0 / 负值
        assert_eq!(
            PlaySession::new(1, "d:\\cache\\".into(), 3, base).start_timeout_secs,
            MIN_START_TIMEOUT_SECS
        );
        assert_eq!(
            PlaySession::new(1, "d:\\cache\\".into(), -5, base).start_timeout_secs,
            MIN_START_TIMEOUT_SECS
        );
    }

    /// 心跳累加封顶 10s（休眠 / 卡顿不暴涨）
    #[test]
    fn heartbeat_delta_is_capped() {
        let base = Instant::now();
        let mut s = playing_session(base);
        let out = step(&mut s, true, base + Duration::from_secs(3600));
        assert_eq!(s.session_secs, HEARTBEAT_CAP_SECS);
        assert_eq!(out.add_secs, HEARTBEAT_CAP_SECS, "距上次落盘已超过 45s，本次增量落盘");
    }

    /// 退场防抖：连续 3 次扫不到才结束，空窗不计时
    #[test]
    fn exit_is_debounced_and_gap_not_counted() {
        let base = Instant::now();
        let mut s = playing_session(base);
        step(&mut s, true, base + Duration::from_secs(2));
        assert_eq!(s.session_secs, 2);

        // 连续两次扫不到：仍在会话内
        let o1 = step(&mut s, false, base + Duration::from_secs(4));
        let o2 = step(&mut s, false, base + Duration::from_secs(6));
        assert!(!o1.finished && !o2.finished);
        assert_eq!(s.miss_ticks, 2);
        assert_eq!(s.session_secs, 2, "空窗不计入时长");

        // 第 3 次仍扫不到 → 结束
        let o3 = step(&mut s, false, base + Duration::from_secs(8));
        assert_eq!(o3.event, Some(StepEvent::Ended));
        assert!(o3.finished);
        assert_eq!(s.session_secs, 2);

        // 中途扫回来：miss 计数归零，空窗的 4s 不计入
        let mut s2 = playing_session(base);
        step(&mut s2, true, base + Duration::from_secs(2));
        step(&mut s2, false, base + Duration::from_secs(4));
        step(&mut s2, false, base + Duration::from_secs(6));
        let back = step(&mut s2, true, base + Duration::from_secs(8));
        assert_eq!(s2.miss_ticks, 0);
        assert_eq!(s2.session_secs, 4, "只累加 2s（上一次心跳）而非空窗 6s");
        assert_eq!(back.event, None);
    }

    /// 计次规则：<= 30s 只加时长不加次；> 30s 才 +1 次
    #[test]
    fn count_rule_threshold_30s() {
        let base = Instant::now();

        // 16s 收场：不加次，时长照加
        let mut short = playing_session(base);
        step(&mut short, true, base + Duration::from_secs(2));
        for t in (4..=16).step_by(2) {
            step(&mut short, true, base + Duration::from_secs(t));
        }
        assert_eq!(short.session_secs, 16);
        // 连续 3 次扫不到才结束
        let o1 = step(&mut short, false, base + Duration::from_secs(18));
        let o2 = step(&mut short, false, base + Duration::from_secs(20));
        assert!(!o1.finished && !o2.finished);
        let end = step(&mut short, false, base + Duration::from_secs(22));
        assert!(!end.incr_count, "<= 30s 不加次数");
        assert_eq!(end.add_secs, 16, "时长仍要累计");
        assert!(end.finished);

        // 恰好 30s：仍不加次
        let mut exact = playing_session(base);
        for t in (2..=30).step_by(2) {
            step(&mut exact, true, base + Duration::from_secs(t));
        }
        assert_eq!(exact.session_secs, 30);
        step(&mut exact, false, base + Duration::from_secs(32));
        step(&mut exact, false, base + Duration::from_secs(34));
        let end = step(&mut exact, false, base + Duration::from_secs(36));
        assert!(!end.incr_count, "恰好 30s 不算一次（必须 >30s）");
        assert_eq!(end.add_secs, 30, "30s 计入时长");
        assert!(end.finished);

        // 31s：+1 次
        let mut long = playing_session(base);
        for t in (2..=30).step_by(2) {
            step(&mut long, true, base + Duration::from_secs(t));
        }
        let out = step(&mut long, true, base + Duration::from_secs(32));
        assert!(out.incr_count, "超过 30s 立刻计次");
        assert!(long.counted);
        // 同一会话不重复计次
        let out = step(&mut long, true, base + Duration::from_secs(34));
        assert!(!out.incr_count);
    }

    /// 增量落盘：跨过 30s 立即写一次，之后每 45s 写一次
    #[test]
    fn flush_interval_and_first_count_write() {
        let base = Instant::now();
        let mut s = playing_session(base);
        let mut flushed = 0i64;
        let mut counted = false;
        let mut t = 0u64;
        while t < 200 {
            t += 2;
            let out = step(&mut s, true, base + Duration::from_secs(t));
            flushed += out.add_secs;
            counted |= out.incr_count;
        }
        assert!(counted, "跨过 30s 应写一次计次");
        assert!(flushed > 150, "45s 周期落盘应覆盖大部分时长: {flushed}");
        assert_eq!(flushed, s.session_secs - s.pending_secs());
    }

    /// 落库累加：多次 flush 与收尾不重复计时长；同时刷新 last_played_at（防闪退丢时间）
    #[test]
    fn add_play_stats_accumulates_once() {
        let (db, dir) = temp_db("stats");
        assert!(read_last_played_at(&db).is_none(), "未游玩时 last_played_at 应为 NULL");
        add_play_stats(&db, 1, 15, false).unwrap();
        assert_eq!(read_stats(&db), (0, 15));
        let first = read_last_played_at(&db).expect("add_play_stats 应刷新 last_played_at");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&first).is_ok(),
            "last_played_at 应为 RFC3339: {first}"
        );
        add_play_stats(&db, 1, 45, true).unwrap();
        assert_eq!(read_stats(&db), (1, 60));
        assert!(read_last_played_at(&db).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 前缀判定：必须落在版本缓存目录内，兄弟目录 / 相似前缀不算
    #[test]
    fn prefix_matching() {
        let prefix = normalize_dir_prefix(Path::new(r"D:\Cache\R01\Game\Ver1"));
        assert_eq!(prefix, r"d:\cache\r01\game\ver1\");
        let imgs = vec![
            normalize_image_path(r"D:\Cache\R01\Game\Ver10\game.exe"),
            normalize_image_path(r"E:\Other\game.exe"),
        ];
        assert!(!prefix_alive(&prefix, &imgs), "相似前缀不得误判");
        let imgs = vec![normalize_image_path(r"d:/cache/R01/Game/Ver1/sub/game.exe")];
        assert!(prefix_alive(&prefix, &imgs));
        assert!(!prefix_alive("", &imgs), "空前缀不得判定存活");
    }

    /// 尾部分隔符归一化：带不带 `\` 都是同一口径
    #[test]
    fn normalize_prefix_trailing_separator() {
        assert_eq!(
            normalize_dir_prefix(Path::new(r"D:\Cache\Pool")),
            normalize_dir_prefix(Path::new(r"D:\Cache\Pool\"))
        );
    }

    /// 运行中（starting / playing）拒绝重复启动、拒绝移出缓存、拒绝编辑统计
    #[test]
    fn busy_session_blocks_launch_writeback_and_edit() {
        let (db, dir) = temp_db("busy");
        let monitor = PlayMonitor::new(Arc::new(db));

        // 无会话：三道闸门全放行
        assert_eq!(monitor.status(1), STATUS_IDLE);
        assert!(monitor.ensure_launchable(1).is_ok());
        assert!(monitor.ensure_cache_removable(1).is_ok());
        assert!(monitor.ensure_stats_editable(1).is_ok());

        // starting：全部拦截
        monitor.start(1, Path::new(r"D:\Cache\R01\G\Ver"));
        assert_eq!(monitor.status(1), STATUS_STARTING);
        assert_eq!(
            monitor.ensure_launchable(1).unwrap_err().to_string(),
            AppError::LaunchBusy.to_string()
        );
        assert_eq!(
            monitor.ensure_cache_removable(1).unwrap_err().to_string(),
            AppError::CacheRemoveWhilePlaying.to_string()
        );
        assert_eq!(
            monitor.ensure_stats_editable(1).unwrap_err().to_string(),
            AppError::PlayStatsLocked.to_string()
        );

        // playing：仍然拦截；其它版本互不影响（多版本并发）
        monitor
            .inner
            .sessions
            .lock()
            .unwrap()
            .get_mut(&1)
            .unwrap()
            .status = STATUS_PLAYING;
        assert!(monitor.ensure_stats_editable(1).is_err());
        assert!(monitor.ensure_launchable(2).is_ok());
        assert_eq!(monitor.status(2), STATUS_IDLE);

        // 会话结束后恢复可编辑
        monitor.inner.sessions.lock().unwrap().clear();
        assert!(monitor.ensure_stats_editable(1).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 退出钩子：把 playing 会话剩余增量（含最后一次心跳）落库，且不重复累加
    #[test]
    fn flush_on_exit_persists_remaining() {
        let (db, dir) = temp_db("exit");
        let monitor = PlayMonitor::new(Arc::new(db));
        monitor.start(1, Path::new(r"D:\Cache\R01\G\Ver"));
        {
            let mut sessions = monitor.inner.sessions.lock().unwrap();
            let s = sessions.get_mut(&1).unwrap();
            s.status = STATUS_PLAYING;
            s.session_secs = 31;
            s.persisted_secs = 0;
            s.counted = false;
            s.last_tick = Instant::now() - Duration::from_secs(3);
        }
        monitor.flush_all_on_exit();
        let (count, secs) = read_stats(&monitor.db);
        assert_eq!(count, 1, ">30s 的会话退出时补记一次");
        assert_eq!(secs, 34, "31s + 退出前最后 3s");
        // 会话已清空，二次 flush 不再写库
        monitor.flush_all_on_exit();
        assert_eq!(read_stats(&monitor.db), (count, secs));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v0.7.0 v2：`start_with_timeout` 把超时写进会话；`start` 沿用默认 45s
    #[test]
    fn start_with_timeout_sets_session_timeout() {
        let (db, dir) = temp_db("timeout_start");
        let monitor = PlayMonitor::new(Arc::new(db));
        monitor.start_with_timeout(7, Path::new(r"D:\Cache\R01\G\Ver"), 120);
        assert_eq!(monitor.status(7), STATUS_STARTING);
        assert_eq!(
            monitor
                .inner
                .sessions
                .lock()
                .unwrap()
                .get(&7)
                .unwrap()
                .start_timeout_secs,
            120
        );

        monitor.start(8, Path::new(r"D:\Cache\R01\G\Ver2"));
        assert_eq!(
            monitor
                .inner
                .sessions
                .lock()
                .unwrap()
                .get(&8)
                .unwrap()
                .start_timeout_secs,
            START_TIMEOUT_SECS
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 编辑校验：负值一律拒绝
    #[test]
    fn validate_play_stats_rejects_negative() {
        assert!(validate_play_stats(0, 0).is_ok());
        assert!(validate_play_stats(3, 3600).is_ok());
        assert!(validate_play_stats(-1, 0).is_err());
        assert!(validate_play_stats(0, -1).is_err());
    }
}
