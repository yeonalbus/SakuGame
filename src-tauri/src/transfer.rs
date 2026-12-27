//! 搬运机：任务创建、调度、复制、进度、校验、rename、暂停/恢复/取消、崩溃恢复。
//! 依据：DSPlans/Specs/MVPv2技术规格.md §6

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, OptionalExtension, Row};
use tauri::{AppHandle, Emitter};

use crate::cache::{self, join_rel};
use crate::commands;
use crate::db::Db;
use crate::error::{AppError, AppResult};
use crate::hdd_writer;
use crate::models::{
    ArchivePlacement, FailedFileDetail, TransferProgressEvent, TransferStatus, TransferTaskView,
    VerifyFailureReason,
};
use crate::play_monitor::PlayMonitor;
use crate::scanner::extend_path;

/// 全局文件级通道上限
pub const MAX_SLOTS: usize = 32;
/// 进度事件节流
const PROGRESS_INTERVAL_MS: u64 = 200;
/// 单文件重试次数
const FILE_RETRY: usize = 2;
/// 复制块大小
const CHUNK: usize = 1 << 20;

// ---------------------------------------------------------------------------
// 引擎
// ---------------------------------------------------------------------------

pub struct TransferEngine {
    pub db: Arc<Db>,
    /// 运行中任务的控制句柄（key = task_id）
    pub running: Arc<Mutex<HashMap<i64, TaskControl>>>,
    /// 已占用的全局通道数
    pub slots_used: Arc<AtomicUsize>,
    /// 唤醒调度线程
    pub wake: Arc<(Mutex<()>, Condvar)>,
    /// start_transfer 预扫描的文件清单（key = task_id），供 run_task 直接消费避免重复扫盘
    pub prefetched_files: Arc<Mutex<HashMap<i64, Vec<(String, u64)>>>>,
}

pub struct TaskControl {
    pub pause: Arc<AtomicBool>,
    pub cancel: Arc<AtomicBool>,
    pub concurrency: usize,
}

impl TransferEngine {
    pub fn new(db: Arc<Db>) -> Self {
        TransferEngine {
            db,
            running: Arc::new(Mutex::new(HashMap::new())),
            slots_used: Arc::new(AtomicUsize::new(0)),
            wake: Arc::new((Mutex::new(()), Condvar::new())),
            prefetched_files: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn notify(&self) {
        let (lock, cv) = &*self.wake;
        let _g = lock.lock().unwrap();
        cv.notify_all();
    }
}

/// 任务行（内部）
#[derive(Debug, Clone)]
pub struct TaskRow {
    pub id: i64,
    pub repository_id: i64,
    pub game_id: i64,
    /// pull / writeback 必填；archive（整游戏入库）固定为 None
    pub version_id: Option<i64>,
    pub repo_no: String,
    pub source_rel: String,
    pub dest_rel: String,
    pub total_bytes: i64,
    pub total_files: i64,
    pub concurrency: i64,
    pub status: String,
    /// pull / writeback / archive
    pub direction: String,
    /// 阶段键（v2.1）
    pub stage: Option<String>,
    /// v0.8.0：archive 目标 HDD 仓库
    pub target_repository_id: Option<i64>,
    /// v0.8.0：archive 源端清理方式
    pub cleanup_mode: Option<String>,
    /// v0.8.0：archive 入池选定版本
    pub keep_version_id: Option<i64>,
    /// v0.8.0：非致命警告
    pub warning_message: Option<String>,
    /// true = 仅同步存档（不移出缓存）；false = 移出回写或其他任务
    pub keep_cache: bool,
}

// ---------------------------------------------------------------------------
// 启动入口
// ---------------------------------------------------------------------------

/// 创建任务：先算体积（无锁），再在锁内做容量判定 + 预留 + 入队。
/// v2.1：源定位交给锚点（`last_known_path` 快路径 → 全库锚点兜底 → locator 回退）。
pub fn start_transfer(engine: &TransferEngine, version_id: i64) -> AppResult<i64> {
    let db = &engine.db;
    let meta = cache::load_version_meta(db, version_id)?;

    // v0.7.0：SSD 仓库原地直玩，严禁走缓存池搬运（commands 层已拦，这里兜底）
    if meta.storage_type == "ssd" {
        return Err(AppError::InvalidInput(
            "SSD 仓库直接原地启动，无需缓存池操作".into(),
        ));
    }
    if meta.version_status != "ok" {
        return Err(AppError::InvalidInput("该版本已缺失，请重新扫描".into()));
    }
    if meta.game_type == "archive" {
        return Err(AppError::ArchiveUnsupported);
    }
    if cache::is_cached(db, version_id)? {
        return Err(AppError::InvalidInput("该版本已在缓存池中".into()));
    }
    if cache::has_active_task(db, version_id)? {
        return Err(AppError::TransferBusy);
    }
    if cache::load_config(db)?.root.is_none() {
        return Err(AppError::CacheNotConfigured);
    }

    // 一次性枚举源文件（同时拿到体积、文件数与文件清单，供 run_task 直接复用）
    let src = resolve_source_root(db, version_id)?;
    let files = collect_files(&src)?;
    let total_files = files.len() as i64;
    let total_bytes: i64 = files.iter().map(|(_, s)| *s as i64).sum();
    let concurrency = pick_concurrency(total_files);

    // 容量判定 + 预留（与调度器共用一把锁）
    let _guard = engine.running.lock().unwrap();
    let cfg = cache::load_config(db)?;
    if cfg.root.is_none() {
        return Err(AppError::CacheNotConfigured);
    }
    let u = cache::usage_with(db, &cfg)?;
    let quota_room = u.quota_bytes - u.used_bytes;
    if total_bytes > quota_room {
        return Err(AppError::QuotaExceeded {
            required: total_bytes - quota_room,
            available: quota_room.max(0),
        });
    }
    if total_bytes > u.available_bytes {
        return Err(AppError::DiskExceeded {
            required: total_bytes - u.available_bytes,
            available: u.available_bytes.max(0),
        });
    }

    let dest_rel = cache::dest_rel(&meta);
    let task_id = db.with(|conn| {
        conn.execute(
            "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                status, created_at, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,0,?9,'queued',?10,?10)",
            params![
                meta.repository_id,
                meta.game_id,
                version_id,
                cache::repo_no(meta.repo_slot),
                meta.version_rel,
                dest_rel,
                total_bytes,
                total_files,
                concurrency,
                Db::now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    })?;
    engine.prefetched_files.lock().unwrap().insert(task_id, files);
    // v0.9.0：14 天内回搬的后悔信号闭环（入队成功后触发；失败不阻断搬运）
    let _ = crate::recommend::on_version_recached(db, version_id, crate::recommend::now_ts());
    engine.notify();
    Ok(task_id)
}

/// 文件数 → 并发档位（技术规格 §6.3）
pub fn pick_concurrency(total_files: i64) -> i64 {
    if total_files <= 200 {
        4
    } else if total_files <= 2000 {
        8
    } else if total_files <= 10000 {
        16
    } else {
        32
    }
}

// ---------------------------------------------------------------------------
// 调度
// ---------------------------------------------------------------------------

pub fn spawn_scheduler(engine: Arc<TransferEngine>, app: AppHandle) {
    std::thread::spawn(move || loop {
        schedule_once(&engine, &app);
        // 等通知或 500ms 轮询
        let (lock, cv) = &*engine.wake;
        let guard = lock.lock().unwrap();
        let _ = cv.wait_timeout(guard, Duration::from_millis(500));
    });
}

/// 一轮调度：writeback > archive > pull。
///
/// v0.8.0：
/// - 同一目标 HDD 仓库同一时刻只允许 1 个写任务（writeback 取 repository_id，archive 取 target_repository_id）；
/// - writeback 最高优先级，沿用抢占 pull 的机制；
/// - archive 占 1 个并发槽位、不抢占 pull（槽位不足时等待）；
/// - pull 维持并发搬运。
fn schedule_once(engine: &Arc<TransferEngine>, app: &AppHandle) {
    let queued = load_by_status(&engine.db, "queued").unwrap_or_default();
    if queued.is_empty() {
        return;
    }
    let occupied = running_write_repos(&engine.db);
    let picks = plan_schedule(&queued, &occupied, engine.slots_used.load(Ordering::SeqCst));

    for pick in picks {
        let task = pick.task;
        let need = pick.need;
        if task.direction == "writeback" && !ensure_capacity(engine.as_ref(), need) {
            continue;
        }
        if mark_running(&engine.db, task.id).is_err() {
            continue;
        }
        emit_state(Some(app), task_view(&engine.db, task.id));
        engine.slots_used.fetch_add(need, Ordering::SeqCst);
        spawn_task_thread(Arc::clone(engine), app.clone(), task);
    }
}

/// 单任务占用的并发槽位数：archive 固定 1（不抢占 pull），其余沿用任务登记额度。
fn slot_cost(task: &TaskRow) -> usize {
    if task.direction == "archive" {
        1
    } else {
        task.concurrency.max(1) as usize
    }
}

/// 写任务占用的目标 HDD 仓库 ID
fn target_repo_of(task: &TaskRow) -> i64 {
    if task.direction == "archive" {
        task.target_repository_id.unwrap_or(task.repository_id)
    } else {
        task.repository_id
    }
}

/// 正在运行的写任务占用的目标仓库集合（启动调度前取快照）
fn running_write_repos(db: &Db) -> HashSet<i64> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT direction, repository_id, target_repository_id FROM transfer_tasks
             WHERE status='running' AND direction IN ('writeback','archive')",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut set = HashSet::new();
        for row in rows.flatten() {
            let (direction, repo, target) = row;
            set.insert(if direction == "archive" {
                target.unwrap_or(repo)
            } else {
                repo
            });
        }
        Ok(set)
    })
    .unwrap_or_default()
}

/// 调度计划（纯决策，不落库不启线程，便于单测）：
/// 输入按 created_at/id 已排序的 queued 任务、已占用仓库集合与当前已用槽位；
/// 返回按优先级排列、满足「同目标仓库串行 + 槽位上限」的启动清单。
fn plan_schedule(
    queued: &[TaskRow],
    occupied_repos: &HashSet<i64>,
    slots_used: usize,
) -> Vec<SchedulePick> {
    let mut picks = Vec::new();
    let mut occupied = occupied_repos.clone();
    let mut used = slots_used;
    let mut writebacks: Vec<&TaskRow> = Vec::new();
    let mut archives: Vec<&TaskRow> = Vec::new();
    let mut pulls: Vec<&TaskRow> = Vec::new();
    for task in queued {
        match task.direction.as_str() {
            "writeback" => writebacks.push(task),
            "archive" => archives.push(task),
            _ => pulls.push(task),
        }
    }

    // 1) writeback：最高优先级，同仓库空闲才可启动（额度不足由 ensure_capacity 抢占 pull）
    for task in writebacks {
        let repo = target_repo_of(task);
        if occupied.contains(&repo) {
            continue;
        }
        let need = slot_cost(task);
        occupied.insert(repo);
        used = used.saturating_add(need).min(MAX_SLOTS);
        picks.push(SchedulePick {
            task: task.clone(),
            need,
        });
    }

    // 2) archive：占 1 槽、不抢占 pull，同目标仓库串行
    for task in archives {
        let repo = target_repo_of(task);
        if occupied.contains(&repo) {
            continue;
        }
        let need = slot_cost(task);
        if used + need > MAX_SLOTS {
            continue;
        }
        occupied.insert(repo);
        used += need;
        picks.push(SchedulePick {
            task: task.clone(),
            need,
        });
    }

    // 3) pull：并发搬运（沿用既有额度规则）
    for task in pulls {
        let need = slot_cost(task);
        if used + need > MAX_SLOTS {
            continue;
        }
        used += need;
        picks.push(SchedulePick {
            task: task.clone(),
            need,
        });
    }

    picks
}

/// 调度计划条目
#[derive(Debug, Clone)]
struct SchedulePick {
    task: TaskRow,
    need: usize,
}

/// 为回写腾出 `need` 个额度：按「占用最大、创建最晚」抢占 running 的搬运任务。
/// 抢占 = 置 pause（文件边界生效），等其线程退出归还额度；单次最多等 30s。
fn ensure_capacity(engine: &TransferEngine, need: usize) -> bool {
    let mut rounds = 0;
    loop {
        let used = engine.slots_used.load(Ordering::SeqCst);
        if used + need <= MAX_SLOTS {
            return true;
        }
        rounds += 1;
        if rounds > 8 {
            return false;
        }
        let Some(victim) = pick_victim(engine) else {
            return false;
        };
        if pause_task(engine, victim).is_err() {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let still_running = engine.running.lock().unwrap().contains_key(&victim);
            if !still_running {
                break;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 抢占候选：running 且方向为 pull；优先占额度最大、其次创建最晚（保护已跑很久的任务）
fn pick_victim(engine: &TransferEngine) -> Option<i64> {
    engine
        .db
        .with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM transfer_tasks WHERE status='running' AND direction='pull'
                 ORDER BY concurrency DESC, created_at DESC, id DESC LIMIT 1",
            )?;
            let id: Option<i64> = stmt
                .query_map([], |r| r.get(0))?
                .filter_map(|r| r.ok())
                .next();
            Ok(id)
        })
        .unwrap_or(None)
}

fn mark_running(db: &Db, task_id: i64) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='running', started_at=?1, updated_at=?1
             WHERE id=?2 AND status='queued'",
            params![Db::now(), task_id],
        )?;
        Ok(())
    })
}

fn load_by_status(db: &Db, status: &str) -> AppResult<Vec<TaskRow>> {
    db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, repository_id, game_id, version_id, repo_no, source_rel, dest_rel,
                    total_bytes, total_files, concurrency, status, direction, stage,
                    target_repository_id, cleanup_mode, keep_version_id, warning_message, keep_cache
             FROM transfer_tasks WHERE status=?1 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![status], |r| {
            Ok(TaskRow {
                id: r.get(0)?,
                repository_id: r.get(1)?,
                game_id: r.get(2)?,
                version_id: r.get(3)?,
                repo_no: r.get(4)?,
                source_rel: r.get(5)?,
                dest_rel: r.get(6)?,
                total_bytes: r.get(7)?,
                total_files: r.get(8)?,
                concurrency: r.get(9)?,
                status: r.get(10)?,
                direction: r.get(11)?,
                stage: r.get(12)?,
                target_repository_id: r.get(13)?,
                cleanup_mode: r.get(14)?,
                keep_version_id: r.get(15)?,
                warning_message: r.get(16)?,
                keep_cache: r.get::<_, i64>(17)? != 0,
            })
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })
}

