//! v0.8.0：SSD → HDD 统一串行写入与全量 Blake3 回读校验引擎。
//!
//! 设计要点（依据 0.8.0 方案 Phase 1）：
//! - **write / verify 分离**：`copy_tree_serial` 只负责写入（生产者读源并算源哈希、单线程消费者顺序写盘），
//!   `verify_tree_full` 负责从目标盘全量回读比对；上层按阶段推进，避免重复校验。
//! - **SSD 端（生产者线程）**：按相对路径排序逐个读取源文件，分块送入 bounded channel 控内存上限，
//!   边读边算源文件 Blake3。
//! - **HDD 端（消费者单线程）**：严格 1 个写入线程顺序创建目录、可选 `set_len` 预分配并顺序写盘。
//! - 校验失败返回 [`AppError::VerifyMismatch`]，携带不一致的文件清单；
//!   `retry_failed_files` 仅重传失败文件，供上层再次全量校验。
//! - 任何写入/校验错误都**不触碰源目录**（本模块只读源）。

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};

use crate::error::{AppError, AppResult};
use crate::models::{FailedFileDetail, VerifyFailureReason};
use crate::scanner::extend_path;

/// 默认分块大小（1 MiB）
pub const DEFAULT_CHUNK_SIZE: usize = 1 << 20;
/// 默认通道容量（块数）
pub const DEFAULT_BUFFER_CHUNKS: usize = 8;

/// 写入选项
#[derive(Debug, Clone, Copy)]
pub struct WriteOptions {
    /// 分块大小（字节）
    pub chunk_size: usize,
    /// 内存通道容量（块数，bounded channel）
    pub buffer_chunks: usize,
    /// 目标文件已存在时是否覆盖（archive 临时区用 false；writeback 合并覆写用 true）
    pub overwrite: bool,
    /// 是否先 `set_len` 预分配文件长度
    pub allocate: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            buffer_chunks: DEFAULT_BUFFER_CHUNKS,
            overwrite: false,
            allocate: true,
        }
    }
}

/// 已写入（并记录源哈希）的文件条目
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedFile {
    /// 相对根目录，`/` 分隔
    pub rel_path: String,
    /// 实际写入字节数（以源端实际读取为准）
    pub size_bytes: u64,
    /// 源端读取时计算的 Blake3（小写 hex）
    pub src_hash: String,
}

/// 写入进度（回调载荷）
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteProgress {
    pub total_bytes: u64,
    pub total_files: u64,
    pub written_bytes: u64,
    pub written_files: u64,
}

/// 拷贝结果：完成 / 暂停（文件边界）/ 取消
#[derive(Debug)]
pub enum CopyOutcome {
    Completed(Vec<CopiedFile>),
    Paused(Vec<CopiedFile>),
    Cancelled(Vec<CopiedFile>),
}

impl CopyOutcome {
    /// 不论完成 / 暂停 / 取消，取出已完整写入的文件清单
    pub fn files(self) -> Vec<CopiedFile> {
        match self {
            CopyOutcome::Completed(f)
            | CopyOutcome::Paused(f)
            | CopyOutcome::Cancelled(f) => f,
        }
    }

    pub fn is_completed(&self) -> bool {
        matches!(self, CopyOutcome::Completed(_))
    }
}

enum Msg {
    Start { rel_path: String, size: u64 },
    Chunk(Vec<u8>),
    End { hash: String, size: u64 },
    Stop { cancelled: bool },
}

struct OpenFile {
    file: File,
    rel_path: String,
    expected_size: u64,
}

