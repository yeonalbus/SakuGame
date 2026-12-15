//! v0.9.0+：轻量本地运行日志与崩溃落盘（`<exe 同级>/SakuLog/sakugame-YYYY-MM-DD.log`）。
//!
//! 设计约束：
//! - 零新增外部依赖，复用 `chrono::Local`；
//! - 单文件软上限 10 MiB，超过后仅写入一次截断提示并停止追加；
//! - 启动时清理超过 14 天的历史 `sakugame-YYYY-MM-DD.log`，不碰其他文件；
//! - 若日志目录不可创建或不可写，静默降级为 no-op，绝不阻断应用启动；
//! - 注册 `std::panic::set_hook`，在 `panic = "abort"` 终止前将崩溃堆栈/位置写入日志。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::{Local, NaiveDate};

use crate::error::{AppError, AppResult};

/// 单日日志文件软上限（10 MiB）
const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// 历史日志保留天数（含当日）
const KEEP_DAYS: i64 = 14;

/// 返回 `<exe 同级>/SakuLog` 路径。
pub fn saku_log_root() -> AppResult<PathBuf> {
    let exe = std::env::current_exe().map_err(AppError::Io)?;
    let dir = exe
        .parent()
        .ok_or_else(|| AppError::Internal("无法定位 sakugame.exe 所在目录".into()))?;
    Ok(dir.join("SakuLog"))
}

struct LoggerInner {
    dir: PathBuf,
    current_date: String,
    file: Option<File>,
    written_bytes: u64,
    capped: bool,
}

impl LoggerInner {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            current_date: String::new(),
            file: None,
            written_bytes: 0,
            capped: false,
        }
    }

    fn write_formatted(&mut self, date_str: &str, line: &str) {
        if self.current_date != date_str || self.file.is_none() {
            self.rotate_to(date_str);
        }
        if self.capped {
            return;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let bytes = line.as_bytes();
        if self.written_bytes + bytes.len() as u64 > MAX_FILE_BYTES {
            let notice = format!(
                "[{}] [WARN] [logger] 今日日志文件已达 {} MiB 上限，后续日志已截断\n",
                Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                MAX_FILE_BYTES / (1024 * 1024)
            );
            let _ = file.write_all(notice.as_bytes());
            let _ = file.flush();
            self.capped = true;
            return;
        }
        if file.write_all(bytes).is_ok() {
            let _ = file.flush();
            self.written_bytes += bytes.len() as u64;
        }
    }

    fn rotate_to(&mut self, date_str: &str) {
        self.file = None;
        self.current_date = date_str.to_string();
        self.written_bytes = 0;
        self.capped = false;

        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let path = self.dir.join(format!("sakugame-{date_str}.log"));
        let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) else {
            return;
        };
        let existing_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.written_bytes = existing_len;
        self.capped = existing_len >= MAX_FILE_BYTES;
        self.file = Some(file);
    }
}

static LOGGER: OnceLock<Mutex<LoggerInner>> = OnceLock::new();
static PANIC_HOOK_SET: OnceLock<()> = OnceLock::new();