pub fn load_task(db: &Db, task_id: i64) -> AppResult<Option<TaskRow>> {
    db.with(|conn| {
        let row = conn
            .query_row(
                "SELECT id, repository_id, game_id, version_id, repo_no, source_rel, dest_rel,
                        total_bytes, total_files, concurrency, status, direction, stage,
                        target_repository_id, cleanup_mode, keep_version_id, warning_message, keep_cache
                 FROM transfer_tasks WHERE id=?1",
                params![task_id],
                |r| {
                    Ok(TaskRow {
                        id: r.get(0)?,
                        repository_id: r.get(1)?,
                        game_id: r.get(2)?,
                        version_id: r.get(3)?,
                        repo_no: r.get(4)?,
                        source_rel: r.get(5)?,
                        dest_rel: r.get(6)?,
                        total_bytes: r.get(7)?,
                        total_files: r.get(8)?,
                        concurrency: r.get(9)?,
                        status: r.get(10)?,
                        direction: r.get(11)?,
                        stage: r.get(12)?,
                        target_repository_id: r.get(13)?,
                        cleanup_mode: r.get(14)?,
                        keep_version_id: r.get(15)?,
                        warning_message: r.get(16)?,
                        keep_cache: r.get::<_, i64>(17)? != 0,
                    })
                },
            )
            .ok();
        Ok(row)
    })
}

// ---------------------------------------------------------------------------
// 任务线程
// ---------------------------------------------------------------------------

fn spawn_task_thread(engine: Arc<TransferEngine>, app: AppHandle, task: TaskRow) {
    let pause = Arc::new(AtomicBool::new(false));
    let cancel = Arc::new(AtomicBool::new(false));
    let concurrency = task.concurrency.max(1) as usize;
    let slots = slot_cost(&task);

    {
        let mut map = engine.running.lock().unwrap();
        map.insert(
            task.id,
            TaskControl {
                pause: pause.clone(),
                cancel: cancel.clone(),
                concurrency,
            },
        );
    }

    std::thread::spawn(move || {
        let result = match task.direction.as_str() {
            "writeback" => run_writeback_task(&engine, &app, &task),
            "pull" => run_task(&engine, Some(&app), &task, &pause, &cancel, concurrency),
            "archive" => run_archive_task(&engine, &app, &task, &pause, &cancel),
            other => Err(AppError::InvalidInput(format!(
                "暂不支持的任务方向：{other}"
            ))),
        };
        // 释放通道 + 注销
        engine.slots_used.fetch_sub(slots, Ordering::SeqCst);
        engine.running.lock().unwrap().remove(&task.id);
        if let Err(e) = &result {
            set_error(&engine.db, task.id, &e.to_string(), None, None);
            emit_state(Some(&app), task_view(&engine.db, task.id));
        }
        engine.notify();
    });
}

/// 回写任务线程：`stage=detect` 先做检测并停在 `waiting_confirm`；
/// `stage=extract` 起执行「提取 → 清理 → 存储」。
fn run_writeback_task(
    engine: &TransferEngine,
    app: &AppHandle,
    task: &TaskRow,
) -> AppResult<()> {
    let db = &engine.db;
    let stage = task.stage.clone().unwrap_or_default();
    let Some(version_id) = task.version_id else {
        return Err(AppError::InvalidInput("回写任务缺少版本 ID".into()));
    };
    if stage.is_empty() || stage == "detect" || stage == "detect_missing" {
        let allow_missing = stage == "detect_missing";
        let candidates = crate::alter::detect_with_options(db, version_id, allow_missing)?;
        let has_detected_user_paths = if candidates.user_path_state == "unset" {
            match crate::save_watch::probe_version_user_paths(db, version_id) {
                Ok(res) => !res.candidates.is_empty(),
                Err(e) => {
                    crate::logger::warn(
                        "save_watch",
                        &format!("回写检测前自动探测用户路径失败 version_id={version_id}: {e}"),
                    );
                    crate::save_watch::load_version_detected(db, version_id)
                        .map(|d| !d.candidates.is_empty())
                        .unwrap_or(false)
                }
            }
        } else {
            false
        };
        // 仅同步存档且未检测到变动文件（且无待确认的疑似用户目录）时，直接完成任务，不弹确认窗
        if task.keep_cache && candidates.files.is_empty() && !has_detected_user_paths {
            db.with(|conn| {
                conn.execute(
                    "UPDATE transfer_tasks SET status='done', stage=NULL, total_files=0, total_bytes=0,
                        finished_at=?1, updated_at=?1 WHERE id=?2",
                    params![Db::now(), task.id],
                )?;
                Ok(())
            })?;
            emit_state(Some(app), task_view(db, task.id));
            return Ok(());
        }
        let total_files = candidates.files.len() as i64;
        let total_bytes: i64 = candidates.files.iter().map(|f| f.size_bytes).sum();
        crate::alter::save_plan(db, task.id, version_id, &candidates)?;
        db.with(|conn| {
            conn.execute(
                "UPDATE transfer_tasks SET status='waiting_confirm', stage='waiting_confirm',
                    total_files=?1, total_bytes=?2, updated_at=?3 WHERE id=?4",
                params![total_files, total_bytes, Db::now(), task.id],
            )?;
            Ok(())
        })?;
        emit_state(Some(app), task_view(db, task.id));
        return Ok(());
    }
    crate::alter::run_writeback(Some(app), db, task.id)?;
    emit_state(Some(app), task_view(db, task.id));
    Ok(())
}

fn run_task(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &TaskRow,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    concurrency: usize,
) -> AppResult<()> {
    let db = &engine.db;
    let Some(version_id) = task.version_id else {
        return Err(AppError::InvalidInput("搬运任务缺少版本 ID".into()));
    };
    let pool_root = cache::pool_root(db)?;
    let src = resolve_source_root(db, version_id)?;
    let staging = pool_root.join(".staging").join(task.id.to_string());
    std::fs::create_dir_all(extend_path(&staging))?;

    // 优先消费 start_transfer 预扫描的文件清单，仅恢复/重试路径兜底重扫
    let files = match engine.prefetched_files.lock().unwrap().remove(&task.id) {
        Some(cached) => cached,
        None => collect_files(&src)?,
    };
    let total_files = files.len() as i64;
    let total_bytes: i64 = files.iter().map(|(_, s)| *s as i64).sum();

    // 修正 DB 的总量（源可能变化）
    if total_files != task.total_files || total_bytes != task.total_bytes {
        db.with(|conn| {
            conn.execute(
                "UPDATE transfer_tasks SET total_bytes=?1, total_files=?2, updated_at=?3 WHERE id=?4",
                params![total_bytes, total_files, Db::now(), task.id],
            )?;
            Ok(())
        })?;
    }

    let queue = Arc::new(Mutex::new(VecDeque::from(files)));
    let written = Arc::new(AtomicI64::new(0));
    let written_files = Arc::new(AtomicI64::new(0));
    let failed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let done = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..concurrency {
        let q = queue.clone();
        let w = written.clone();
        let wf = written_files.clone();
        let f = failed.clone();
        let d = done.clone();
        let pf = pause.clone();
        let cf = cancel.clone();
        let staging2 = staging.clone();
        let src2 = src.clone();
        handles.push(std::thread::spawn(move || {
            worker_loop(&q, &w, &wf, &f, &pf, &cf, &src2, &staging2);
            d.fetch_add(1, Ordering::SeqCst);
        }));
    }

    // 节流推进度 + 等 worker 结束
    let mut samples: VecDeque<(Instant, i64)> = VecDeque::new();
    loop {
        std::thread::sleep(Duration::from_millis(PROGRESS_INTERVAL_MS));
        let now = Instant::now();
        let cur = written.load(Ordering::SeqCst);
        samples.push_back((now, cur));
        while samples.len() > 2
            && now.duration_since(samples.front().unwrap().0) > Duration::from_secs(10)
        {
            samples.pop_front();
        }
        let speed = speed_bps(&samples, cur);
        let eta = if speed > 0 {
            let remain = total_bytes - cur;
            Some(remain.max(0) / speed.max(1))
        } else {
            None
        };
        emit_progress(
            app,
            TransferProgressEvent {
                task_id: task.id,
                written_bytes: cur,
                total_bytes,
                speed_bps: speed,
                eta_secs: eta,
                status: TransferStatus::Running,
            },
        );
        persist_progress(db, task.id, cur, written_files.load(Ordering::SeqCst));
        if done.load(Ordering::SeqCst) >= concurrency {
            break;
        }
        if cancel.load(Ordering::SeqCst) {
            // 等 worker 退出
            if done.load(Ordering::SeqCst) >= concurrency {
                break;
            }
        }
    }
    for h in handles {
        let _ = h.join();
    }

    // 取消：删 staging + 删任务行
    if cancel.load(Ordering::SeqCst) {
        let _ = std::fs::remove_dir_all(extend_path(&staging));
        db.with(|conn| {
            conn.execute("DELETE FROM transfer_tasks WHERE id=?1", params![task.id])?;
            Ok(())
        })?;
        emit_state(app, None);
        return Ok(());
    }

    // 暂停：保留 staging，状态 paused
    if pause.load(Ordering::SeqCst) {
        db.with(|conn| {
            conn.execute(
                "UPDATE transfer_tasks SET status='paused', updated_at=?1 WHERE id=?2",
                params![Db::now(), task.id],
            )?;
            Ok(())
        })?;
        emit_state(app, task_view(db, task.id));
        return Ok(());
    }

    // 取消的兜底（pause 与 cancel 同时设置时以 cancel 为准，上面已处理）

    // L1 校验
    let failed_list = failed.lock().unwrap().clone();
    let (staging_bytes, staging_files) = cache::sum_tree(&staging)?;
    let expected_files = total_files - failed_list.len() as i64;
    if staging_files != expected_files || staging_bytes != written.load(Ordering::SeqCst).max(0) {
        let msg = format!(
            "校验失败：期望 {expected_files} 个文件 / {} 字节，实际 {staging_files} 个 / {staging_bytes} 字节",
            written.load(Ordering::SeqCst)
        );
        set_error(db, task.id, &msg, Some(&failed_list), None);
        emit_state(app, task_view(db, task.id));
        return Ok(());
    }
    if !failed_list.is_empty() {
        set_error(
            db,
            task.id,
            &format!("{} 个文件搬运失败", failed_list.len()),
            Some(&failed_list),
            None,
        );
        emit_state(app, task_view(db, task.id));
        return Ok(());
    }

    // 落地：目标已存在则报错，不覆盖
    let dest = join_rel(&pool_root, &task.dest_rel);
    if dest.exists() {
        let msg = "目标路径已存在，请先清理缓存池后再试".to_string();
        set_error(db, task.id, &msg, None, None);
        let _ = std::fs::remove_dir_all(extend_path(&staging));
        emit_state(app, task_view(db, task.id));
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(extend_path(parent))?;
    }
    std::fs::rename(extend_path(&staging), extend_path(&dest))?;

    // ---- v2.1：变更组注入 + 初始 mtime 记录 ----
    // 失败则回滚（删掉刚落地的缓存目录与半成品记录），回到「未搬运」状态可重试
    if let Err(e) = post_process(db, app, task.id, version_id, &dest) {
        let _ = std::fs::remove_dir_all(extend_path(&dest));
        clear_alter_state(db, version_id);
        let msg = format!("变更组注入 / 初始记录失败：{e}");
        set_error(db, task.id, &msg, None, None);
        emit_state(app, task_view(db, task.id));
        return Ok(());
    }

    // 写缓存记录 + 任务完成（同一事务）
    let now = Db::now();
    db.with_mut(|conn| {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no, dest_rel,
                size_bytes, file_count, status, created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'ok',?8)
             ON CONFLICT(version_id) DO UPDATE SET
                dest_rel=excluded.dest_rel, size_bytes=excluded.size_bytes,
                file_count=excluded.file_count, status='ok'",
            params![
                task.repository_id,
                task.game_id,
                version_id,
                task.repo_no,
                task.dest_rel,
                total_bytes,
                total_files,
                now
            ],
        )?;
        tx.execute(
            "UPDATE transfer_tasks SET status='done', written_bytes=?1, written_files=?2,
                finished_at=?3, updated_at=?3 WHERE id=?4",
            params![total_bytes, total_files, now, task.id],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task.id));
    Ok(())
}

/// v2.1 后处理：注入变更组 → 记录初始 mtime 基线。每步推一次状态。
fn post_process(
    db: &Db,
    app: Option<&AppHandle>,
    task_id: i64,
    version_id: i64,
    dest: &Path,
) -> AppResult<()> {
    let user_path = crate::alter::load_user_path(db, version_id)?;

    set_stage(db, app, task_id, "inject")?;
    let outcome =
        crate::alter::inject(db, version_id, dest, user_path.as_deref())?;

    // UD 没能注入且 SakuAlter/UD 下有文件 → 绝不静默丢档，直接报错回滚
    if outcome.ud_state != "ok" {
        let ud_dir = crate::anchor::alter_dir(dest).join(crate::anchor::UD_DIR);
        let ud_files = crate::alter::scan_files(&ud_dir, None)?;
        if !ud_files.is_empty() {
            return Err(AppError::UserPathInvalid(format!(
                "用户路径{}，SakuAlter/UD 下 {} 个文件无法注入；请在「配置」里填写用户目录后重试",
                if outcome.ud_state == "unset" {
                    "未配置"
                } else {
                    "不可达"
                },
                ud_files.len()
            )));
        }
    }

    set_stage(db, app, task_id, "baseline")?;
    crate::alter::record_baseline(db, version_id, dest, user_path.as_deref())?;
    Ok(())
}

fn set_stage(db: &Db, app: Option<&AppHandle>, task_id: i64, stage: &str) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET stage=?1, updated_at=?2 WHERE id=?3",
            params![stage, Db::now(), task_id],
        )?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task_id));
    Ok(())
}

fn clear_alter_state(db: &Db, version_id: i64) {
    let _ = db.with(|conn| {
        conn.execute(
            "DELETE FROM alter_files WHERE version_id=?1",
            params![version_id],
        )?;
        conn.execute(
            "DELETE FROM mtime_baseline WHERE version_id=?1",
            params![version_id],
        )?;
        Ok(())
    });
}