/// 以「/」分隔的相对路径拼接绝对路径
fn join_rel(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

/// 符号链接 / junction 判定（与 scanner 保持一致）
fn is_reparse(meta: &std::fs::Metadata) -> bool {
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

/// 递归收集源文件（跳过符号链接 / junction），按相对路径排序保证写入顺序稳定
fn collect_files(root: &Path) -> AppResult<Vec<(String, u64)>> {
    if !root.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "源目录不存在或不可读：{}",
            root.display()
        )));
    }
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let rd = std::fs::read_dir(extend_path(&dir))?;
        for entry in rd {
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if is_reparse(&meta) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            // 内部临时目录（.SakuMoving_*）永不进入搬运 / 校验清单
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

/// 串行写入整棵目录树（**不做**回读校验，配合 [`verify_tree_full`] 使用）。
///
/// 返回 [`CopyOutcome`]；`Paused` / `Cancelled` 时返回已完整写完的文件清单。
/// 单文件读取 / 写入错误会立即中止并返回错误（源目录不受影响）。
pub fn copy_tree_serial(
    src_root: &Path,
    dst_root: &Path,
    opts: &WriteOptions,
    progress: &mut dyn FnMut(WriteProgress),
    pause: Option<Arc<AtomicBool>>,
    cancel: Option<Arc<AtomicBool>>,
) -> AppResult<CopyOutcome> {
    let files = collect_files(src_root)?;
    copy_files_serial(src_root, dst_root, &files, opts, progress, pause, cancel)
}

/// 仅重传校验失败的文件（覆盖目标），供上层合并清单后再次 `verify_tree_full`。
pub fn retry_failed_files(
    src_root: &Path,
    dst_root: &Path,
    failed: &[String],
    opts: &WriteOptions,
    progress: &mut dyn FnMut(WriteProgress),
    pause: Option<Arc<AtomicBool>>,
    cancel: Option<Arc<AtomicBool>>,
) -> AppResult<CopyOutcome> {
    let mut files = Vec::new();
    let mut missing = Vec::new();
    for rel in failed {
        let p = join_rel(src_root, rel);
        match std::fs::metadata(extend_path(&p)) {
            Ok(m) if m.is_file() => files.push((rel.clone(), m.len())),
            _ => missing.push(rel.clone()),
        }
    }
    if !missing.is_empty() {
        missing.sort();
        return Err(AppError::InvalidInput(format!(
            "源文件已不存在，无法重试：{}",
            missing.join("、")
        )));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut o = *opts;
    o.overwrite = true;
    copy_files_serial(src_root, dst_root, &files, &o, progress, pause, cancel)
}

/// 按后续处置动作对回读 I/O 错误进行分类
fn classify_io_error(e: &std::io::Error) -> (VerifyFailureReason, String) {
    match e.raw_os_error() {
        Some(code @ (225 | 226)) => {
            return (
                VerifyFailureReason::AvBlocked,
                format!("OS {code}: 文件被安全软件拦截或判定含风险"),
            );
        }
        Some(code @ (32 | 33)) => {
            return (
                VerifyFailureReason::Locked,
                format!("OS {code}: 文件正被其他进程占用"),
            );
        }
        _ => {}
    }
    match e.kind() {
        std::io::ErrorKind::NotFound => (
            VerifyFailureReason::Missing,
            format!("目标文件不存在 ({e})"),
        ),
        std::io::ErrorKind::PermissionDenied => (
            VerifyFailureReason::AccessDenied,
            format!("无权读取目标文件 ({e})"),
        ),
        _ => (VerifyFailureReason::IoError, format!("{e}")),
    }
}

/// 判断相对路径是否属于常见可执行 / 脚本 / 驱动文件（缺失时高度疑似被杀软隔离）
pub fn is_executable_like(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    [
        ".exe", ".dll", ".bat", ".cmd", ".com", ".scr", ".ps1", ".msi", ".sys",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// 生成给用户展示的校验失败分类摘要
pub fn summarize_verify_failures(details: &[FailedFileDetail]) -> String {
    if details.is_empty() {
        return "全量校验失败".to_string();
    }
    let mut av_blocked = 0usize;
    let mut missing = 0usize;
    let mut access_denied = 0usize;
    let mut locked = 0usize;
    let mut mismatch = 0usize;
    let mut unexpected_extra = 0usize;
    let mut io_error = 0usize;
    let mut suspect_av = false;

    for d in details {
        match d.reason {
            VerifyFailureReason::AvBlocked => {
                av_blocked += 1;
                suspect_av = true;
            }
            VerifyFailureReason::Missing => {
                missing += 1;
                if is_executable_like(&d.path) {
                    suspect_av = true;
                }
            }
            VerifyFailureReason::AccessDenied => access_denied += 1,
            VerifyFailureReason::Locked => locked += 1,
            VerifyFailureReason::SizeMismatch | VerifyFailureReason::HashMismatch => mismatch += 1,
            VerifyFailureReason::UnexpectedExtra => unexpected_extra += 1,
            VerifyFailureReason::IoError => io_error += 1,
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if av_blocked > 0 {
        parts.push(format!("{av_blocked} 个被杀软拦截"));
    }
    if missing > 0 {
        parts.push(format!("{missing} 个写入后缺失"));
    }
    if access_denied > 0 {
        parts.push(format!("{access_denied} 个拒绝访问"));
    }
    if locked > 0 {
        parts.push(format!("{locked} 个被占用"));
    }
    if mismatch > 0 {
        parts.push(format!("{mismatch} 个内容不一致"));
    }
    if unexpected_extra > 0 {
        parts.push(format!("{unexpected_extra} 个多余文件"));
    }
    if io_error > 0 {
        parts.push(format!("{io_error} 个读取失败"));
    }

    let mut msg = format!("全量校验失败：{}", parts.join("、"));
    if suspect_av {
        msg.push_str("（疑似被目标盘/NAS 杀软拦截，请检查白名单）");
    } else if locked > 0 && locked == details.len() {
        msg.push_str("（可稍后重试）");
    }
    msg
}

/// 格式化用于 SakuLog 的校验失败逐文件明细（最多输出 `limit` 条）
pub fn format_verify_log_details(details: &[FailedFileDetail], limit: usize) -> String {
    let total = details.len();
    let shown: Vec<String> = details
        .iter()
        .take(limit)
        .map(|d| {
            let reason = match d.reason {
                VerifyFailureReason::Missing => "missing",
                VerifyFailureReason::AvBlocked => "av_blocked",
                VerifyFailureReason::AccessDenied => "access_denied",
                VerifyFailureReason::Locked => "locked",
                VerifyFailureReason::SizeMismatch => "size_mismatch",
                VerifyFailureReason::HashMismatch => "hash_mismatch",
                VerifyFailureReason::UnexpectedExtra => "unexpected_extra",
                VerifyFailureReason::IoError => "io_error",
            };
            match &d.detail {
                Some(info) if !info.is_empty() => format!("{} [{}] {}", d.path, reason, info),
                _ => format!("{} [{}]", d.path, reason),
            }
        })
        .collect();
    if total > limit {
        format!("{} ... (共 {} 项)", shown.join("; "), total)
    } else {
        shown.join("; ")
    }
}

/// 全量 Blake3 回读校验。
///
/// 逐文件从 `root` 重新打开读取计算哈希，与 `manifest` 的源哈希 / 大小比对；
/// 缺失、拒访、损坏或内容不一致的文件全部按原因分类收集进 `VerifyMismatch.failed_details`。
/// 临时区出现 manifest 之外的文件同样记录为 `UnexpectedExtra`。
/// 全部通过返回 `Ok(())`。
pub fn verify_tree_full(
    root: &Path,
    manifest: &[CopiedFile],
    mut progress: Option<&mut dyn FnMut(u64, u64)>,
) -> AppResult<()> {
    let mut failed_details: Vec<FailedFileDetail> = Vec::new();
    let mut checked_bytes: u64 = 0;
    let mut checked_files: u64 = 0;

    let expected: std::collections::BTreeSet<&str> =
        manifest.iter().map(|f| f.rel_path.as_str()).collect();
    for f in manifest {
        let path = join_rel(root, &f.rel_path);
        match file_blake3(&path) {
            Ok((size, hash)) => {
                checked_bytes += size;
                checked_files += 1;
                if let Some(cb) = progress.as_deref_mut() {
                    cb(checked_bytes, checked_files);
                }
                if size != f.size_bytes {
                    failed_details.push(FailedFileDetail {
                        path: f.rel_path.clone(),
                        reason: VerifyFailureReason::SizeMismatch,
                        detail: Some(format!("预期 {} 字节，实际 {} 字节", f.size_bytes, size)),
                    });
                } else if hash != f.src_hash {
                    let s_prefix = &f.src_hash[..f.src_hash.len().min(8)];
                    let d_prefix = &hash[..hash.len().min(8)];
                    failed_details.push(FailedFileDetail {
                        path: f.rel_path.clone(),
                        reason: VerifyFailureReason::HashMismatch,
                        detail: Some(format!("Blake3 不一致 (源 {s_prefix}.. / 目标 {d_prefix}..)")),
                    });
                }
            }
            Err(e) => {
                let (reason, detail) = classify_io_error(&e);
                failed_details.push(FailedFileDetail {
                    path: f.rel_path.clone(),
                    reason,
                    detail: Some(detail),
                });
            }
        }
    }

    // 临时区只应存在 manifest 声明的文件；多出的视为异常
    if let Ok(extra) = collect_files(root) {
        for (rel, _) in extra {
            if !expected.contains(rel.as_str()) {
                failed_details.push(FailedFileDetail {
                    path: rel,
                    reason: VerifyFailureReason::UnexpectedExtra,
                    detail: Some("暂存区多出非源文件".into()),
                });
            }
        }
    }

    if failed_details.is_empty() {
        Ok(())
    } else {
        failed_details.sort_by(|a, b| a.path.cmp(&b.path));
        failed_details.dedup_by(|a, b| a.path == b.path);
        let failed_files = failed_details.iter().map(|d| d.path.clone()).collect();
        Err(AppError::VerifyMismatch {
            failed_files,
            failed_details,
        })
    }
}

fn file_blake3(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = File::open(extend_path(path))?;
    let size = f.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((size, hasher.finalize().to_hex().to_string()))
}

fn copy_files_serial(
    src_root: &Path,
    dst_root: &Path,
    files: &[(String, u64)],
    opts: &WriteOptions,
    progress: &mut dyn FnMut(WriteProgress),
    pause: Option<Arc<AtomicBool>>,
    cancel: Option<Arc<AtomicBool>>,
) -> AppResult<CopyOutcome> {
    let total_files = files.len() as u64;
    let total_bytes: u64 = files.iter().map(|(_, s)| *s).sum();
    std::fs::create_dir_all(extend_path(dst_root))?;

    let chunk_size = opts.chunk_size.max(1);
    let capacity = opts.buffer_chunks.max(1);
    let (tx, rx) = sync_channel::<Msg>(capacity);

    let stop = Arc::new(AtomicBool::new(false));
    let producer_err: Arc<Mutex<Option<AppError>>> = Arc::new(Mutex::new(None));

    let producer = {
        let src_root = src_root.to_path_buf();
        let files = files.to_vec();
        let stop = Arc::clone(&stop);
        let pause = pause.clone();
        let cancel = cancel.clone();
        let producer_err = Arc::clone(&producer_err);
        std::thread::spawn(move || {
            for (rel, size) in &files {
                if stop.load(Ordering::SeqCst) {
                    let _ = tx.send(Msg::Stop { cancelled: false });
                    return;
                }
                if pause.as_ref().map(|p| p.load(Ordering::SeqCst)).unwrap_or(false) {
                    let _ = tx.send(Msg::Stop { cancelled: false });
                    return;
                }
                if cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
                    let _ = tx.send(Msg::Stop { cancelled: true });
                    return;
                }

                let src = join_rel(&src_root, rel);
                let mut f = match File::open(extend_path(&src)) {
                    Ok(f) => f,
                    Err(e) => {
                        let _ = tx.send(Msg::Stop { cancelled: false });
                        *producer_err.lock().unwrap() = Some(AppError::Io(e));
                        return;
                    }
                };
                if tx
                    .send(Msg::Start {
                        rel_path: rel.clone(),
                        size: *size,
                    })
                    .is_err()
                {
                    return;
                }
                let mut hasher = blake3::Hasher::new();
                let mut buf = vec![0u8; chunk_size];
                let mut read_total: u64 = 0;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        let _ = tx.send(Msg::Stop { cancelled: false });
                        return;
                    }
                    if cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
                        let _ = tx.send(Msg::Stop { cancelled: true });
                        return;
                    }
                    let n = match f.read(&mut buf) {
                        Ok(n) => n,
                        Err(e) => {
                            let _ = tx.send(Msg::Stop { cancelled: false });
                            *producer_err.lock().unwrap() = Some(AppError::Io(e));
                            return;
                        }
                    };
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    read_total += n as u64;
                    if tx.send(Msg::Chunk(buf[..n].to_vec())).is_err() {
                        return;
                    }
                }
                let hash = hasher.finalize().to_hex().to_string();
                if tx
                    .send(Msg::End {
                        hash,
                        size: read_total,
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
    };

    // 消费者（当前线程）：严格单线程顺序写盘
    let mut out_files: Vec<CopiedFile> = Vec::new();
    let mut written_bytes: u64 = 0;
    let mut written_files: u64 = 0;
    let mut stop_signal: Option<bool> = None;
    let mut consumer_err: Option<AppError> = None;
    let mut cur: Option<OpenFile> = None;

    loop {
        match rx.recv() {
            Ok(Msg::Start { rel_path, size }) => {
                let dst = join_rel(dst_root, &rel_path);
                let opened: AppResult<File> = (|| {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(extend_path(parent))?;
                    }
                    let mut oo = OpenOptions::new();
                    oo.write(true);
                    if opts.overwrite {
                        oo.create(true).truncate(true);
                    } else {
                        oo.create_new(true);
                    }
                    let file = oo.open(extend_path(&dst))?;
                    if opts.allocate && size > 0 {
                        file.set_len(size)?;
                    }
                    Ok(file)
                })();
                match opened {
                    Ok(file) => {
                        cur = Some(OpenFile {
                            file,
                            rel_path,
                            expected_size: size,
                        });
                    }
                    Err(e) => {
                        consumer_err = Some(e);
                        break;
                    }
                }
            }
            Ok(Msg::Chunk(buf)) => {
                let Some(state) = cur.as_mut() else {
                    consumer_err = Some(AppError::Internal(
                        "写管线协议错误：在文件起始消息前收到数据块".into(),
                    ));
                    break;
                };
                if let Err(e) = state.file.write_all(&buf) {
                    consumer_err = Some(AppError::Io(e));
                    break;
                }
                written_bytes += buf.len() as u64;
                progress(WriteProgress {
                    total_bytes,
                    total_files,
                    written_bytes,
                    written_files,
                });
            }
            Ok(Msg::End { hash, size }) => {
                let Some(state) = cur.take() else {
                    consumer_err = Some(AppError::Internal(
                        "写管线协议错误：在文件起始消息前收到结束消息".into(),
                    ));
                    break;
                };
                // 源文件在复制期间长度变化时，以实际读取字节为准修正目标长度
                let finish = (|| -> std::io::Result<()> {
                    if size != state.expected_size {
                        state.file.set_len(size)?;
                    }
                    state.file.sync_all()
                })();
                if let Err(e) = finish {
                    consumer_err = Some(AppError::Io(e));
                    break;
                }
                out_files.push(CopiedFile {
                    rel_path: state.rel_path,
                    size_bytes: size,
                    src_hash: hash,
                });
                written_files += 1;
                progress(WriteProgress {
                    total_bytes,
                    total_files,
                    written_bytes,
                    written_files,
                });
            }
            Ok(Msg::Stop { cancelled }) => {
                stop_signal = Some(cancelled);
                break;
            }
            Err(_) => break,
        }
    }

    // 消费者提前退出时通知生产者停止，并等其线程退出
    stop.store(true, Ordering::SeqCst);
    drop(rx);
    let _ = producer.join();

    if let Some(e) = consumer_err {
        return Err(e);
    }
    if let Some(e) = producer_err.lock().unwrap().take() {
        return Err(e);
    }
    Ok(match stop_signal {
        Some(true) => CopyOutcome::Cancelled(out_files),
        Some(false) => CopyOutcome::Paused(out_files),
        None => CopyOutcome::Completed(out_files),
    })
}

/// 是否为容量不足类 I/O 错误（ENOSPC）：Windows 112 / Unix 28 / StorageFull
pub fn is_out_of_space(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::StorageFull || matches!(e.raw_os_error(), Some(112) | Some(28))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sakugame_hdd_writer_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn progress_noop(_: WriteProgress) {}

    fn run_copy(src: &Path, dst: &Path) -> CopyOutcome {
        copy_tree_serial(
            src,
            dst,
            &WriteOptions::default(),
            &mut progress_noop,
            None,
            None,
        )
        .unwrap()
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let p = join_rel(root, rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    #[test]
    fn write_and_verify_roundtrip() {
        let base = temp_base("ok");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "a.bin", b"alpha");
        write_file(&src, "sub/b.bin", &vec![7u8; 4096]);
        write_file(&src, "sub/deep/empty.dat", b"");

        let outcome = run_copy(&src, &dst);
        assert!(outcome.is_completed(), "正常拷贝应 Completed");
        let files = outcome.files();
        assert_eq!(files.len(), 3, "三个文件都应记录");
        assert_eq!(files[0].rel_path, "a.bin");
        assert_eq!(
            std::fs::read(dst.join("sub").join("b.bin")).unwrap(),
            vec![7u8; 4096]
        );
        assert!(dst.join("sub/deep/empty.dat").exists());
        verify_tree_full(&dst, &files, None).expect("全量校验应通过");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_detects_tamper_and_retry_repairs() {
        let base = temp_base("tamper");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "keep.bin", b"keep");
        write_file(&src, "sub/target.bin", &vec![9u8; 2048]);

        let files = run_copy(&src, &dst).files();
        // 手动篡改目标文件一个字节 → 校验必须失败并精确列出该文件
        let target = dst.join("sub").join("target.bin");
        let mut bytes = std::fs::read(&target).unwrap();
        bytes[100] ^= 0xFF;
        std::fs::write(&target, &bytes).unwrap();

        let err = verify_tree_full(&dst, &files, None).unwrap_err();
        let failed = match err {
            AppError::VerifyMismatch { failed_files, .. } => failed_files,
            other => panic!("应返回 VerifyMismatch，实际：{other:?}"),
        };
        assert_eq!(failed, vec!["sub/target.bin".to_string()]);

        // 仅重传失败文件 → 合并清单 → 再次全量校验通过
        let retried = retry_failed_files(
            &src,
            &dst,
            &failed,
            &WriteOptions::default(),
            &mut progress_noop,
            None,
            None,
        )
        .unwrap()
        .files();
        assert_eq!(retried.len(), 1);
        let mut merged = files;
        for rf in retried {
            if let Some(slot) = merged.iter_mut().find(|f| f.rel_path == rf.rel_path) {
                *slot = rf;
            } else {
                merged.push(rf);
            }
        }
        verify_tree_full(&dst, &merged, None).expect("重传后全量校验应通过");
        assert_eq!(std::fs::read(&target).unwrap(), vec![9u8; 2048]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_reports_missing_and_extra_files() {
        let base = temp_base("missing");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "a.bin", b"aaa");
        write_file(&src, "b.bin", b"bbb");
        let files = run_copy(&src, &dst).files();

        std::fs::remove_file(dst.join("b.bin")).unwrap();
        std::fs::write(dst.join("unexpected.txt"), b"x").unwrap();
        let err = verify_tree_full(&dst, &files, None).unwrap_err();
        let failed = match err {
            AppError::VerifyMismatch { failed_files, .. } => failed_files,
            other => panic!("应返回 VerifyMismatch，实际：{other:?}"),
        };
        assert_eq!(
            failed,
            vec!["b.bin".to_string(), "unexpected.txt".to_string()]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn overwrite_copies_into_existing_tree_and_keeps_other_files() {
        let base = temp_base("merge");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "BG/save.dat", b"NEW");
        write_file(&dst, "BG/save.dat", b"OLD");
        write_file(&dst, "BG/untouched.dat", b"KEEP");

        let mut opts = WriteOptions::default();
        opts.overwrite = true;
        let outcome = copy_tree_serial(
            &src,
            &dst,
            &opts,
            &mut progress_noop,
            None,
            None,
        )
        .unwrap();
        let files = outcome.files();
        assert_eq!(std::fs::read(dst.join("BG/save.dat")).unwrap(), b"NEW");
        assert_eq!(
            std::fs::read(dst.join("BG/untouched.dat")).unwrap(),
            b"KEEP",
            "未在本次清单中的既有文件必须保留"
        );
        // 合并树的全量校验清单必须同时包含既有未变更文件（上层由「复制既有 + 覆写」累积）
        let untouched = std::fs::read(dst.join("BG/untouched.dat")).unwrap();
        let mut all = files;
        all.push(CopiedFile {
            rel_path: "BG/untouched.dat".into(),
            size_bytes: untouched.len() as u64,
            src_hash: blake3::hash(&untouched).to_hex().to_string(),
        });
        verify_tree_full(&dst, &all, None).expect("覆盖写后全量校验通过");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_before_start_stops_without_writing_files() {
        let base = temp_base("cancel");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "a.bin", b"aaa");
        let cancel = Arc::new(AtomicBool::new(true));
        let outcome = copy_tree_serial(
            &src,
            &dst,
            &WriteOptions::default(),
            &mut progress_noop,
            None,
            Some(cancel),
        )
        .unwrap();
        assert!(matches!(outcome, CopyOutcome::Cancelled(_)));
        assert!(!dst.join("a.bin").exists(), "取消后不得写出文件");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn overwrite_disabled_rejects_existing_destination() {
        let base = temp_base("exists");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "a.bin", b"NEW");
        write_file(&dst, "a.bin", b"OLD");
        let err = copy_tree_serial(
            &src,
            &dst,
            &WriteOptions::default(),
            &mut progress_noop,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Io(_)), "目标已存在应返回 IO 错误：{err:?}");
        assert_eq!(std::fs::read(dst.join("a.bin")).unwrap(), b"OLD");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_classifies_reasons_and_summarizes_av_suspect() {
        let base = temp_base("classify");
        let src = base.join("src");
        let dst = base.join("dst");
        write_file(&src, "Tool/kmyHook.exe", b"exe-bytes");
        write_file(&src, "data.bin", b"12345");
        write_file(&src, "hash.bin", b"abcde");

        let files = run_copy(&src, &dst).files();
        // 1) 删除 exe 模拟杀软隔离；2) 截断 data.bin；3) 篡改 hash.bin 同长度；4) 多出 Thumbs.db
        std::fs::remove_file(dst.join("Tool/kmyHook.exe")).unwrap();
        std::fs::write(dst.join("data.bin"), b"12").unwrap();
        std::fs::write(dst.join("hash.bin"), b"abcfg").unwrap();
        std::fs::write(dst.join("Thumbs.db"), b"extra").unwrap();

        let err = verify_tree_full(&dst, &files, None).unwrap_err();
        let details = match err {
            AppError::VerifyMismatch { failed_details, .. } => failed_details,
            other => panic!("应返回 VerifyMismatch，实际：{other:?}"),
        };
        assert_eq!(details.len(), 4);
        let find = |p: &str| details.iter().find(|d| d.path == p).unwrap().reason;
        assert_eq!(find("Tool/kmyHook.exe"), VerifyFailureReason::Missing);
        assert_eq!(find("data.bin"), VerifyFailureReason::SizeMismatch);
        assert_eq!(find("hash.bin"), VerifyFailureReason::HashMismatch);
        assert_eq!(find("Thumbs.db"), VerifyFailureReason::UnexpectedExtra);

        let summary = summarize_verify_failures(&details);
        assert!(summary.contains("1 个写入后缺失"), "summary={summary}");
        assert!(summary.contains("2 个内容不一致"), "summary={summary}");
        assert!(summary.contains("1 个多余文件"), "summary={summary}");
        assert!(
            summary.contains("杀软拦截"),
            "可执行文件缺失应附带杀软拦截提示：{summary}"
        );

        let non_exe_summary = summarize_verify_failures(&[FailedFileDetail {
            path: "save.dat".into(),
            reason: VerifyFailureReason::HashMismatch,
            detail: None,
        }]);
        assert!(
            !non_exe_summary.contains("杀软拦截"),
            "普通文件哈希不一致不应误报杀软拦截：{non_exe_summary}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