/// 初始化全局日志器并安装 panic hook。可安全重复调用。
pub fn init(version: &str) {
    let Ok(dir) = saku_log_root() else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    cleanup_old_logs(&dir, Local::now().date_naive(), KEEP_DAYS);

    let _ = LOGGER.get_or_init(|| Mutex::new(LoggerInner::new(dir.clone())));

    PANIC_HOOK_SET.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("unnamed");
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            log_line(
                "PANIC",
                "panic",
                &format!("thread={thread_name} at {location} | {payload}"),
            );
            prev(info);
        }));
    });

    info(
        "app",
        &format!(
            "SakuGame v{} 启动 (os={}, arch={})",
            version,
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
}

/// 清理超过 `keep_days` 天的 `sakugame-YYYY-MM-DD.log` 文件。
fn cleanup_old_logs(dir: &Path, today: NaiveDate, keep_days: i64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = today - chrono::Duration::days(keep_days - 1);
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(date_part) = name
            .strip_prefix("sakugame-")
            .and_then(|s| s.strip_suffix(".log"))
        else {
            continue;
        };
        if let Ok(file_date) = NaiveDate::parse_from_str(date_part, "%Y-%m-%d") {
            if file_date < cutoff {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn format_line(level: &str, target: &str, message: &str) -> (String, String) {
    let now = Local::now();
    let date_str = now.format("%Y-%m-%d").to_string();
    let ts = now.format("%Y-%m-%d %H:%M:%S%.3f");
    // 压平换行符，确保单条日志占一行，便于 grep 与用户复制
    let clean_msg = message
        .replace('\r', "")
        .replace('\n', " \\n ");
    let line = format!("[{ts}] [{level}] [{target}] {clean_msg}\n");
    (date_str, line)
}

pub fn log_line(level: &str, target: &str, message: &str) {
    let Some(lock) = LOGGER.get() else {
        return;
    };
    let (date_str, line) = format_line(level, target, message);
    if let Ok(mut guard) = lock.lock() {
        guard.write_formatted(&date_str, &line);
    }
}

pub fn info(target: &str, message: &str) {
    log_line("INFO", target, message);
}

pub fn warn(target: &str, message: &str) {
    log_line("WARN", target, message);
}

pub fn error(target: &str, message: &str) {
    log_line("ERROR", target, message);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_logger_test_{}_{}_{}",
            label,
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_formatted_log_line_to_daily_file() {
        let dir = temp_dir("write");
        let mut inner = LoggerInner::new(dir.clone());
        let (date_str, line) = format_line("INFO", "test", "hello\nworld");
        inner.write_formatted(&date_str, &line);

        let log_path = dir.join(format!("sakugame-{date_str}.log"));
        let content = fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("[INFO] [test] hello \\n world"));
        assert_eq!(content.lines().count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_removes_expired_logs_and_keeps_recent_and_unrelated() {
        let dir = temp_dir("cleanup");
        let today = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let old_file = dir.join("sakugame-2026-12-01.log"); // 14 天前（cutoff=12-02），应删
        let boundary_file = dir.join("sakugame-2026-12-02.log"); // 边界（含当日共 14 天），保留
        let today_file = dir.join("sakugame-2026-12-15.log");
        let unrelated = dir.join("other-notes.txt");

        for p in [&old_file, &boundary_file, &today_file, &unrelated] {
            fs::write(p, b"x").unwrap();
        }

        cleanup_old_logs(&dir, today, 14);

        assert!(!old_file.exists(), "超过 14 天的日志应被清理");
        assert!(boundary_file.exists(), "第 14 天边界日志应保留");
        assert!(today_file.exists(), "当日日志应保留");
        assert!(unrelated.exists(), "非 sakugame-YYYY-MM-DD.log 文件不得误删");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stops_appending_after_file_size_cap() {
        let dir = temp_dir("cap");
        let date_str = "2026-12-15";
        let log_path = dir.join(format!("sakugame-{date_str}.log"));
        // 预先写入接近上限的大小
        let prefill = vec![b'a'; (MAX_FILE_BYTES - 10) as usize];
        fs::write(&log_path, prefill).unwrap();

        let mut inner = LoggerInner::new(dir.clone());
        inner.write_formatted(date_str, "[2026-12-15 00:00:00.000] [INFO] [t] overflow\n");
        assert!(inner.capped, "超出上限后应标记 capped");

        let len_after_cap = fs::metadata(&log_path).unwrap().len();
        inner.write_formatted(date_str, "[2026-12-15 00:00:01.000] [INFO] [t] ignored\n");
        let len_after_second = fs::metadata(&log_path).unwrap().len();
        assert_eq!(len_after_cap, len_after_second, "达到上限后不得继续追加");

        let _ = fs::remove_dir_all(&dir);
    }
}