fn worker_loop(
    queue: &Arc<Mutex<VecDeque<(String, u64)>>>,
    written: &Arc<AtomicI64>,
    written_files: &Arc<AtomicI64>,
    failed: &Arc<Mutex<Vec<String>>>,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    src: &Path,
    staging: &Path,
) {
    loop {
        if cancel.load(Ordering::SeqCst) || pause.load(Ordering::SeqCst) {
            return;
        }
        let job = {
            let mut q = queue.lock().unwrap();
            q.pop_front()
        };
        let Some((rel, size)) = job else { return };

        let src_path = join_rel(src, &rel);
        let dst_path = join_rel(staging, &rel);

        // 恢复续传：已存在且大小一致则跳过（也要计入进度）
        if let Ok(meta) = std::fs::metadata(extend_path(&dst_path)) {
            if meta.len() == size {
                written.fetch_add(size as i64, Ordering::SeqCst);
                written_files.fetch_add(1, Ordering::SeqCst);
                continue;
            }
        }

        let mut ok = false;
        for attempt in 0..=FILE_RETRY {
            match copy_file(&src_path, &dst_path, written, cancel) {
                Ok(n) if n == size => {
                    ok = true;
                    break;
                }
                Ok(_) => {
                    // 字节数不一致，视为失败（继续重试）
                }
                Err(_) => {}
            }
            if attempt < FILE_RETRY {
                std::thread::sleep(Duration::from_millis(200 * (attempt as u64 + 1)));
            }
        }
        if ok {
            written_files.fetch_add(1, Ordering::SeqCst);
        } else {
            failed.lock().unwrap().push(rel.clone());
        }
    }
}

fn copy_file(
    src: &Path,
    dst: &Path,
    written: &Arc<AtomicI64>,
    cancel: &Arc<AtomicBool>,
) -> std::io::Result<u64> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(extend_path(parent))?;
    }
    let mut r = File::open(extend_path(src))?;
    let mut w = File::create(extend_path(dst))?;
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])?;
        total += n as u64;
        written.fetch_add(n as i64, Ordering::SeqCst);
    }
    w.flush()?;
    Ok(total)
}

fn speed_bps(samples: &VecDeque<(Instant, i64)>, current: i64) -> i64 {
    let Some((t0, b0)) = samples.front() else {
        return 0;
    };
    let Some((t1, _)) = samples.back() else {
        return 0;
    };
    let dt = t1.duration_since(*t0).as_secs_f64();
    if dt <= 0.0 {
        return 0;
    }
    ((current - b0) as f64 / dt) as i64
}

fn collect_files(root: &Path) -> AppResult<Vec<(String, u64)>> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        for entry in std::fs::read_dir(extend_path(&dir))? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            // v0.8.0：内部临时目录（.SakuMoving_*）不进入搬运文件清单
            if name.to_ascii_lowercase().starts_with(".sakumoving_") {
                continue;
            }
            let meta = entry.metadata()?;
            let rel_path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if meta.is_dir() {
                stack.push((entry.path(), rel_path));
            } else {
                out.push((rel_path, meta.len()));
            }
        }
    }
    Ok(out)
}

pub(crate) fn emit_task_state(app: Option<&AppHandle>, db: &Db, task_id: i64) {
    emit_state(app, task_view(db, task_id));
}

fn emit_state(app: Option<&AppHandle>, view: Option<TransferTaskView>) {
    if let Some(a) = app {
        let _ = a.emit("transfer://state", view);
        crate::tray::refresh_tray_status(a);
    }
}

fn emit_progress(app: Option<&AppHandle>, ev: TransferProgressEvent) {
    if let Some(a) = app {
        let _ = a.emit("transfer://progress", ev);
        crate::tray::refresh_tray_status(a);
    }
}

fn persist_progress(db: &Db, task_id: i64, written: i64, files: i64) {
    let _ = db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET written_bytes=?1, written_files=?2, updated_at=?3 WHERE id=?4",
            params![written, files, Db::now(), task_id],
        )?;
        Ok(())
    });
}

fn set_error(
    db: &Db,
    task_id: i64,
    msg: &str,
    failed: Option<&[String]>,
    details: Option<&[FailedFileDetail]>,
) {
    let failed_json = failed.map(|f| serde_json::to_string(f).unwrap_or_default());
    let details_json = details.map(|d| serde_json::to_string(d).unwrap_or_default());
    let _ = db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='error', error_message=?1, failed_files=?2,
                failed_details=?3, updated_at=?4 WHERE id=?5",
            params![msg, failed_json, details_json, Db::now(), task_id],
        )?;
        Ok(())
    });
    if let Some(d) = details.filter(|d| !d.is_empty()) {
        crate::logger::error(
            "transfer",
            &format!(
                "任务失败 task_id={task_id} err={msg} | {}",
                hdd_writer::format_verify_log_details(d, 20)
            ),
        );
    } else if let Some(f) = failed.filter(|f| !f.is_empty()) {
        let preview: Vec<&str> = f.iter().take(20).map(|s| s.as_str()).collect();
        let suffix = if f.len() > 20 {
            format!(" ... (共 {} 项)", f.len())
        } else {
            String::new()
        };
        crate::logger::error(
            "transfer",
            &format!(
                "任务失败 task_id={task_id} err={msg} | failed={}{}",
                preview.join(", "),
                suffix
            ),
        );
    } else {
        crate::logger::error("transfer", &format!("任务失败 task_id={task_id} err={msg}"));
    }
}

/// v2.1：版本层根定位（锚点优先）。封装成一处，便于后续换定位策略。
fn resolve_source_root(db: &Db, version_id: i64) -> AppResult<PathBuf> {
    crate::anchor::resolve_version_root(db, version_id)
}

pub fn resolve_repo_root(db: &Db, repository_id: i64) -> AppResult<PathBuf> {
    let templates: Vec<String> = db.with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT path_template FROM repository_locators WHERE repository_id=?1
             ORDER BY CASE kind WHEN 'drive' THEN 0 WHEN 'ip' THEN 1 ELSE 2 END",
        )?;
        let it = stmt.query_map(params![repository_id], |r| r.get::<_, String>(0))?;
        Ok(it.filter_map(|r| r.ok()).collect())
    })?;
    for t in templates {
        let p = Path::new(&t);
        if p.exists() {
            return Ok(p.to_path_buf());
        }
    }
    Err(AppError::RepositoryUnreachable)
}

// ---------------------------------------------------------------------------
// v0.8.0：SSD → HDD 入库（archive）任务
// ---------------------------------------------------------------------------

/// 阶段推进结果：Continue = 进入下一阶段；Stop = 已落库终态 / 暂停 / 取消（线程结束）
enum StageResult {
    Continue,
    Stop,
}

fn last_segment(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

/// 入库暂存根：`<target_repo_root>/.SakuMoving_<task_id>_<game_dir>`
fn archive_staging_root(target_root: &Path, task_id: i64, source_rel: &str) -> PathBuf {
    target_root.join(format!(
        ".SakuMoving_{}_{}",
        task_id,
        last_segment(source_rel)
    ))
}

/// 落位计划文件：`<target_repo_root>/.SakuMoving_<task_id>.plan.json`
/// （保证 committing 阶段崩溃恢复 / 失败重试沿用同一套目录名与重名后缀）
fn archive_plan_file(target_root: &Path, task_id: i64) -> PathBuf {
    target_root.join(format!(".SakuMoving_{}.plan.json", task_id))
}

/// 清理任务在目标仓库留下的 `.SakuMoving_<task_id>_*` 暂存与计划文件。
fn cleanup_archive_staging(target_root: &Path, task_id: i64) {
    let prefixes = [
        format!(".sakumoving_{}_", task_id),
        format!(".sakumoving_{}.plan.json", task_id),
    ];
    let rd = match std::fs::read_dir(extend_path(target_root)) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if prefixes.iter().any(|p| name.starts_with(p)) {
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(extend_path(&path));
            } else {
                let _ = std::fs::remove_file(extend_path(&path));
            }
        }
    }
}

fn archive_read_plan(path: &Path) -> AppResult<ArchivePlacement> {
    let bytes = std::fs::read(extend_path(path))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| AppError::Internal(format!("入库落位计划解析失败：{e}")))
}

/// 与 `hdd_writer` 一致的源文件枚举（跳过符号链接 / junction 与 `.SakuMoving_*`）
fn archive_is_reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn archive_collect_files(root: &Path) -> AppResult<Vec<(String, u64)>> {
    if !extend_path(root).is_dir() {
        return Err(AppError::InvalidInput(format!(
            "源目录不存在或不可读：{}",
            root.display()
        )));
    }
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in std::fs::read_dir(extend_path(&dir))? {
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if archive_is_reparse(&meta) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.to_ascii_lowercase().starts_with(".sakumoving_") {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if meta.is_dir() {
                stack.push((entry.path(), rel));
            } else {
                out.push((rel, meta.len()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// 从 SSD 源目录重建全量清单（Blake3 源哈希），供校验阶段 / 重试路径复用。
fn archive_source_manifest(root: &Path) -> AppResult<Vec<hdd_writer::CopiedFile>> {
    let files = archive_collect_files(root)?;
    let mut out = Vec::with_capacity(files.len());
    let mut buf = vec![0u8; CHUNK];
    for (rel, _) in files {
        let p = join_rel(root, &rel);
        let mut f = File::open(extend_path(&p))?;
        let mut hasher = blake3::Hasher::new();
        let mut size = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            size += n as u64;
        }
        out.push(hdd_writer::CopiedFile {
            rel_path: rel,
            size_bytes: size,
            src_hash: hasher.finalize().to_hex().to_string(),
        });
    }
    Ok(out)
}

/// 入库入队：再次执行静态预检，通过后写入 `direction='archive'` 任务行。
pub fn start_archive_game(
    engine: &TransferEngine,
    play: &PlayMonitor,
    game_id: i64,
    target_repo_id: i64,
    cleanup_mode: &str,
    keep_version_id: Option<i64>,
) -> AppResult<i64> {
    let db = &engine.db;
    if cleanup_mode != "delete" && cleanup_mode != "move_to_cache" {
        return Err(AppError::InvalidInput("源端清理方式无效".into()));
    }
    let pre = commands::preflight_archive_game_impl(
        db,
        play,
        game_id,
        target_repo_id,
        keep_version_id,
    )?;
    if !pre.can_start {
        return Err(AppError::InvalidInput(
            pre.block_reason
                .unwrap_or_else(|| "入库预检未通过".to_string()),
        ));
    }
    let keep_version_id = if cleanup_mode == "move_to_cache" {
        let kid = keep_version_id.ok_or_else(|| {
            AppError::InvalidInput("移入缓存池必须指定要保留入池的版本".into())
        })?;
        if !pre.versions.iter().any(|v| v.version_id == kid) {
            return Err(AppError::InvalidInput("所选保留版本不属于该游戏".into()));
        }
        if !pre.can_move_to_cache {
            return Err(AppError::InvalidInput(
                pre.cache_disabled_reason.unwrap_or_else(|| {
                    "缓存池容量不足或未配置，无法移入缓存池".to_string()
                }),
            ));
        }
        Some(kid)
    } else {
        None
    };

    let src_game = db.with(|conn| {
        conn.query_row(
            "SELECT repository_id, relative_path FROM games WHERE id=?1",
            params![game_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
        .ok_or(AppError::GameNotFound(game_id))
    })?;
    let (src_repo_id, source_rel) = src_game;
    let src_root = resolve_repo_root(db, src_repo_id)?;
    let src_dir = join_rel(&src_root, &source_rel);
    let files = archive_collect_files(&src_dir)?;
    let total_files = files.len() as i64;
    let total_bytes: i64 = files.iter().map(|(_, s)| *s as i64).sum();
    let placement = commands::plan_archive_placement(db, game_id, target_repo_id)?;
    let target_slot: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COALESCE(cache_slot, id) FROM repositories WHERE id=?1",
            params![target_repo_id],
            |r| r.get::<_, i64>(0),
        )?)
    })?;

    let inserted = db.with(|conn| {
        conn.execute(
            "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                direction, stage, status, created_at, updated_at, target_repository_id,
                cleanup_mode, keep_version_id)
             VALUES(?1,?2,NULL,?3,?4,?5,?6,?7,0,0,1,'archive','writing','queued',?8,?8,?9,?10,?11)",
            params![
                src_repo_id,
                game_id,
                cache::repo_no(target_slot),
                source_rel,
                placement.target_game_rel,
                total_bytes,
                total_files,
                Db::now(),
                target_repo_id,
                cleanup_mode,
                keep_version_id
            ],
        )?;
        Ok(conn.last_insert_rowid())
    });
    let task_id = match inserted {
        Ok(id) => id,
        Err(e) => {
            if e.to_string().contains("UNIQUE constraint failed") {
                return Err(AppError::TransferBusy);
            }
            return Err(e);
        }
    };
    engine.notify();
    Ok(task_id)
}

fn run_archive_task(
    engine: &TransferEngine,
    app: &AppHandle,
    task: &TaskRow,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
) -> AppResult<()> {
    let meta_root = crate::metadata::saku_meta_root()?;
    run_archive_task_in(engine, Some(app), task, pause, cancel, &meta_root)
}

/// 入库任务状态机（`_in` 便于单测注入 SakuMeta 根目录）：
/// writing（串行写入）→ verifying（全量校验 / 仅重试失败文件）→
/// committing（升格 / 原子落位 / 切库）→ cleaning（删源二选一）→ done。
pub(crate) fn run_archive_task_in(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &TaskRow,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    meta_root: &Path,
) -> AppResult<()> {
    let db = &engine.db;
    let mut cur = task.clone();
    let mut current = cur
        .stage
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "writing".to_string());
    let mut manifest: Option<Vec<hdd_writer::CopiedFile>> = None;

    loop {
        let step: AppResult<StageResult> = match current.as_str() {
            "writing" => archive_stage_writing(engine, app, &cur, pause, cancel, &mut manifest),
            "verifying" => archive_stage_verifying(engine, app, &cur, pause, cancel, &mut manifest),
            "committing" => archive_stage_committing(engine, app, &mut cur, meta_root),
            "cleaning" => archive_stage_cleaning(engine, app, &cur),
            "done" => return Ok(()),
            other => Err(AppError::InvalidInput(format!(
                "未知的入库阶段：{other}"
            ))),
        };
        match step {
            Ok(StageResult::Continue) => {
                current = match current.as_str() {
                    "writing" => "verifying".to_string(),
                    "verifying" => "committing".to_string(),
                    "committing" => "cleaning".to_string(),
                    "cleaning" => "done".to_string(),
                    other => other.to_string(),
                };
            }
            Ok(StageResult::Stop) => return Ok(()),
            Err(e) => {
                set_error(db, cur.id, &e.to_string(), None, None);
                emit_state(app, task_view(db, cur.id));
                return Ok(());
            }
        }
    }
}

fn archive_mark_paused(
    db: &Db,
    app: Option<&AppHandle>,
    task_id: i64,
    msg: Option<&str>,
) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='paused', error_message=?1, updated_at=?2 WHERE id=?3",
            params![msg, Db::now(), task_id],
        )?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task_id));
    Ok(())
}

fn archive_mark_cancelled(db: &Db, app: Option<&AppHandle>, task_id: i64) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='cancelled', error_message=NULL, updated_at=?1 WHERE id=?2",
            params![Db::now(), task_id],
        )?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task_id));
    Ok(())
}

fn archive_mark_done(
    db: &Db,
    app: Option<&AppHandle>,
    task_id: i64,
    warning: Option<&str>,
) -> AppResult<()> {
    let now = Db::now();
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='done', stage='done', finished_at=?1, updated_at=?1,
                warning_message=?2, error_message=NULL, failed_files=NULL, failed_details=NULL WHERE id=?3",
            params![now, warning, task_id],
        )?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task_id));
    Ok(())
}

fn archive_stage_writing(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &TaskRow,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    manifest_out: &mut Option<Vec<hdd_writer::CopiedFile>>,
) -> AppResult<StageResult> {
    let db = &engine.db;
    let target_repo_id = task
        .target_repository_id
        .ok_or_else(|| AppError::InvalidInput("入库任务缺少目标仓库".into()))?;
    let target_root = resolve_repo_root(db, target_repo_id)?;
    let src_root = resolve_repo_root(db, task.repository_id)?;
    let src_game = join_rel(&src_root, &task.source_rel);
    if !extend_path(&src_game).is_dir() {
        return Err(AppError::InvalidInput(format!(
            "SSD 源游戏目录不存在：{}",
            src_game.display()
        )));
    }
    let staging = archive_staging_root(&target_root, task.id, &task.source_rel);
    // 首次 / 暂停恢复都从干净暂存开始（源目录不受影响）
    if extend_path(&staging).exists() {
        let _ = std::fs::remove_dir_all(extend_path(&staging));
    }
    let _ = std::fs::remove_file(extend_path(&archive_plan_file(&target_root, task.id)));

    let files = archive_collect_files(&src_game)?;
    let total_files = files.len() as i64;
    let total_bytes: i64 = files.iter().map(|(_, s)| *s as i64).sum();
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET stage='writing', total_bytes=?1, total_files=?2,
                written_bytes=0, written_files=0, error_message=NULL, failed_files=NULL,
                failed_details=NULL, updated_at=?3 WHERE id=?4",
            params![total_bytes, total_files, Db::now(), task.id],
        )?;
        Ok(())
    })?;
    emit_state(app, task_view(db, task.id));

    let opts = hdd_writer::WriteOptions::default();
    let mut samples: VecDeque<(Instant, i64)> = VecDeque::new();
    let mut last_emit = Instant::now() - Duration::from_millis(PROGRESS_INTERVAL_MS * 2);
    let mut on_progress = |p: hdd_writer::WriteProgress| {
        let now = Instant::now();
        if now.duration_since(last_emit) < Duration::from_millis(PROGRESS_INTERVAL_MS) {
            return;
        }
        last_emit = now;
        let cur = p.written_bytes as i64;
        samples.push_back((now, cur));
        while samples.len() > 2
            && now.duration_since(samples.front().unwrap().0) > Duration::from_secs(10)
        {
            samples.pop_front();
        }
        let speed = speed_bps(&samples, cur);
        let eta = if speed > 0 {
            Some(((p.total_bytes as i64) - cur).max(0) / speed.max(1))
        } else {
            None
        };
        emit_progress(
            app,
            TransferProgressEvent {
                task_id: task.id,
                written_bytes: cur,
                total_bytes: p.total_bytes as i64,
                speed_bps: speed,
                eta_secs: eta,
                status: TransferStatus::Running,
            },
        );
        persist_progress(db, task.id, cur, p.written_files as i64);
    };

    let outcome = hdd_writer::copy_tree_serial(
        &src_game,
        &staging,
        &opts,
        &mut on_progress,
        Some(Arc::clone(pause)),
        Some(Arc::clone(cancel)),
    );

    match outcome {
        Ok(hdd_writer::CopyOutcome::Completed(files)) => {
            persist_progress(db, task.id, total_bytes, total_files);
            emit_progress(
                app,
                TransferProgressEvent {
                    task_id: task.id,
                    written_bytes: total_bytes,
                    total_bytes,
                    speed_bps: 0,
                    eta_secs: Some(0),
                    status: TransferStatus::Running,
                },
            );
            *manifest_out = Some(files);
            set_stage(db, app, task.id, "verifying")?;
            Ok(StageResult::Continue)
        }
        Ok(hdd_writer::CopyOutcome::Paused(_)) => {
            archive_mark_paused(db, app, task.id, None)?;
            Ok(StageResult::Stop)
        }
        Ok(hdd_writer::CopyOutcome::Cancelled(_)) => {
            cleanup_archive_staging(&target_root, task.id);
            archive_mark_cancelled(db, app, task.id)?;
            Ok(StageResult::Stop)
        }
        Err(e) => {
            if let AppError::Io(ioe) = &e {
                if hdd_writer::is_out_of_space(ioe) {
                    archive_mark_paused(
                        db,
                        app,
                        task.id,
                        Some("目标仓库可用空间不足，任务已暂停；请清理空间后恢复"),
                    )?;
                    return Ok(StageResult::Stop);
                }
            }
            Err(e)
        }
    }
}

fn archive_stage_verifying(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &TaskRow,
    pause: &Arc<AtomicBool>,
    cancel: &Arc<AtomicBool>,
    manifest: &mut Option<Vec<hdd_writer::CopiedFile>>,
) -> AppResult<StageResult> {
    let db = &engine.db;
    let target_repo_id = task
        .target_repository_id
        .ok_or_else(|| AppError::InvalidInput("入库任务缺少目标仓库".into()))?;
    let target_root = resolve_repo_root(db, target_repo_id)?;
    let src_root = resolve_repo_root(db, task.repository_id)?;
    let src_game = join_rel(&src_root, &task.source_rel);
    let staging = archive_staging_root(&target_root, task.id, &task.source_rel);

    if cancel.load(Ordering::SeqCst) {
        cleanup_archive_staging(&target_root, task.id);
        archive_mark_cancelled(db, app, task.id)?;
        return Ok(StageResult::Stop);
    }
    if !extend_path(&staging).is_dir() {
        return Err(AppError::InvalidInput(
            "入库暂存目录不存在，无法校验；请放弃该任务后重新发起入库".into(),
        ));
    }

    let (failed, prev_details): (Vec<String>, Vec<FailedFileDetail>) = db
        .with(|conn| {
            let row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT failed_files, failed_details FROM transfer_tasks WHERE id=?1",
                    params![task.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (f_json, d_json) = row.unwrap_or((None, None));
            let f = f_json
                .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                .unwrap_or_default();
            let d = d_json
                .and_then(|s| serde_json::from_str::<Vec<FailedFileDetail>>(&s).ok())
                .unwrap_or_default();
            Ok((f, d))
        })
        .unwrap_or_default();

    if manifest.is_none() {
        *manifest = Some(archive_source_manifest(&src_game)?);
    }

    // 多余文件无法从源重传，重试前先从暂存区清理并从重传清单中剔除
    let mut extra_paths: HashSet<String> = HashSet::new();
    for d in &prev_details {
        if d.reason == VerifyFailureReason::UnexpectedExtra {
            let p = join_rel(&staging, &d.path);
            let _ = std::fs::remove_file(extend_path(&p));
            extra_paths.insert(d.path.clone());
        }
    }
    let retry_targets: Vec<String> = failed
        .into_iter()
        .filter(|p| !extra_paths.contains(p))
        .collect();

    if !retry_targets.is_empty() {
        let mut noop = |_p: hdd_writer::WriteProgress| {};
        let outcome = hdd_writer::retry_failed_files(
            &src_game,
            &staging,
            &retry_targets,
            &hdd_writer::WriteOptions::default(),
            &mut noop,
            Some(Arc::clone(pause)),
            Some(Arc::clone(cancel)),
        )?;
        match outcome {
            hdd_writer::CopyOutcome::Completed(_) => {
                db.with(|conn| {
                    conn.execute(
                        "UPDATE transfer_tasks SET failed_files=NULL, failed_details=NULL, error_message=NULL, updated_at=?1 WHERE id=?2",
                        params![Db::now(), task.id],
                    )?;
                    Ok(())
                })?;
            }
            hdd_writer::CopyOutcome::Paused(_) => {
                archive_mark_paused(db, app, task.id, None)?;
                return Ok(StageResult::Stop);
            }
            hdd_writer::CopyOutcome::Cancelled(_) => {
                cleanup_archive_staging(&target_root, task.id);
                archive_mark_cancelled(db, app, task.id)?;
                return Ok(StageResult::Stop);
            }
        }
    }

    if cancel.load(Ordering::SeqCst) {
        cleanup_archive_staging(&target_root, task.id);
        archive_mark_cancelled(db, app, task.id)?;
        return Ok(StageResult::Stop);
    }

    let manifest_ref = manifest.as_ref().expect("manifest ready");
    match hdd_writer::verify_tree_full(&staging, manifest_ref, None) {
        Ok(()) => {
            db.with(|conn| {
                conn.execute(
                    "UPDATE transfer_tasks SET failed_files=NULL, failed_details=NULL, error_message=NULL, updated_at=?1 WHERE id=?2",
                    params![Db::now(), task.id],
                )?;
                Ok(())
            })?;
            set_stage(db, app, task.id, "committing")?;
            Ok(StageResult::Continue)
        }
        Err(AppError::VerifyMismatch {
            failed_files,
            failed_details,
        }) => {
            let msg = hdd_writer::summarize_verify_failures(&failed_details);
            set_error(db, task.id, &msg, Some(&failed_files), Some(&failed_details));
            emit_state(app, task_view(db, task.id));
            Ok(StageResult::Stop)
        }
        Err(e) => {
            set_error(db, task.id, &e.to_string(), None, None);
            emit_state(app, task_view(db, task.id));
            Ok(StageResult::Stop)
        }
    }
}

/// 提交失败时把已改名到正式位置的版本目录搬回暂存（保留重试现场）
fn archive_restore_moves(
    target_root: &Path,
    task_id: i64,
    source_rel: &str,
    placement: &ArchivePlacement,
) {
    let staging_root = archive_staging_root(target_root, task_id, source_rel);
    for pv in placement.versions.iter().rev() {
        let src_stage = match &pv.source_staging_subdir {
            None => staging_root.clone(),
            Some(sub) => staging_root.join(sub),
        };
        let dst = join_rel(target_root, &pv.new_version_rel);
        if extend_path(&src_stage).exists() || !extend_path(&dst).exists() {
            continue;
        }
        if let Some(parent) = src_stage.parent() {
            let _ = std::fs::create_dir_all(extend_path(parent));
        }
        let _ = std::fs::rename(extend_path(&dst), extend_path(&src_stage));
    }
    if !placement.is_merge {
        // 无冲突新建的游戏目录若在回滚后为空，顺手移除（避免留下空壳目录被扫描）
        let gdir = join_rel(target_root, &placement.target_game_rel);
        let _ = std::fs::remove_dir(extend_path(&gdir));
    }
}

fn archive_stage_committing(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &mut TaskRow,
    meta_root: &Path,
) -> AppResult<StageResult> {
    let db = &engine.db;
    let target_repo_id = task
        .target_repository_id
        .ok_or_else(|| AppError::InvalidInput("入库任务缺少目标仓库".into()))?;
    let target_root = resolve_repo_root(db, target_repo_id)?;

    // 提交完成判定：源游戏行已删除（归并）或已换到目标仓库（无冲突）
    let game_repo: Option<i64> = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT repository_id FROM games WHERE id=?1",
                params![task.game_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    })?;
    let already_committed = match game_repo {
        Some(repo) => repo != task.repository_id,
        None => true,
    };

    if !already_committed {
        let plan_path = archive_plan_file(&target_root, task.id);
        let had_plan = extend_path(&plan_path).is_file();
        let mut placement = if had_plan {
            archive_read_plan(&plan_path)?
        } else {
            commands::plan_archive_placement(db, task.game_id, target_repo_id)?
        };
        if let Some(tid) = placement.target_game_id {
            let layout: Option<String> = db.with(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT layout FROM games WHERE id=?1",
                        params![tid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?)
            })?;
            if layout.as_deref() == Some("compact") {
                commands::promote_compact_target_game(db, tid)?;
                if !had_plan {
                    placement =
                        commands::plan_archive_placement(db, task.game_id, target_repo_id)?;
                }
            }
        }
        if !had_plan {
            let bytes = serde_json::to_vec(&placement)
                .map_err(|e| AppError::Internal(format!("入库落位计划序列化失败：{e}")))?;
            std::fs::write(extend_path(&plan_path), bytes)?;
        }

        let staging_root = archive_staging_root(&target_root, task.id, &task.source_rel);
        let mut move_err: Option<AppError> = None;
        for pv in &placement.versions {
            let src_stage = match &pv.source_staging_subdir {
                None => staging_root.clone(),
                Some(sub) => staging_root.join(sub),
            };
            let dst = join_rel(&target_root, &pv.new_version_rel);
            let src_exists = extend_path(&src_stage).exists();
            let dst_exists = extend_path(&dst).exists();
            match (src_exists, dst_exists) {
                (true, true) => {
                    move_err = Some(AppError::InvalidInput(format!(
                        "入库目标位置已存在，无法落位：{}",
                        dst.display()
                    )));
                    break;
                }
                (false, false) => {
                    move_err = Some(AppError::InvalidInput(format!(
                        "入库暂存目录缺失：{}",
                        src_stage.display()
                    )));
                    break;
                }
                (true, false) => {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(extend_path(parent))?;
                    }
                    if let Err(e) =
                        std::fs::rename(extend_path(&src_stage), extend_path(&dst))
                    {
                        move_err = Some(AppError::Io(e));
                        break;
                    }
                }
                (false, true) => {}
            }
        }
        if let Some(e) = move_err {
            archive_restore_moves(&target_root, task.id, &task.source_rel, &placement);
            return Err(e);
        }
        if extend_path(&staging_root).exists() {
            let _ = std::fs::remove_dir_all(extend_path(&staging_root));
        }
        if let Err(e) = commands::commit_archive_to_db_and_meta_in(
            db,
            task.game_id,
            target_repo_id,
            &placement,
            meta_root,
        ) {
            archive_restore_moves(&target_root, task.id, &task.source_rel, &placement);
            return Err(e);
        }
    }

    // 归并提交会把任务行改挂到目标游戏
    if let Some(fresh) = load_task(db, task.id)? {
        *task = fresh;
    }
    set_stage(db, app, task.id, "cleaning")?;
    Ok(StageResult::Continue)
}

fn tolerant_remove_dir_all(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(extend_path(path)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn volume_key(p: &Path) -> String {
    match p.components().next() {
        Some(std::path::Component::Prefix(pref)) => {
            pref.as_os_str().to_string_lossy().to_lowercase()
        }
        Some(std::path::Component::RootDir) => "/".to_string(),
        _ => String::new(),
    }
}

/// SSD 源与缓存池是否同卷（同卷直接 rename 零拷贝，跨卷走拷贝 → 校验 → 删源）
fn same_volume(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(extend_path(a))
        .ok()
        .unwrap_or_else(|| a.to_path_buf());
    let cb = std::fs::canonicalize(extend_path(b))
        .ok()
        .or_else(|| {
            b.parent()
                .and_then(|p| std::fs::canonicalize(extend_path(p)).ok())
        })
        .unwrap_or_else(|| b.to_path_buf());
    let ka = volume_key(&ca);
    let kb = volume_key(&cb);
    !ka.is_empty() && ka == kb
}

fn archive_mark_source_not_cleaned() -> Option<String> {
    Some("已成功入库至 HDD，SSD 原目录因被占用未完全删除，请手动清理".to_string())
}

fn archive_stage_cleaning(
    engine: &TransferEngine,
    app: Option<&AppHandle>,
    task: &TaskRow,
) -> AppResult<StageResult> {
    let db = &engine.db;
    let target_repo_id = task
        .target_repository_id
        .ok_or_else(|| AppError::InvalidInput("入库任务缺少目标仓库".into()))?;
    let target_root = resolve_repo_root(db, target_repo_id)?;
    let src_root = resolve_repo_root(db, task.repository_id)?;
    let src_game = join_rel(&src_root, &task.source_rel);

    let mut warning: Option<String> = None;
    match task.cleanup_mode.as_deref() {
        Some("delete") => {
            if tolerant_remove_dir_all(&src_game).is_err() {
                warning = archive_mark_source_not_cleaned();
            }
        }
        Some("move_to_cache") => {
            warning = archive_move_selected_to_cache(db, task, &target_root, &src_game)?;
        }
        other => {
            return Err(AppError::InvalidInput(format!(
                "未知的源端清理方式：{}",
                other.unwrap_or("<空>")
            )))
        }
    }

    cleanup_archive_staging(&target_root, task.id);
    archive_mark_done(db, app, task.id, warning.as_deref())?;
    Ok(StageResult::Stop)
}

/// 选定版本移入缓存池并清理 SSD 源其余部分；返回非致命警告。
fn archive_move_selected_to_cache(
    db: &Db,
    task: &TaskRow,
    target_root: &Path,
    src_game: &Path,
) -> AppResult<Option<String>> {
    let keep_version_id = task.keep_version_id.ok_or_else(|| {
        AppError::InvalidInput("入库任务缺少保留版本，无法移入缓存池".into())
    })?;
    let target_repo_id = task
        .target_repository_id
        .ok_or_else(|| AppError::InvalidInput("入库任务缺少目标仓库".into()))?;
    let placement = archive_read_plan(&archive_plan_file(target_root, task.id))?;
    let pv = placement
        .versions
        .iter()
        .find(|v| v.version_id == keep_version_id)
        .ok_or_else(|| AppError::InvalidInput("保留版本不在入库落位计划中".into()))?;

    let (game_repo_id, game_rel) = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT repository_id, relative_path FROM games WHERE id=?1",
                params![task.game_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?)
    })?
    .ok_or(AppError::GameNotFound(task.game_id))?;
    if game_repo_id != target_repo_id {
        return Err(AppError::InvalidInput(
            "入库提交尚未完成，无法移入缓存池".into(),
        ));
    }
    let version_rel: String = db.with(|conn| {
        Ok(conn
            .query_row(
                "SELECT relative_path FROM game_versions WHERE id=?1",
                params![keep_version_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    })?
    .ok_or(AppError::VersionNotFound(keep_version_id))?;
    let slot: i64 = db.with(|conn| {
        Ok(conn.query_row(
            "SELECT COALESCE(cache_slot, id) FROM repositories WHERE id=?1",
            params![target_repo_id],
            |r| r.get::<_, i64>(0),
        )?)
    })?;
    let repo_no = cache::repo_no(slot);
    let dest_rel = format!(
        "{}/{}/{}",
        repo_no,
        last_segment(&game_rel),
        last_segment(&version_rel)
    );
    let pool = cache::pool_root(db)?;
    let cache_dest = join_rel(&pool, &dest_rel);
    let src_kept = match &pv.source_staging_subdir {
        None => src_game.to_path_buf(),
        Some(sub) => src_game.join(sub),
    };

    // 缓存落点只通过原子 rename 出现：存在即视为前次移入已完成（崩溃恢复安全）
    if !extend_path(&cache_dest).is_dir() {
        if !extend_path(&src_kept).is_dir() {
            return Err(AppError::InvalidInput(format!(
                "找不到待入池的 SSD 版本目录：{}",
                src_kept.display()
            )));
        }
        if let Some(parent) = cache_dest.parent() {
            std::fs::create_dir_all(extend_path(parent))?;
        }
        if same_volume(&src_kept, &cache_dest) {
            std::fs::rename(extend_path(&src_kept), extend_path(&cache_dest))?;
        } else {
            let temp_dest = join_rel(&pool, &format!(".SakuMoving_{}_cachetmp", task.id));
            if extend_path(&temp_dest).exists() {
                let _ = std::fs::remove_dir_all(extend_path(&temp_dest));
            }
            let opts = hdd_writer::WriteOptions::default();
            let mut noop = |_p: hdd_writer::WriteProgress| {};
            let outcome = hdd_writer::copy_tree_serial(
                &src_kept,
                &temp_dest,
                &opts,
                &mut noop,
                None,
                None,
            )?;
            let completed = outcome.is_completed();
            let files = outcome.files();
            if !completed {
                let _ = std::fs::remove_dir_all(extend_path(&temp_dest));
                return Err(AppError::Internal(
                    "移入缓存池的拷贝被中断，请重试".into(),
                ));
            }
            if let Err(e) = hdd_writer::verify_tree_full(&temp_dest, &files, None) {
                let _ = std::fs::remove_dir_all(extend_path(&temp_dest));
                return Err(AppError::Internal(format!(
                    "移入缓存池后校验失败，SSD 源保留：{e}"
                )));
            }
            if let Err(e) = std::fs::rename(extend_path(&temp_dest), extend_path(&cache_dest)) {
                let _ = std::fs::remove_dir_all(extend_path(&temp_dest));
                return Err(AppError::Io(e));
            }
        }
    }

    let (size_bytes, file_count) = cache::sum_tree(&cache_dest)?;
    let now = Db::now();
    db.with(|conn| {
        conn.execute(
            "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no, dest_rel,
                size_bytes, file_count, status, created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'ok',?8)
             ON CONFLICT(version_id) DO UPDATE SET
                repository_id=excluded.repository_id, game_id=excluded.game_id,
                repo_no=excluded.repo_no, dest_rel=excluded.dest_rel,
                size_bytes=excluded.size_bytes, file_count=excluded.file_count,
                status='ok'",
            params![
                target_repo_id,
                task.game_id,
                keep_version_id,
                repo_no,
                dest_rel,
                size_bytes,
                file_count,
                now
            ],
        )?;
        Ok(())
    })?;
    let user_path = crate::alter::load_user_path(db, keep_version_id)?;
    crate::alter::record_baseline(db, keep_version_id, &cache_dest, user_path.as_deref())?;

    // 清理 SSD 源目录的其余内容（保留版本已移走 / 已拷贝）
    let mut warning = None;
    if extend_path(src_game).exists() && tolerant_remove_dir_all(src_game).is_err() {
        warning = archive_mark_source_not_cleaned();
    }
    Ok(warning)
}

// ---------------------------------------------------------------------------
// 视图 / 状态操作 / 恢复
// ---------------------------------------------------------------------------

const TASK_VIEW_SELECT: &str = "SELECT t.id, t.repository_id, t.game_id, t.version_id, t.repo_no, g.display_name,
        v.version_label, t.total_bytes, t.written_bytes, t.total_files,
        t.written_files, t.status, t.error_message, t.failed_files, t.direction, t.stage,
        t.concurrency, t.target_repository_id, t.cleanup_mode, t.keep_version_id, t.warning_message,
        t.keep_cache, t.failed_details
 FROM transfer_tasks t
 JOIN games g ON g.id = t.game_id
 LEFT JOIN game_versions v ON v.id = t.version_id";

/// archive 任务 version_id 恒为 NULL；LEFT JOIN 后版本标签缺失时回退为「整游戏入库」/ 游戏名
fn task_view_from_row(r: &Row<'_>) -> rusqlite::Result<TransferTaskView> {
    let status: String = r.get(11)?;
    let failed_json: Option<String> = r.get(13)?;
    let failed_details_json: Option<String> = r.get(22)?;
    let direction: String = r.get(14)?;
    let game_name: String = r.get(5)?;
    let label: Option<String> = r.get(6)?;
    let version_label = label.unwrap_or_else(|| {
        if direction == "archive" {
            "整游戏入库".to_string()
        } else {
            game_name.clone()
        }
    });
    Ok(TransferTaskView {
        task_id: r.get(0)?,
        repository_id: r.get(1)?,
        game_id: r.get(2)?,
        version_id: r.get(3)?,
        repo_no: r.get(4)?,
        game_name,
        version_label,
        direction,
        stage: r.get(15)?,
        concurrency: r.get(16)?,
        total_bytes: r.get(7)?,
        written_bytes: r.get(8)?,
        total_files: r.get(9)?,
        written_files: r.get(10)?,
        status: TransferStatus::parse(&status).unwrap_or(TransferStatus::Queued),
        speed_bps: 0,
        eta_secs: None,
        error: r.get(12)?,
        failed_files: failed_json
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default(),
        failed_details: failed_details_json
            .and_then(|s| serde_json::from_str::<Vec<FailedFileDetail>>(&s).ok())
            .unwrap_or_default(),
        target_repository_id: r.get(17)?,
        cleanup_mode: r.get(18)?,
        keep_version_id: r.get(19)?,
        warning_message: r.get(20)?,
        keep_cache: r.get::<_, i64>(21)? != 0,
    })
}

pub fn task_view(db: &Db, task_id: i64) -> Option<TransferTaskView> {
    db.with(|conn| {
        let sql = format!("{TASK_VIEW_SELECT} WHERE t.id=?1");
        Ok(conn
            .query_row(&sql, params![task_id], task_view_from_row)
            .optional()?)
    })
    .ok()
    .flatten()
}

pub fn list_tasks(db: &Db) -> AppResult<Vec<TransferTaskView>> {
    db.with(|conn| {
        let sql = format!("{TASK_VIEW_SELECT} ORDER BY t.created_at ASC, t.id ASC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], task_view_from_row)?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    })
}

/// v2.1：创建回写任务（`direction=writeback`，`stage=detect`）。
/// `keep_cache=true` 时仅同步存档，不移出缓存副本；`keep_cache=false` 时回写并移出缓存。
/// 调度器启动后先做检测，完成后停在 `waiting_confirm` 并释放额度（`keep_cache=true` 且 0 变更直接 `done`）。
pub fn start_writeback(
    engine: &TransferEngine,
    version_id: i64,
    keep_cache: bool,
    allow_missing_cache: bool,
) -> AppResult<i64> {
    let db = &engine.db;
    let meta = cache::load_version_meta(db, version_id)?;
    // v0.7.0：SSD 仓库没有缓存副本可回写（commands 层已拦，这里兜底）
    if meta.storage_type == "ssd" {
        return Err(AppError::InvalidInput(
            "SSD 仓库直接原地启动，无需缓存池操作".into(),
        ));
    }
    if meta.game_type == "archive" {
        return Err(AppError::ArchiveUnsupported);
    }
    if cache::has_active_task(db, version_id)? {
        return Err(AppError::TransferBusy);
    }
    let (dest_rel, stage, effective_keep_cache) =
        match cache::resolve_cache_version_root(db, version_id)? {
            cache::CacheDirResolution::NotCached => {
                return Err(AppError::InvalidInput("该版本不在缓存池中，无法执行回写".into()));
            }
            cache::CacheDirResolution::Found { dest_rel, .. } => {
                (dest_rel, "detect", keep_cache)
            }
            cache::CacheDirResolution::Missing { dest_rel } => {
                if !allow_missing_cache {
                    return Err(AppError::CacheDirMissing);
                }
                // 目录已丢失时走「回写并清除」，强制不保留缓存
                (dest_rel, "detect_missing", false)
            }
        };

    // 用基线规模估算档位（检测阶段不预先全扫）
    let (files, bytes): (i64, i64) = db.with(|conn| {
        let f: i64 = conn.query_row(
            "SELECT COUNT(*) FROM mtime_baseline WHERE version_id=?1",
            params![version_id],
            |r| r.get(0),
        )?;
        let b: i64 = conn.query_row(
            "SELECT COALESCE(SUM(size_bytes),0) FROM mtime_baseline WHERE version_id=?1",
            params![version_id],
            |r| r.get(0),
        )?;
        Ok((f.max(1), b))
    })?;
    let concurrency = pick_concurrency(files);
    let keep_cache_int: i64 = if effective_keep_cache { 1 } else { 0 };

    let task_id = db.with(|conn| {
        conn.execute(
            "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                dest_rel, total_bytes, total_files, written_bytes, written_files, concurrency,
                direction, stage, status, keep_cache, created_at, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,0,?9,'writeback',?10,'queued',?11,?12,?12)",
            params![
                meta.repository_id,
                meta.game_id,
                version_id,
                cache::repo_no(meta.repo_slot),
                meta.version_rel,
                dest_rel,
                bytes,
                files,
                concurrency,
                stage,
                keep_cache_int,
                Db::now()
            ],
        )?;
        Ok(conn.last_insert_rowid())
    })?;
    engine.notify();
    Ok(task_id)
}

pub fn pause_task(engine: &TransferEngine, task_id: i64) -> AppResult<()> {
    let map = engine.running.lock().unwrap();
    match map.get(&task_id) {
        Some(c) => {
            c.pause.store(true, Ordering::SeqCst);
            Ok(())
        }
        None => Err(AppError::TransferNotResumable(
            "该任务不在运行中，无法暂停".into(),
        )),
    }
}

pub fn resume_task(engine: &TransferEngine, task_id: i64) -> AppResult<()> {
    engine.db.with(|conn| {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM transfer_tasks WHERE id=?1 AND status='paused'",
            params![task_id],
            |r| r.get(0),
        )?;
        if n == 0 {
            return Err(AppError::TransferNotResumable(
                "只有暂停中的任务可以恢复".into(),
            ));
        }
        let next_stage: Option<String> = conn
            .query_row(
                "SELECT CASE
                    WHEN direction='writeback' THEN
                        CASE WHEN EXISTS (
                            SELECT 1 FROM writeback_packages wp
                            WHERE wp.task_id = transfer_tasks.id AND wp.manifest LIKE '%\"bg_missing\":true%'
                        ) THEN 'detect_missing' ELSE 'detect' END
                    ELSE stage
                 END
                 FROM transfer_tasks WHERE id=?1",
                params![task_id],
                |r| r.get(0),
            )
            .optional()?;
        conn.execute(
            "UPDATE transfer_tasks SET status='queued', updated_at=?1, stage=?2 WHERE id=?3",
            params![Db::now(), next_stage, task_id],
        )?;
        Ok(())
    })?;
    engine.notify();
    Ok(())
}

pub fn cancel_task(engine: &TransferEngine, task_id: i64) -> AppResult<()> {
    let map = engine.running.lock().unwrap();
    if let Some(c) = map.get(&task_id) {
        c.cancel.store(true, Ordering::SeqCst);
        return Ok(());
    }
    // 未在运行（queued / paused / error 等）：直接清理
    engine.prefetched_files.lock().unwrap().remove(&task_id);
    let db = &engine.db;
    let task = load_task(db, task_id)?.ok_or(AppError::TransferNotFound(task_id))?;
    if let Ok(pool) = cache::pool_root(db) {
        let staging = pool.join(".staging").join(task.id.to_string());
        if staging.exists() {
            let _ = std::fs::remove_dir_all(extend_path(&staging));
        }
    }
    if task.direction == "archive" {
        if let Some(target_id) = task.target_repository_id {
            if let Ok(root) = resolve_repo_root(db, target_id) {
                cleanup_archive_staging(&root, task.id);
            }
        }
    }
    db.with(|conn| {
        conn.execute("DELETE FROM transfer_tasks WHERE id=?1", params![task_id])?;
        Ok(())
    })?;
    engine.notify();
    Ok(())
}

/// v0.8.0：整游戏入库任务重试。
/// - `verifying` 阶段失败：保留 `failed_files`，下次运行只重传失败文件后再次全量校验；
/// - `writing` / `committing` / `cleaning` 阶段失败：保留阶段键，下次运行从该阶段继续。
pub fn retry_archive_failed_files(engine: &TransferEngine, task_id: i64) -> AppResult<i64> {
    let db = &engine.db;
    let task = load_task(db, task_id)?.ok_or(AppError::TransferNotFound(task_id))?;
    if task.direction != "archive" {
        return Err(AppError::InvalidInput(
            "只有整游戏入库任务支持该重试入口".into(),
        ));
    }
    if task.status != "error" {
        return Err(AppError::InvalidInput("只有出错的任务可以重试".into()));
    }
    let res = db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='queued', error_message=NULL, updated_at=?1
             WHERE id=?2 AND status='error'",
            params![Db::now(), task_id],
        )?;
        Ok(())
    });
    if let Err(e) = res {
        if e.to_string().contains("UNIQUE constraint failed") {
            return Err(AppError::TransferBusy);
        }
        return Err(e);
    }
    engine.notify();
    Ok(task_id)
}

/// 重试 = 重建任务（已存在文件由 worker 跳过）；回写任务则重建检测任务；
/// archive 任务转交「整游戏入库重试」（只重传失败文件 / 从失败阶段继续）。
pub fn retry_task(engine: &TransferEngine, task_id: i64) -> AppResult<i64> {
    let db = &engine.db;
    let task = load_task(db, task_id)?.ok_or(AppError::TransferNotFound(task_id))?;
    if task.direction.as_str() == "archive" {
        return retry_archive_failed_files(engine, task_id);
    }
    let Some(version_id) = task.version_id else {
        return Err(AppError::InvalidInput("任务缺少版本 ID，无法重试".into()));
    };
    db.with(|conn| {
        conn.execute(
            "DELETE FROM transfer_tasks WHERE id=?1 AND status='error'",
            params![task_id],
        )?;
        Ok(())
    })?;
    if task.direction.as_str() == "writeback" {
        return start_writeback(engine, version_id, task.keep_cache, false);
    }
    start_transfer(engine, version_id)
}

/// 崩溃恢复：running → paused（启动时调用）
pub fn recover_on_startup(db: &Db) -> AppResult<()> {
    db.with(|conn| {
        conn.execute(
            "UPDATE transfer_tasks SET status='paused', updated_at=?1 WHERE status='running'",
            params![Db::now()],
        )?;
        Ok(())
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrency_tiers() {
        assert_eq!(pick_concurrency(0), 4);
        assert_eq!(pick_concurrency(200), 4);
        assert_eq!(pick_concurrency(201), 8);
        assert_eq!(pick_concurrency(2000), 8);
        assert_eq!(pick_concurrency(2001), 16);
        assert_eq!(pick_concurrency(10000), 16);
        assert_eq!(pick_concurrency(10001), 32);
    }

    fn temp_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sakugame_xfer_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 准备一个最小可搬运环境：临时仓库 + 池 + DB 记录 + 一条 running 任务
    fn setup(tag: &str) -> (PathBuf, PathBuf, TransferEngine, i64) {
        let base = temp_base(tag);
        let repo = base.join("repo");
        let pool = base.join("pool");
        std::fs::create_dir_all(repo.join("G001").join("Ver1").join("data")).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(repo.join("G001/Ver1/game.exe"), b"hello world").unwrap();
        std::fs::write(repo.join("G001/Ver1/data/asset.bin"), vec![7u8; 1024]).unwrap();

        let db = Db::open(&base.join("test.db")).unwrap();
        db.with(|conn| {
            conn.execute_batch(&format!(
                "INSERT INTO repositories(id,name,relative_root,created_at) VALUES(1,'r','Game','x');
                 INSERT INTO repository_locators(repository_id,kind,path_template) VALUES(1,'drive','{}');
                 INSERT INTO games(id,repository_id,relative_path,layout,display_name,size_bytes,status,created_at,updated_at)
                   VALUES(1,1,'G001','standard','G001',0,'ok','x','x');
                 INSERT INTO game_versions(id,game_id,relative_path,version_label,display_name,game_type,size_bytes,source,status,created_at,updated_at)
                   VALUES(1,1,'G001/Ver1','Ver1','Ver1','folder',0,'scan','ok','x','x');",
                repo.to_string_lossy().replace('\'', "''")
            ))?;
            Ok(())
        })
        .unwrap();
        db.set_setting("cache_pool_root", &pool.to_string_lossy())
            .unwrap();
        db.set_setting("cache_pool_quota_bytes", &(1024 * 1024 * 1024i64).to_string())
            .unwrap();

        let engine = TransferEngine::new(Arc::new(db));
        let task_id = engine
            .db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO transfer_tasks(repository_id,game_id,version_id,repo_no,source_rel,
                        dest_rel,total_bytes,total_files,written_bytes,written_files,concurrency,
                        status,created_at,updated_at)
                     VALUES(1,1,1,'R01','G001/Ver1','R01/G001/Ver1',0,0,0,0,4,'running','x','x')",
                    [],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap();
        (base, pool, engine, task_id)
    }

    fn task_status(engine: &TransferEngine, task_id: i64) -> String {
        engine
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT status FROM transfer_tasks WHERE id=?1",
                    params![task_id],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    /// 端到端：staging → L1 校验 → rename → 写缓存记录 → 任务 done
    #[test]
    fn end_to_end_transfer_writes_cache_entry() {
        let (base, pool, engine, task_id) = setup("e2e");
        let task = load_task(&engine.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_task(&engine, None, &task, &pause, &cancel, 4).unwrap();

        let (st, err): (String, Option<String>) = engine
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT status, error_message FROM transfer_tasks WHERE id=?1",
                    params![task_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(st, "done", "status={st} err={err:?}");

        let dest = pool.join("R01").join("G001").join("Ver1");
        assert_eq!(
            std::fs::read(dest.join("game.exe")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            std::fs::metadata(dest.join("data/asset.bin")).unwrap().len(),
            1024
        );
        assert!(
            !pool.join(".staging").join(task_id.to_string()).exists(),
            "staging 应已 rename 到最终路径"
        );

        let (status, size): (String, i64) = engine
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT status, size_bytes FROM cache_entries WHERE version_id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(status, "ok");
        assert_eq!(size, 11 + 1024);
        assert_eq!(task_status(&engine, task_id), "done");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 目标路径已存在：不覆盖、不删除，任务转 error
    #[test]
    fn existing_destination_is_rejected() {
        let (base, pool, engine, task_id) = setup("dup");
        std::fs::create_dir_all(pool.join("R01").join("G001").join("Ver1")).unwrap();
        let task = load_task(&engine.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_task(&engine, None, &task, &pause, &cancel, 4).unwrap();

        assert_eq!(task_status(&engine, task_id), "error");
        assert!(pool.join("R01/G001/Ver1").exists(), "已有目标目录不得被删");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// v0.7.0：SSD 仓库直接拒绝搬运 / 回写（commands 层已拦，这里是兜底）
    #[test]
    fn ssd_repository_rejected_by_transfer_entrypoints() {
        let (base, _pool, engine, _task_id) = setup("ssd_guard");
        engine
            .db
            .with(|conn| {
                conn.execute("UPDATE repositories SET storage_type='ssd' WHERE id=1", [])?;
                Ok(())
            })
            .unwrap();

        let err = start_transfer(&engine, 1).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m == "SSD 仓库直接原地启动，无需缓存池操作"),
            "搬运入口应拒绝 SSD 仓库，实际: {err}"
        );
        let err = start_writeback(&engine, 1, false, false).unwrap_err();
        assert!(
            matches!(err, AppError::InvalidInput(ref m) if m == "SSD 仓库直接原地启动，无需缓存池操作"),
            "回写入口应拒绝 SSD 仓库，实际: {err}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn start_writeback_missing_cache_guard_and_clear_on_empty() {
        let (base, pool, engine, _task_id) = setup("wb_missing_guard");
        // 清理 setup 预建的在途搬运任务，并将版本标记为已缓存（缓存池中故意不建目录）
        engine
            .db
            .with(|conn| {
                conn.execute("DELETE FROM transfer_tasks", [])?;
                conn.execute(
                    "INSERT INTO cache_entries(repository_id,game_id,version_id,repo_no,dest_rel,
                        size_bytes,file_count,status,created_at)
                     VALUES(1,1,1,'R01','R01/G001/Ver1',10,1,'ok','x')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        // 1. allow_missing_cache = false：返回 CacheDirMissing，且不插入脏任务
        let err = start_writeback(&engine, 1, false, false).unwrap_err();
        assert!(matches!(err, AppError::CacheDirMissing), "实际: {err}");
        let task_count: i64 = engine
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM transfer_tasks WHERE direction='writeback'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(task_count, 0, "失败时不得残留脏任务");

        // 2. allow_missing_cache = true（即使从 keep_cache=true 传入）：强制 keep_cache=0，stage='detect_missing'
        let tid = start_writeback(&engine, 1, true, true).unwrap();
        let (stage, keep_cache): (Option<String>, i64) = engine
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT stage, keep_cache FROM transfer_tasks WHERE id=?1",
                    params![tid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(stage.as_deref(), Some("detect_missing"));
        assert_eq!(keep_cache, 0);

        // 3. 降级检测 + 空确认 + 仓库目录完全删除（模拟仓库离线）下仍能完成清除并重置状态
        let cand = crate::alter::detect_with_options(&engine.db, 1, true).unwrap();
        assert!(cand.bg_missing);
        crate::alter::save_plan(&engine.db, tid, 1, &cand).unwrap();
        crate::alter::confirm(&engine.db, tid, &[]).unwrap();
        let _ = std::fs::remove_dir_all(base.join("repo"));
        crate::alter::run_writeback(None, &engine.db, tid).unwrap();

        let status: String = engine
            .db
            .with(|c| {
                Ok(c.query_row(
                    "SELECT status FROM transfer_tasks WHERE id=?1",
                    params![tid],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let cached = cache::is_cached(&engine.db, 1).unwrap();
        assert_eq!(status, "done");
        assert!(!cached, "回写并清除后应重置为未缓存");
        let _ = std::fs::remove_dir_all(&pool);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- v0.8.0：调度规则与 archive 视图 ----

    fn fake_task(
        id: i64,
        direction: &str,
        repo: i64,
        target: Option<i64>,
        concurrency: i64,
    ) -> TaskRow {
        TaskRow {
            id,
            repository_id: repo,
            game_id: 1,
            version_id: if direction == "archive" {
                None
            } else {
                Some(1)
            },
            repo_no: "R01".into(),
            source_rel: "G/Ver".into(),
            dest_rel: "R01/G/Ver".into(),
            total_bytes: 0,
            total_files: 0,
            concurrency,
            status: "queued".into(),
            direction: direction.into(),
            stage: None,
            target_repository_id: target,
            cleanup_mode: None,
            keep_version_id: None,
            warning_message: None,
            keep_cache: false,
        }
    }

    /// writeback > archive > pull；同一目标仓库同一时刻只允许一个写任务
    #[test]
    fn schedule_priority_and_same_target_repo_serial() {
        let queued = vec![
            fake_task(1, "writeback", 10, None, 4),
            fake_task(2, "archive", 20, Some(10), 1),
            fake_task(3, "archive", 20, Some(30), 1),
            fake_task(4, "pull", 20, None, 8),
        ];
        let picks = plan_schedule(&queued, &HashSet::new(), 0);
        let ids: Vec<i64> = picks.iter().map(|p| p.task.id).collect();
        assert_eq!(
            ids,
            vec![1, 3, 4],
            "writeback 最优先；同仓库的 archive(2) 被串行阻塞；archive 先于 pull"
        );
        assert_eq!(picks[0].need, 4);
        assert_eq!(picks[1].need, 1, "archive 固定占 1 槽");
        assert_eq!(picks[2].need, 8);
    }

    /// archive 占 1 槽、不抢占 pull；槽位不足时等待
    #[test]
    fn archive_waits_when_slots_full_and_does_not_preempt_pull() {
        let queued = vec![
            fake_task(1, "archive", 20, Some(30), 1),
            fake_task(2, "pull", 20, None, 4),
        ];
        let picks = plan_schedule(&queued, &HashSet::new(), MAX_SLOTS);
        assert!(
            picks.is_empty(),
            "槽位已满时 archive/pull 均不得启动: {:?}",
            picks.iter().map(|p| p.task.id).collect::<Vec<_>>()
        );

        let picks = plan_schedule(&queued, &HashSet::new(), MAX_SLOTS - 1);
        let ids: Vec<i64> = picks.iter().map(|p| p.task.id).collect();
        assert_eq!(ids, vec![1], "只剩 1 槽时 archive 占 1 槽启动，pull(4 槽) 等待");
    }

    /// 已运行的写任务占用目标仓库时，其他写任务（含 writeback）必须等待
    #[test]
    fn running_write_on_target_repo_blocks_both_directions() {
        let queued = vec![
            fake_task(1, "writeback", 10, None, 4),
            fake_task(2, "archive", 20, Some(30), 1),
        ];
        let occupied: HashSet<i64> = [10].into_iter().collect();
        let picks = plan_schedule(&queued, &occupied, 0);
        let ids: Vec<i64> = picks.iter().map(|p| p.task.id).collect();
        assert_eq!(
            ids,
            vec![2],
            "目标仓库 10 正在写时，writeback 与指向 10 的 archive 必须等待"
        );
    }

    /// archive 任务 version_id 为 NULL 时，视图查询仍能返回并带出回退版本标签
    #[test]
    fn archive_task_view_works_with_null_version_id() {
        let (base, _pool, engine, _task_id) = setup("archive_view");
        let task_id = engine
            .db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                        dest_rel, total_bytes, total_files, concurrency, direction, stage, status,
                        created_at, updated_at, target_repository_id, cleanup_mode)
                     VALUES(1,1,NULL,'R01','G001','G001',100,2,1,'archive','writing','queued','x','x',1,'delete')",
                    [],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap();
        let view = task_view(&engine.db, task_id).expect("archive 任务视图应可查到");
        assert_eq!(view.version_id, None);
        assert_eq!(view.version_label, "整游戏入库");
        assert_eq!(view.target_repository_id, Some(1));
        assert_eq!(view.cleanup_mode.as_deref(), Some("delete"));
        assert!(list_tasks(&engine.db)
            .unwrap()
            .iter()
            .any(|v| v.task_id == task_id));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// archive 错误任务重试应分派到入库重试入口（保留任务行、重置为 queued），不得走 pull
    #[test]
    fn archive_retry_task_dispatches_to_archive_retry() {
        let (base, _pool, engine, _task_id) = setup("archive_retry");
        let task_id = engine
            .db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no, source_rel,
                        dest_rel, total_bytes, total_files, concurrency, direction, stage, status,
                        error_message, failed_files, created_at, updated_at, target_repository_id,
                        cleanup_mode)
                     VALUES(1,1,NULL,'R01','G001','G001',100,2,1,'archive','verifying','error',
                        '校验失败','[\"Ver1/game.exe\"]','x','x',1,'delete')",
                    [],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap();
        let retried = retry_task(&engine, task_id).expect("archive 重试应被分派");
        assert_eq!(retried, task_id);
        let row = load_task(&engine.db, task_id).unwrap().expect("任务行不得被删除");
        assert_eq!(row.status, "queued");
        assert_eq!(row.stage.as_deref(), Some("verifying"));
        let failed: Option<String> = engine
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT failed_files FROM transfer_tasks WHERE id=?1",
                    params![task_id],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(
            failed.unwrap_or_default().contains("Ver1/game.exe"),
            "重试必须保留 failed_files 供仅重传失败文件"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // ---- v0.8.0：archive 执行器集成测试 ----

    struct ArchiveTestEnv {
        db: Arc<Db>,
        engine: TransferEngine,
        dir: PathBuf,
        ssd_id: i64,
        hdd_id: i64,
        ssd_root: PathBuf,
        hdd_root: PathBuf,
        pool_root: PathBuf,
        meta_root: PathBuf,
    }

    fn archive_repo(db: &Db, storage: &str, root: &Path) -> i64 {
        db.with(|conn| {
            conn.execute(
                "INSERT INTO repositories(name, relative_root, created_at, storage_type, is_offline)
                 VALUES(?1,'Game',?2,?3,0)",
                params![format!("repo-{storage}"), Db::now(), storage],
            )?;
            let id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO repository_locators(repository_id, kind, path_template)
                 VALUES(?1,'drive',?2)",
                params![id, root.to_string_lossy().to_string()],
            )?;
            Ok(id)
        })
        .unwrap()
    }

    fn archive_game(db: &Db, repo_id: i64, rel: &str, layout: &str, uuid: &str) -> i64 {
        db.with(|conn| {
            conn.execute(
                "INSERT INTO games(repository_id, relative_path, layout, display_name, size_bytes,
                    status, created_at, updated_at, game_uuid)
                 VALUES(?1,?2,?3,?2,0,'ok',?4,?4,?5)",
                params![repo_id, rel, layout, Db::now(), uuid],
            )?;
            Ok(conn.last_insert_rowid())
        })
        .unwrap()
    }

    fn archive_version(db: &Db, game_id: i64, rel: &str, label: &str) -> i64 {
        db.with(|conn| {
            conn.execute(
                "INSERT INTO game_versions(game_id, relative_path, version_label, display_name,
                    game_type, size_bytes, source, status, created_at, updated_at, version_uuid)
                 VALUES(?1,?2,?3,?3,'folder',0,'scan','ok',?4,?4,?5)",
                params![
                    game_id,
                    rel,
                    label,
                    Db::now(),
                    format!("ver-{game_id}-{label}")
                ],
            )?;
            let id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE games SET selected_version_id=COALESCE(selected_version_id,?1) WHERE id=?2",
                params![id, game_id],
            )?;
            Ok(id)
        })
        .unwrap()
    }

    fn archive_put(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn archive_env(tag: &str) -> ArchiveTestEnv {
        let base = temp_base(tag);
        let ssd_root = base.join("ssd");
        let hdd_root = base.join("hdd");
        let pool_root = base.join("pool");
        let meta_root = base.join("SakuMeta");
        for d in [&ssd_root, &hdd_root, &pool_root, &meta_root] {
            std::fs::create_dir_all(d).unwrap();
        }
        let db = Arc::new(Db::open(&base.join("archive.db")).unwrap());
        let ssd_id = archive_repo(&db, "ssd", &ssd_root);
        let hdd_id = archive_repo(&db, "hdd", &hdd_root);
        db.set_setting("cache_pool_root", &pool_root.to_string_lossy())
            .unwrap();
        db.set_setting("cache_pool_quota_bytes", &(10i64 << 30).to_string())
            .unwrap();
        let engine = TransferEngine::new(db.clone());
        ArchiveTestEnv {
            db,
            engine,
            dir: base,
            ssd_id,
            hdd_id,
            ssd_root,
            hdd_root,
            pool_root,
            meta_root,
        }
    }

    /// 直接写入一条 archive 任务行（跳过预检，供执行器阶段测试）
    fn archive_insert_task(
        env: &ArchiveTestEnv,
        game_id: i64,
        cleanup_mode: &str,
        keep_version_id: Option<i64>,
        stage: &str,
        status: &str,
    ) -> i64 {
        env.db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO transfer_tasks(repository_id, game_id, version_id, repo_no,
                        source_rel, dest_rel, total_bytes, total_files, written_bytes, written_files,
                        concurrency, direction, stage, status, created_at, updated_at,
                        target_repository_id, cleanup_mode, keep_version_id)
                     VALUES(?1,?2,NULL,'R02','GameA','GameA',0,0,0,0,1,'archive',?3,?4,?5,?5,?6,?7,?8)",
                    params![
                        env.ssd_id,
                        game_id,
                        stage,
                        status,
                        Db::now(),
                        env.hdd_id,
                        cleanup_mode,
                        keep_version_id
                    ],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap()
    }

    fn archive_task_cols(db: &Db, task_id: i64) -> (String, Option<String>, Option<String>, Option<String>) {
        db.with(|conn| {
            Ok(conn.query_row(
                "SELECT status, stage, failed_files, warning_message FROM transfer_tasks WHERE id=?1",
                params![task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap()
    }

    fn archive_game_repo(db: &Db, game_id: i64) -> Option<i64> {
        db.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT repository_id FROM games WHERE id=?1",
                    params![game_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?)
        })
        .unwrap()
    }

    /// start_archive_game 入队字段完整：archive / version_id=NULL / 目标仓库 / 清理方式 / 体积统计
    #[test]
    fn archive_start_enqueues_task_with_required_fields() {
        let env = archive_env("ar_enqueue");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let vid = archive_version(&env.db, gid, "GameA", "GameA");
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"hello");
        archive_put(
            &env.ssd_root.join("GameA").join("SakuAlter").join("BG").join("save.dat"),
            b"12",
        );
        let play = PlayMonitor::new(env.db.clone());
        let task_id =
            start_archive_game(&env.engine, &play, gid, env.hdd_id, "delete", None).unwrap();
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        assert_eq!(task.direction, "archive");
        assert_eq!(task.version_id, None);
        assert_eq!(task.repository_id, env.ssd_id);
        assert_eq!(task.target_repository_id, Some(env.hdd_id));
        assert_eq!(task.cleanup_mode.as_deref(), Some("delete"));
        assert_eq!(task.keep_version_id, None);
        assert_eq!(task.status, "queued");
        assert_eq!(task.stage.as_deref(), Some("writing"));
        assert_eq!(task.source_rel, "GameA");
        assert_eq!(task.dest_rel, "GameA");
        assert_eq!(task.total_files, 2);
        assert_eq!(task.total_bytes, 7);
        assert_eq!(task.concurrency, 1);
        assert_eq!(task.repo_no, "R02");
        assert_eq!(task.game_id, gid);
        // 入队后尚未触碰源目录
        assert!(env.ssd_root.join("GameA").join("game.exe").exists());
        let _ = vid;
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// delete 模式全链路：写入 → 校验 → 落位 → 切库与 SakuMeta 迁移 → 删源
    #[test]
    fn archive_delete_mode_end_to_end_migrates_meta_and_removes_source() {
        let env = archive_env("ar_delete");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let vid = archive_version(&env.db, gid, "GameA", "GameA");
        env.db
            .with(|conn| {
                conn.execute(
                    "UPDATE game_versions SET size_bytes=7 WHERE id=?1",
                    params![vid],
                )?;
                Ok(())
            })
            .unwrap();
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"hello");
        archive_put(
            &env.ssd_root.join("GameA").join("SakuAlter").join("BG").join("save.dat"),
            b"12",
        );
        let old_meta = env.meta_root.join(env.ssd_id.to_string()).join("src-uuid");
        let old_note_img = env
            .meta_root
            .join(env.ssd_id.to_string())
            .join("user_notes")
            .join("src-uuid")
            .join("images")
            .join("n1.png");
        archive_put(&old_meta.join("cover.jpg"), b"cover");
        archive_put(&old_note_img, b"note");
        let old_cover = old_meta.join("cover.jpg").to_string_lossy().to_string();
        let old_note = old_note_img.to_string_lossy().to_string();
        let notes_json = serde_json::json!([{
            "heading": null,
            "body": "随笔",
            "images": [{"url": "", "local_path": old_note}]
        }])
        .to_string();
        env.db
            .with(|conn| {
                conn.execute(
                    "UPDATE games SET cover_path=?1, user_notes_json=?2 WHERE id=?3",
                    params![old_cover, notes_json, gid],
                )?;
                Ok(())
            })
            .unwrap();

        let play = PlayMonitor::new(env.db.clone());
        let task_id =
            start_archive_game(&env.engine, &play, gid, env.hdd_id, "delete", None).unwrap();
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "stage={stage:?} failed={failed:?} warning={warning:?}");
        assert_eq!(stage.as_deref(), Some("done"));
        assert!(failed.as_deref().map_or(true, |v| !v.contains("game.exe")));
        assert!(warning.is_none());

        let hdd_ver = env.hdd_root.join("GameA").join("SakuCompact");
        assert_eq!(std::fs::read(hdd_ver.join("game.exe")).unwrap(), b"hello");
        assert_eq!(
            std::fs::read(hdd_ver.join("SakuAlter").join("BG").join("save.dat")).unwrap(),
            b"12"
        );
        assert!(
            !env.ssd_root.join("GameA").exists(),
            "delete 模式应删除 SSD 源目录"
        );

        // 目标仓库下不得残留 .SakuMoving_* 暂存或计划文件
        for entry in std::fs::read_dir(&env.hdd_root).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.to_ascii_lowercase().starts_with(".sakumoving_"),
                "入库完成后残留临时文件：{name}"
            );
        }

        let (game_repo, layout, cover, notes, gsize): (i64, String, Option<String>, String, i64) =
            env.db
                .with(|conn| {
                    Ok(conn.query_row(
                        "SELECT repository_id, layout, cover_path, user_notes_json, size_bytes
                         FROM games WHERE id=?1",
                        params![gid],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                            ))
                        },
                    )?)
                })
                .unwrap();
        assert_eq!(game_repo, env.hdd_id);
        assert_eq!(layout, "standard");
        assert_eq!(
            cover.as_deref(),
            Some(
                env.meta_root
                    .join(env.hdd_id.to_string())
                    .join("src-uuid")
                    .join("cover.jpg")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert!(
            notes.contains(&env.hdd_id.to_string()),
            "随笔配图路径应改写为 HDD 仓库：{notes}"
        );
        assert!(
            notes.contains("n1.png"),
            "随笔配图路径应保留文件名：{notes}"
        );
        assert!(gsize > 0);
        assert!(!old_meta.exists(), "源 SakuMeta 目录应迁出");
        assert!(
            env.meta_root
                .join(env.hdd_id.to_string())
                .join("src-uuid")
                .join("cover.jpg")
                .exists()
        );

        let (vrel, vlabel, last_known): (String, String, Option<String>) = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT relative_path, version_label, last_known_path FROM game_versions WHERE id=?1",
                    params![vid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(vrel, "GameA/SakuCompact");
        assert_eq!(vlabel, "SakuCompact");
        assert_eq!(
            last_known.as_deref(),
            Some(hdd_ver.to_string_lossy().as_ref())
        );

        let view = task_view(&env.db, task_id).unwrap();
        assert_eq!(view.status, TransferStatus::Done);
        assert_eq!(view.version_id, None);
        assert_eq!(view.direction, "archive");
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// move_to_cache 模式：多版本仅保留选中版本入池，其余删除，并记账 + 建立基线
    #[test]
    fn archive_move_to_cache_keeps_selected_version_and_cleans_others() {
        let env = archive_env("ar_cache");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "standard", "src-uuid");
        let v1 = archive_version(&env.db, gid, "GameA/Ver1", "Ver1");
        let v2 = archive_version(&env.db, gid, "GameA/Ver2", "Ver2");
        archive_put(&env.ssd_root.join("GameA").join("Ver1").join("game.exe"), b"one");
        archive_put(&env.ssd_root.join("GameA").join("Ver2").join("game.exe"), b"two");
        archive_put(
            &env.ssd_root.join("GameA").join("Ver2").join("data.bin"),
            &vec![3u8; 64],
        );

        let task_id = archive_insert_task(&env, gid, "move_to_cache", Some(v1), "writing", "queued");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, _failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "stage={stage:?} warning={warning:?}");
        assert!(warning.is_none());

        // HDD 保留全部版本
        assert_eq!(
            std::fs::read(env.hdd_root.join("GameA").join("Ver1").join("game.exe")).unwrap(),
            b"one"
        );
        assert_eq!(
            std::fs::read(env.hdd_root.join("GameA").join("Ver2").join("game.exe")).unwrap(),
            b"two"
        );
        // SSD 源整体清理
        assert!(!env.ssd_root.join("GameA").exists());
        // 仅选中版本入池
        assert_eq!(
            std::fs::read(
                env.pool_root
                    .join("R02")
                    .join("GameA")
                    .join("Ver1")
                    .join("game.exe")
            )
            .unwrap(),
            b"one"
        );
        assert!(!env.pool_root.join("R02").join("GameA").join("Ver2").exists());

        let (dest_rel, cstatus, size_bytes, game_id): (String, String, i64, i64) = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT dest_rel, status, size_bytes, game_id FROM cache_entries WHERE version_id=?1",
                    params![v1],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(dest_rel, "R02/GameA/Ver1");
        assert_eq!(cstatus, "ok");
        assert_eq!(size_bytes, 3);
        assert_eq!(game_id, gid);
        let v2_entries: i64 = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM cache_entries WHERE version_id=?1",
                    params![v2],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(v2_entries, 0, "未选中版本不得写入缓存记录");
        let (v1_base, v2_base): (i64, i64) = env
            .db
            .with(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT COUNT(*) FROM mtime_baseline WHERE version_id=?1",
                        params![v1],
                        |r| r.get(0),
                    )?,
                    conn.query_row(
                        "SELECT COUNT(*) FROM mtime_baseline WHERE version_id=?1",
                        params![v2],
                        |r| r.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert!(v1_base > 0, "入池版本应建立 mtime 基线");
        assert_eq!(v2_base, 0);
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 校验失败拦截不删源、保留暂存与 failed_files；仅重试失败文件后修复并完成入库
    #[test]
    fn archive_verify_failure_keeps_source_and_retry_repairs() {
        let env = archive_env("ar_verify");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "standard", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA/Ver1", "Ver1");
        archive_put(&env.ssd_root.join("GameA").join("Ver1").join("game.exe"), b"hello");
        archive_put(
            &env.ssd_root.join("GameA").join("Ver1").join("data.bin"),
            &vec![9u8; 2048],
        );

        let task_id = archive_insert_task(&env, gid, "delete", None, "verifying", "running");
        let staging = env
            .hdd_root
            .join(format!(".SakuMoving_{}_GameA", task_id));
        archive_put(&staging.join("Ver1").join("game.exe"), b"HELLO");
        archive_put(&staging.join("Ver1").join("data.bin"), &vec![9u8; 2048]);

        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, failed, _warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "error", "校验失败应进入 error");
        assert_eq!(stage.as_deref(), Some("verifying"));
        let failed = failed.unwrap_or_default();
        assert!(
            failed.contains("Ver1") && failed.contains("game.exe"),
            "failed_files 应精确列出异常文件：{failed}"
        );
        let view = task_view(&env.db, task_id).unwrap();
        assert_eq!(view.failed_details.len(), 1);
        assert_eq!(view.failed_details[0].path, "Ver1/game.exe");
        assert_eq!(
            view.failed_details[0].reason,
            VerifyFailureReason::HashMismatch
        );
        assert!(env.ssd_root.join("GameA").join("Ver1").join("game.exe").exists());
        assert!(staging.exists(), "校验失败应保留暂存供重试");
        assert_eq!(archive_game_repo(&env.db, gid), Some(env.ssd_id));
        assert!(
            !env.hdd_root.join("GameA").exists(),
            "校验未通过不得落位到正式位置"
        );

        let retried = retry_archive_failed_files(&env.engine, task_id).unwrap();
        assert_eq!(retried, task_id);
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        assert_eq!(task.status, "queued");
        assert_eq!(task.stage.as_deref(), Some("verifying"));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "stage={stage:?} failed={failed:?} warning={warning:?}");
        let view_done = task_view(&env.db, task_id).unwrap();
        assert!(view_done.failed_details.is_empty(), "完成后应清空 failed_details");
        assert_eq!(
            std::fs::read(env.hdd_root.join("GameA").join("Ver1").join("game.exe")).unwrap(),
            b"hello"
        );
        assert!(!env.ssd_root.join("GameA").exists());
        assert_eq!(archive_game_repo(&env.db, gid), Some(env.hdd_id));
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 暂存区出现多余文件时标记 UnexpectedExtra，重试自动清理多余文件并完成入库
    #[test]
    fn archive_verify_extra_file_cleaned_on_retry() {
        let env = archive_env("ar_extra");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "standard", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA/Ver1", "Ver1");
        archive_put(&env.ssd_root.join("GameA").join("Ver1").join("game.exe"), b"hello");

        let task_id = archive_insert_task(&env, gid, "delete", None, "verifying", "running");
        let staging = env
            .hdd_root
            .join(format!(".SakuMoving_{}_GameA", task_id));
        archive_put(&staging.join("Ver1").join("game.exe"), b"hello");
        archive_put(&staging.join("Thumbs.db"), b"junk");

        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let view = task_view(&env.db, task_id).unwrap();
        assert_eq!(view.status, TransferStatus::Error);
        assert_eq!(view.failed_details.len(), 1);
        assert_eq!(view.failed_details[0].path, "Thumbs.db");
        assert_eq!(
            view.failed_details[0].reason,
            VerifyFailureReason::UnexpectedExtra
        );

        retry_archive_failed_files(&env.engine, task_id).unwrap();
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, _stage, _failed, _warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done");
        assert!(!env.hdd_root.join("GameA").join("Thumbs.db").exists());
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 重名归并：目标紧凑型先升格，新版本追加 SakuCompact_2 后缀并入目标游戏
    #[test]
    fn archive_commit_merges_into_compact_target() {
        let env = archive_env("ar_merge");
        let src_gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let src_vid = archive_version(&env.db, src_gid, "GameA", "GameA");
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"src");

        let target_gid = archive_game(&env.db, env.hdd_id, "GameA", "compact", "dst-uuid");
        let target_vid = archive_version(&env.db, target_gid, "GameA", "GameA");
        archive_put(&env.hdd_root.join("GameA").join("game.exe"), b"dst");

        let task_id = archive_insert_task(&env, src_gid, "delete", None, "writing", "queued");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, _failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "stage={stage:?} warning={warning:?}");

        // 目标紧凑型升格为 standard，原内容进入 SakuCompact
        let (t_layout, _): (String, i64) = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT layout, repository_id FROM games WHERE id=?1",
                    params![target_gid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(t_layout, "standard");
        let (t_vrel, t_vlabel): (String, String) = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT relative_path, version_label FROM game_versions WHERE id=?1",
                    params![target_vid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(t_vrel, "GameA/SakuCompact");
        assert_eq!(t_vlabel, "SakuCompact");
        assert_eq!(
            std::fs::read(env.hdd_root.join("GameA").join("SakuCompact").join("game.exe")).unwrap(),
            b"dst"
        );

        let (new_game_id, n_vrel, n_vlabel): (i64, String, String) = env
            .db
            .with(|conn| {
                Ok(conn.query_row(
                    "SELECT game_id, relative_path, version_label FROM game_versions WHERE id=?1",
                    params![src_vid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!(new_game_id, target_gid, "新版本应归入目标游戏");
        assert_eq!(n_vrel, "GameA/SakuCompact_2");
        assert_eq!(n_vlabel, "SakuCompact_2");
        assert_eq!(
            std::fs::read(
                env.hdd_root
                    .join("GameA")
                    .join("SakuCompact_2")
                    .join("game.exe")
            )
            .unwrap(),
            b"src"
        );
        // 源游戏行被删除，任务行改挂到目标游戏
        assert_eq!(archive_game_repo(&env.db, src_gid), None);
        let final_task = load_task(&env.db, task_id).unwrap().unwrap();
        assert_eq!(final_task.game_id, target_gid);
        assert!(!env.ssd_root.join("GameA").exists());
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 删源遇 NotFound 宽容跳过（任务照常 done）
    #[test]
    fn archive_delete_mode_tolerates_missing_source() {
        let env = archive_env("ar_nf");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA", "GameA");
        // 只进入 cleaning 阶段：源目录已不存在
        let task_id = archive_insert_task(&env, gid, "delete", None, "cleaning", "running");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();
        let (status, stage, _failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done");
        assert_eq!(stage.as_deref(), Some("done"));
        assert!(warning.is_none(), "NotFound 不应写警告");
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 删源被占用 / 权限错误时写入 warning_message，照常 done，不回滚 HDD 档案
    #[cfg(windows)]
    #[test]
    fn archive_delete_in_use_source_writes_warning_and_keeps_archive() {
        use std::os::windows::fs::OpenOptionsExt;
        let env = archive_env("ar_warn");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA", "GameA");
        let exe = env.ssd_root.join("GameA").join("game.exe");
        archive_put(&exe, b"hello");
        // 模拟「HDD 侧已提交、SSD 源待清理」现场
        archive_put(
            &env.hdd_root
                .join("GameA")
                .join("SakuCompact")
                .join("game.exe"),
            b"hello",
        );
        env.db
            .with(|conn| {
                conn.execute(
                    "UPDATE games SET repository_id=?1 WHERE id=?2",
                    params![env.hdd_id, gid],
                )?;
                Ok(())
            })
            .unwrap();

        // 独占句柄（share_mode=0）占住源文件 → 清理阶段删除必败
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&exe)
            .unwrap();
        let task_id = archive_insert_task(&env, gid, "delete", None, "cleaning", "running");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, stage, _failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "删源失败不得回滚 HDD 档案");
        assert_eq!(stage.as_deref(), Some("done"));
        let warning = warning.expect("应写入非致命 warning_message");
        assert!(
            warning.contains("SSD 原目录因被占用未完全删除"),
            "warning 文案：{warning}"
        );
        assert_eq!(
            std::fs::read(
                env.hdd_root
                    .join("GameA")
                    .join("SakuCompact")
                    .join("game.exe")
            )
            .unwrap(),
            b"hello"
        );
        assert_eq!(archive_game_repo(&env.db, gid), Some(env.hdd_id));

        drop(lock);
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 非运行态取消：删除任务行并清理 .SakuMoving_<task_id>_* 暂存与计划文件
    #[test]
    fn archive_cancel_cleans_staging_and_plan() {
        let env = archive_env("ar_cancel");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA", "GameA");
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"hello");
        let task_id = archive_insert_task(&env, gid, "delete", None, "writing", "queued");
        let staging = env
            .hdd_root
            .join(format!(".SakuMoving_{}_GameA", task_id));
        archive_put(&staging.join("part.bin"), b"x");
        let plan = env.hdd_root.join(format!(".SakuMoving_{}.plan.json", task_id));
        archive_put(&plan, b"{}");

        cancel_task(&env.engine, task_id).unwrap();
        assert!(load_task(&env.db, task_id).unwrap().is_none(), "任务行应删除");
        assert!(!staging.exists(), "暂存目录应清理");
        assert!(!plan.exists(), "计划文件应清理");
        assert!(env.ssd_root.join("GameA").join("game.exe").exists(), "SSD 源不受影响");
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 运行态取消：只置标志，执行器在 writing 阶段收尾时清理暂存并置 cancelled
    #[test]
    fn archive_cancel_flag_cleans_staging_and_keeps_source() {
        let env = archive_env("ar_cancel_run");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA", "GameA");
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"hello");
        let task_id = archive_insert_task(&env, gid, "delete", None, "writing", "running");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(true));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();

        let (status, _stage, _failed, _warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "cancelled");
        assert!(env.ssd_root.join("GameA").join("game.exe").exists());
        for entry in std::fs::read_dir(&env.hdd_root).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.to_ascii_lowercase().starts_with(".sakumoving_"),
                "取消后残留临时文件：{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 暂停 → 恢复：writing 阶段重新从干净暂存开始并完成入库
    #[test]
    fn archive_pause_and_resume_rewrites_and_completes() {
        let env = archive_env("ar_pause");
        let gid = archive_game(&env.db, env.ssd_id, "GameA", "compact", "src-uuid");
        let _vid = archive_version(&env.db, gid, "GameA", "GameA");
        archive_put(&env.ssd_root.join("GameA").join("game.exe"), b"hello");
        let task_id = archive_insert_task(&env, gid, "delete", None, "writing", "queued");
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        let pause = Arc::new(AtomicBool::new(true));
        let cancel = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();
        let (status, stage, _failed, _warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "paused");
        assert_eq!(stage.as_deref(), Some("writing"));
        assert!(env.ssd_root.join("GameA").join("game.exe").exists());

        resume_task(&env.engine, task_id).unwrap();
        let task = load_task(&env.db, task_id).unwrap().unwrap();
        assert_eq!(task.status, "queued");
        let pause = Arc::new(AtomicBool::new(false));
        run_archive_task_in(&env.engine, None, &task, &pause, &cancel, &env.meta_root).unwrap();
        let (status, stage, _failed, warning) = archive_task_cols(&env.db, task_id);
        assert_eq!(status, "done", "stage={stage:?} warning={warning:?}");
        assert_eq!(
            std::fs::read(
                env.hdd_root
                    .join("GameA")
                    .join("SakuCompact")
                    .join("game.exe")
            )
            .unwrap(),
            b"hello"
        );
        assert!(!env.ssd_root.join("GameA").exists());
        let _ = std::fs::remove_dir_all(&env.dir);
    }

    /// 仅同步存档（keep_cache=true）重试出错回写任务时应保留 keep_cache=true 标志
    #[test]
    fn writeback_keep_cache_retry_preserves_flag() {
        let (base, pool, engine, old_task_id) = setup("wb_keep_retry");
        let pool_vroot = pool.join("R01").join("G001").join("Ver1");
        std::fs::create_dir_all(&pool_vroot).unwrap();
        engine
            .db
            .with(|conn| {
                conn.execute("DELETE FROM transfer_tasks WHERE id=?1", params![old_task_id])?;
                conn.execute(
                    "INSERT INTO cache_entries(repository_id, game_id, version_id, repo_no, dest_rel, size_bytes, file_count, status, created_at)
                     VALUES(1, 1, 1, 'R01', 'R01/G001/Ver1', 100, 1, 'ok', 'x')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO transfer_tasks(id, repository_id, game_id, version_id, repo_no, source_rel, dest_rel,
                        total_bytes, total_files, concurrency, direction, stage, status, keep_cache, created_at, updated_at)
                     VALUES(99, 1, 1, 1, 'R01', 'G001/Ver1', 'R01/G001/Ver1', 100, 1, 4, 'writeback', 'store', 'error', 1, 'x', 'x')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        let new_id = retry_task(&engine, 99).unwrap();
        let row = load_task(&engine.db, new_id).unwrap().unwrap();
        assert_eq!(row.direction, "writeback");
        assert!(row.keep_cache, "重试同步存档任务必须保留 keep_cache=true");
        let _ = std::fs::remove_dir_all(&base);
    }
}
