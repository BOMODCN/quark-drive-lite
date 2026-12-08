//! BOMODCN 二次开发追加：内置 Rust 原生分片下载引擎（AGPL-3.0-only）。
//!
//! 与原作者（xiaodianshiuwu）的专有引擎完全独立，本文件不引用、不修改其实现。
//!
//! 下载：用登录 Cookie 向夸克换取直链（普通网盘 `/file/download`、分享
//! `/share/sharepage/download`），再由本模块内的原生多连接 HTTP Range 引擎分片
//! 下载到本地，全程在本进程内完成，不依赖任何外部可执行文件或本地端口。
//!
//! 上传：原作者专有上传引擎不在本仓库中，因此本引擎不做上传，返回
//! `ENGINE_UNAVAILABLE`。

use crate::manager::{cancellable, err, io_err, net_err, Result, RunTelemetry, Task, TransferManager};
use futures_util::StreamExt;
use quark_core::Core;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub(crate) const ENGINE_KIND: &str = "rust-native";

const DRIVE_API: &str = "https://drive.quark.cn/1/clouddrive";
/// 与官方桌面客户端一致的 UA：直链签名绑定该 UA，网页 UA 更易被限速。
const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.56 Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 Channel/pckk_other_ch";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(400);
const CHECKPOINT_INTERVAL: Duration = Duration::from_millis(1500);
/// 单分片下限：1MB 让中小文件也能切出多条连接。
const MIN_CHUNK: u64 = 1024 * 1024;
/// 单任务连接上限，设置项 `downloadParallel` 最大可到此值。
const MAX_CONNECTIONS: u64 = 64;
/// 分片失败后的重试次数。
const RETRY_LIMIT: u32 = 3;
/// 超过该时长没有收到新字节，主动断开并重连续传。
const STALL_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) struct EngineState;

impl EngineState {
    pub(crate) fn new(_core: &Core) -> Result<Self> {
        Ok(Self)
    }
}

pub(crate) async fn run_download(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
) -> Result<()> {
    let task = manager.task(id)?;
    let local_dir = task
        .local_dir
        .clone()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| err("INVALID_ARG", "请选择下载目录"))?;
    let dir = PathBuf::from(&local_dir);
    tokio::fs::create_dir_all(&dir).await.map_err(io_err)?;

    let core = manager.inner.core.clone();
    // 每个分片走独立 HTTP/1.1 连接，避免多分片挤在同一个 HTTP/2 连接上互相拖慢。
    let http = reqwest::Client::builder()
        .http1_only()
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_max_idle_per_host(MAX_CONNECTIONS as usize)
        .pool_idle_timeout(Duration::from_secs(90))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(3600))
        .build()
        .map_err(net_err)?;

    let link_started = std::time::Instant::now();
    let cookie = refresh_cookie(&http, &core.cookie_header()).await;
    let mut link = cancellable(token, resolve_link(&http, &task, &cookie)).await?;
    tel.add_link_ms(link_started.elapsed().as_millis() as u64);

    let name = if task.name.is_empty() {
        link.name.clone()
    } else {
        task.name.clone()
    };
    if name.is_empty() {
        return Err(err("INVALID_ARG", "文件名无效，请重新创建下载任务"));
    }
    let final_path = dir.join(&name);
    let part_path = dir.join(format!(".{name}.qkpart"));

    let mut probe = cancellable(
        token,
        probe_link(&http, &link.url, &cookie, task.size.max(link.size)),
    )
    .await;
    if matches!(&probe, Err(error) if error.code == "LINK_EXPIRED") {
        // 探测阶段就发现直链过期：换一条新直链再探。
        link = cancellable(token, resolve_link(&http, &task, &cookie)).await?;
        probe = cancellable(
            token,
            probe_link(&http, &link.url, &cookie, task.size.max(link.size)),
        )
        .await;
    }
    let probe = probe?;
    let size = probe.size.max(link.size).max(task.size);
    let connections = connections(&core);
    let parallel = probe.ranges && size >= MIN_CHUNK;
    tel.set_size(size);
    tel.set_strategy(if parallel { "parallel" } else { "single" });
    tel.set_parallel(if parallel { connections as usize } else { 1 });

    // 下载中途直链失效时换新直链，并从已落盘偏移续传（只换一次，避免死循环）。
    let mut relinked = false;
    loop {
        let current = manager.task(id)?;
        let outcome = if parallel {
            download_parallel(
                manager,
                id,
                token,
                tel,
                &http,
                &link.url,
                &cookie,
                &part_path,
                &final_path,
                size,
                connections,
                &current,
            )
            .await
        } else {
            download_single(
                manager, id, token, tel, &http, &link.url, &cookie, &part_path, &final_path, size,
            )
            .await
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if error.code == "LINK_EXPIRED" && !relinked => {
                relinked = true;
                let fresh = manager.task(id)?;
                link = cancellable(token, resolve_link(&http, &fresh, &cookie)).await?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// 解析 `bytes start-end/total` 或 `bytes start-end/*`。
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let start = range.split('-').next()?.trim().parse::<u64>().ok()?;
    let total = total.trim();
    let total = if total == "*" {
        None
    } else {
        Some(total.parse::<u64>().ok()?)
    };
    Some((start, total))
}

struct Probe {
    size: u64,
    ranges: bool,
}

/// 用 `Range: bytes=0-0` 探测总大小与是否支持分片，避免依赖 HEAD。
async fn probe_link(http: &reqwest::Client, url: &str, cookie: &str, hint: u64) -> Result<Probe> {
    let response = http
        .get(url)
        .header("Cookie", cookie)
        .header("Referer", "https://pan.quark.cn/")
        .header("User-Agent", DESKTOP_UA)
        .header("Accept-Encoding", "identity")
        .header("Range", "bytes=0-0")
        .send()
        .await
        .map_err(net_err)?;
    let status = response.status();
    // 401/403/404/410/429 视为直链已失效，交给上层换一条新直链后续传。
    if matches!(status.as_u16(), 401 | 403 | 404 | 410 | 429) {
        return Err(err(
            "LINK_EXPIRED",
            format!("直链已被拒绝或过期（HTTP {status}），正在重新获取"),
        ));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.starts_with("text/html") {
        return Err(err(
            "LINK_EXPIRED",
            "直链返回的是网页而不是文件，通常是登录态失效，请在设置里重新登录后重试",
        ));
    }
    if status.as_u16() == 206 {
        if let Some(value) = response.headers().get(reqwest::header::CONTENT_RANGE) {
            if let Some((_, Some(total))) = value.to_str().ok().and_then(parse_content_range) {
                return Ok(Probe {
                    size: total,
                    ranges: true,
                });
            }
        }
        if let Some(len) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            return Ok(Probe {
                size: len.max(hint),
                ranges: true,
            });
        }
        return Ok(Probe {
            size: hint,
            ranges: true,
        });
    }
    if status.is_success() {
        let len = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        return Ok(Probe {
            size: len.unwrap_or(hint).max(hint),
            ranges: false,
        });
    }
    Err(err(
        "DOWNLOAD_FAILED",
        format!("下载直链不可用（HTTP {status}），请重新获取直链后重试"),
    ))
}

/// 断点续传：把已写完成的字节数存进任务 checkpoint，重启后按分片偏移续传。
fn resumed_offsets(task: &Task, size: u64, ranges: &[(u64, u64)]) -> Option<Vec<u64>> {
    let checkpoint = &task.checkpoint;
    if checkpoint["size"].as_u64() != Some(size) {
        return None;
    }
    let saved = checkpoint["done"].as_array()?;
    if saved.len() != ranges.len() {
        return None;
    }
    let mut offsets = Vec::with_capacity(saved.len());
    for (index, (start, end)) in ranges.iter().enumerate() {
        let done = saved[index].as_u64().unwrap_or(0);
        let capacity = end.saturating_sub(*start) + 1;
        offsets.push(done.min(capacity));
    }
    Some(offsets)
}

fn plan_ranges(size: u64, connections: u16) -> Vec<(u64, u64)> {
    let requested = (connections as u64).clamp(1, MAX_CONNECTIONS).max(1);
    let chunks = requested.min((size / MIN_CHUNK).max(1)).max(1);
    let base = size / chunks;
    let mut ranges = Vec::with_capacity(chunks as usize);
    let mut start = 0u64;
    for index in 0..chunks {
        let end = if index + 1 == chunks {
            size - 1
        } else {
            start + base - 1
        };
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

#[allow(clippy::too_many_arguments)]
async fn download_parallel(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    part_path: &PathBuf,
    final_path: &PathBuf,
    size: u64,
    connections: u16,
    task: &Task,
) -> Result<()> {
    let ranges = plan_ranges(size, connections);
    let part_len = std::fs::metadata(part_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let mut offsets = resumed_offsets(task, size, &ranges).unwrap_or_else(|| vec![0; ranges.len()]);
    // 续传要求临时文件尺寸与服务端一致，否则退回全量重下，避免写出错位文件。
    let resumed = offsets.iter().any(|done| *done > 0) && part_len == size;
    if !resumed {
        offsets = vec![0; ranges.len()];
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(part_path)
            .map_err(io_err)?;
        file.set_len(size).map_err(io_err)?;
    }
    tel.set_resumed(resumed);
    tel.set_chunk_size(
        ranges
            .first()
            .map(|(start, end)| end - start + 1)
            .unwrap_or(0),
    );

    let counters: Vec<Arc<AtomicU64>> = offsets
        .iter()
        .map(|done| Arc::new(AtomicU64::new(*done)))
        .collect();
    let total_done = Arc::new(AtomicU64::new(offsets.iter().sum::<u64>()));
    manager.progress_with_telemetry(id, offsets.iter().sum::<u64>(), size, Some(tel))?;

    let mut set = JoinSet::new();
    for (index, (start, end)) in ranges.iter().enumerate() {
        let already = offsets[index];
        let capacity = end - start + 1;
        if already >= capacity {
            continue;
        }
        let chunk_start = start + already;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(part_path)
            .map_err(io_err)?;
        let file = Arc::new(file);
        let http = http.clone();
        let url = url.to_owned();
        let cookie = cookie.to_owned();
        let counter = counters[index].clone();
        let total = total_done.clone();
        let token = token.clone();
        let chunk_end = *end;
        set.spawn(async move {
            fetch_range(
                &http, &url, &cookie, chunk_start, chunk_end, file, counter, total, &token,
            )
            .await
        });
    }

    supervise(manager, id, token, tel, &mut set, &counters, &total_done, size).await?;
    finalize(part_path, final_path)?;
    publish(manager, id, tel, final_path, size)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn download_single(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    part_path: &PathBuf,
    final_path: &PathBuf,
    size: u64,
) -> Result<()> {
    let response = http
        .get(url)
        .header("Cookie", cookie)
        .header("Referer", "https://pan.quark.cn/")
        .header("User-Agent", DESKTOP_UA)
        .header("Accept-Encoding", "identity")
        .send()
        .await
        .map_err(net_err)?;
    let status = response.status();
    if !status.is_success() {
        return Err(err(
            "DOWNLOAD_FAILED",
            format!("下载直链不可用（HTTP {status}），请重新获取直链后重试"),
        ));
    }
    let mut file = tokio::fs::File::create(part_path).await.map_err(io_err)?;
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    let mut last = std::time::Instant::now();
    loop {
        let next = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(err("ABORTED", "操作已停止")),
            next = stream.next() => next,
        };
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(net_err)?;
        tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(io_err)?;
        written += chunk.len() as u64;
        tel.add_wire_bytes(chunk.len() as u64);
        if last.elapsed() >= PROGRESS_INTERVAL {
            last = std::time::Instant::now();
            manager.progress_with_telemetry(id, written, size.max(written), Some(tel))?;
        }
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await.map_err(io_err)?;
    drop(file);
    finalize(part_path, final_path)?;
    publish(manager, id, tel, final_path, written)?;
    Ok(())
}

/// 并行下载的看门狗：滚动上报进度、周期性落断点、响应取消。
#[allow(clippy::too_many_arguments)]
async fn supervise(
    manager: &TransferManager,
    id: &str,
    token: &CancellationToken,
    tel: &Arc<RunTelemetry>,
    set: &mut JoinSet<Result<()>>,
    counters: &[Arc<AtomicU64>],
    total_done: &Arc<AtomicU64>,
    size: u64,
) -> Result<()> {
    let mut last_checkpoint = std::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                set.abort_all();
                return Err(err("ABORTED", "操作已停止"));
            }
            _ = tokio::time::sleep(PROGRESS_INTERVAL) => {
                let done = total_done.load(Ordering::Relaxed);
                manager.progress_with_telemetry(id, done.min(size), size.max(1), Some(tel))?;
                if last_checkpoint.elapsed() >= CHECKPOINT_INTERVAL {
                    last_checkpoint = std::time::Instant::now();
                    persist_checkpoint(manager, id, counters, size);
                }
            }
            joined = set.join_next() => {
                match joined {
                    None => return Ok(()),
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(error))) => {
                        set.abort_all();
                        persist_checkpoint(manager, id, counters, size);
                        return Err(error);
                    }
                    Some(Err(error)) => {
                        set.abort_all();
                        persist_checkpoint(manager, id, counters, size);
                        return Err(err("DOWNLOAD_FAILED", format!("下载分片异常终止：{error}")));
                    }
                }
            }
        }
    }
}

/// 把各分片已落盘字节写入任务断点，供暂停、重启与换直链后续传。
fn persist_checkpoint(
    manager: &TransferManager,
    id: &str,
    counters: &[Arc<AtomicU64>],
    size: u64,
) {
    let snapshot: Vec<u64> = counters
        .iter()
        .map(|counter| counter.load(Ordering::Relaxed))
        .collect();
    let _ = manager.update(
        id,
        |task| {
            task.checkpoint = json!({ "size": size, "done": snapshot });
        },
        false,
    );
}

#[allow(clippy::too_many_arguments)]
async fn fetch_range(
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    start: u64,
    end: u64,
    file: Arc<std::fs::File>,
    counter: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    token: &CancellationToken,
) -> Result<()> {
    let mut position = start;
    let mut attempt = 0u32;
    loop {
        if token.is_cancelled() {
            return Err(err("ABORTED", "操作已停止"));
        }
        match fetch_range_once(
            http, url, cookie, end, &file, &counter, &total, token, &mut position,
        )
        .await
        {
            Ok(()) => break,
            Err(failure) => {
                if token.is_cancelled() {
                    return Err(err("ABORTED", "操作已停止"));
                }
                if failure.relink {
                    return Err(err("LINK_EXPIRED", failure.message));
                }
                if !failure.retryable || attempt >= RETRY_LIMIT {
                    return Err(err("DOWNLOAD_FAILED", failure.message));
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(300 * u64::from(attempt))).await;
            }
        }
    }
    if position != end + 1 {
        return Err(err(
            "DOWNLOAD_FAILED",
            format!(
                "分片数据不完整（期望 {} 字节，实际 {} 字节），请重试",
                end + 1 - start,
                position - start
            ),
        ));
    }
    Ok(())
}

struct ChunkFailure {
    message: String,
    retryable: bool,
    /// 直链失效：不应重试同一条链接，而应重新获取直链。
    relink: bool,
}

impl ChunkFailure {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            relink: false,
        }
    }

    fn relink(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            relink: true,
        }
    }

    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            relink: false,
        }
    }
}

/// 拉取一个分片。`position` 会随写入推进，重试时从断点继续，实现分片级续传。
#[allow(clippy::too_many_arguments)]
async fn fetch_range_once(
    http: &reqwest::Client,
    url: &str,
    cookie: &str,
    end: u64,
    file: &Arc<std::fs::File>,
    counter: &Arc<AtomicU64>,
    total: &Arc<AtomicU64>,
    token: &CancellationToken,
    position: &mut u64,
) -> std::result::Result<(), ChunkFailure> {
    let response = http
        .get(url)
        .header("Cookie", cookie)
        .header("Referer", "https://pan.quark.cn/")
        .header("User-Agent", DESKTOP_UA)
        .header("Accept-Encoding", "identity")
        .header("Range", format!("bytes={}-{}", *position, end))
        .send()
        .await
        .map_err(|error| ChunkFailure::retryable(format!("分片连接失败：{error}")))?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403 | 404 | 410 | 429) {
        return Err(ChunkFailure::relink(format!(
            "分片直链已失效（HTTP {status}），正在重新获取"
        )));
    }
    if status.as_u16() != 206 {
        // 服务端忽略 Range 时重试没有意义，直接判定失败。
        return Err(ChunkFailure::fatal(format!(
            "CDN 未按分片响应（HTTP {status}），请重试"
        )));
    }
    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            _ = token.cancelled() => {
                return Err(ChunkFailure::fatal("操作已停止"));
            }
            result = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => match result {
                Ok(next) => next,
                Err(_) => return Err(ChunkFailure::retryable("分片传输停滞，正在重连")),
            },
        };
        let Some(chunk) = next else { break };
        let chunk = chunk
            .map_err(|error| ChunkFailure::retryable(format!("分片传输中断：{error}")))?;
        write_all_at(file, &chunk, *position).map_err(|error| {
            ChunkFailure::fatal(format!("写入分片数据失败：{error}"))
        })?;
        *position += chunk.len() as u64;
        counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        total.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "写入分片数据失败",
            ));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let written = file.write_at(buf, offset)?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "写入分片数据失败",
            ));
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

fn finalize(part_path: &PathBuf, final_path: &PathBuf) -> Result<()> {
    if final_path.exists() {
        std::fs::remove_file(final_path).map_err(io_err)?;
    }
    std::fs::rename(part_path, final_path).map_err(io_err)
}

fn publish(
    manager: &TransferManager,
    id: &str,
    tel: &Arc<RunTelemetry>,
    final_path: &PathBuf,
    size: u64,
) -> Result<()> {
    let actual = std::fs::metadata(final_path).map(|meta| meta.len()).unwrap_or(size);
    let published = final_path.to_string_lossy().into_owned();
    manager.update_durable(id, |task| {
        task.local_path = Some(published);
        if actual > 0 {
            task.size = actual;
        }
        task.checkpoint = json!({});
    })?;
    let _ = manager.progress_with_telemetry(id, actual, actual.max(1), Some(tel));
    Ok(())
}

pub(crate) async fn run_upload(
    _manager: &TransferManager,
    _id: &str,
    _token: &CancellationToken,
    _tel: &Arc<RunTelemetry>,
) -> Result<()> {
    Err(err(
        "ENGINE_UNAVAILABLE",
        "上传功能依赖原作者（xiaodianshiuwu）的专有上传引擎，未包含在本公开仓库中，因此当前版本暂不支持上传。",
    ))
}

pub(crate) async fn cleanup_download(task: &Task) -> Result<()> {
    let Some(local_dir) = task.local_dir.as_ref().filter(|dir| !dir.is_empty()) else {
        return Ok(());
    };
    let name = crate::protocol::safe_name(&task.name);
    if name.is_empty() {
        return Ok(());
    }
    let dir = PathBuf::from(local_dir);
    let part = dir.join(format!(".{name}.qkpart"));
    if tokio::fs::symlink_metadata(&part).await.is_ok() {
        let _ = tokio::fs::remove_file(&part).await;
    }
    Ok(())
}

struct Link {
    url: String,
    name: String,
    size: u64,
}

async fn resolve_link(http: &reqwest::Client, task: &Task, cookie: &str) -> Result<Link> {
    if let Some(share) = &task.share_context {
        // 分享直链必须带 stoken + fid_token_list 一一对应；share_id 是旧参数，服务端已不接受。
        let body = json!({
            "fid_list": [share.share_fid_token],
            "fid_token_list": [share.share_fid_token],
            "pwd_id": share.pwd_id,
            "stoken": share.stoken,
            "pdir_fid": "0",
            "scene": "link",
        });
        return post_link(http, "/share/sharepage/download", &body, cookie, None).await;
    }
    let fid = task
        .fid
        .clone()
        .filter(|fid| !fid.is_empty())
        .ok_or_else(|| err("INVALID_ARG", "缺少文件标识，请重新创建下载任务"))?;
    // 先要「加速下载」直链，被拒再退回最基础的请求体。
    let boosted = json!({
        "fids": [fid.clone()],
        "parse_mode": "speedup_download",
        "support_error_code": ["41060"],
    });
    let plain = json!({ "fids": [fid] });
    post_link(http, "/file/download", &boosted, cookie, Some(plain)).await
}

/// 时间戳 + 自增序号，绕开直链接口与中间层的缓存。
fn cache_buster() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!("{millis:x}{:x}", SEQ.fetch_add(1, Ordering::Relaxed))
}

async fn post_link(
    http: &reqwest::Client,
    path: &str,
    body: &Value,
    cookie: &str,
    fallback: Option<Value>,
) -> Result<Link> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let url = format!(
        "{DRIVE_API}{path}?pr=ucpro&fr=pc&uc_param_str=&__dt={}&__t={millis}",
        cache_buster()
    );
    let mut payloads = vec![body.clone()];
    if let Some(plain) = fallback {
        payloads.push(plain);
    }
    let mut last = err("DOWNLOAD_FAILED", "获取下载直链失败");
    for payload in payloads {
        for attempt in 0..2 {
            let response = http
                .post(&url)
                .header("Cookie", cookie)
                .header("Referer", "https://pan.quark.cn/")
                .header("Origin", "https://pan.quark.cn")
                .header("User-Agent", DESKTOP_UA)
                .header("Accept", "application/json, text/plain, */*")
                .json(&payload)
                .send()
                .await
                .map_err(net_err)?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                last = err("LINK_EXPIRED", "登录态已失效或直链被拒，请重新登录后重试");
                break;
            }
            let value: Value = response.json().await.map_err(net_err)?;
            let code = value["code"].as_i64().unwrap_or(-1);
            if code == 0 {
                let entry = value["data"]
                    .as_array()
                    .and_then(|list| list.first())
                    .ok_or_else(|| err("DOWNLOAD_FAILED", "未获取到下载直链，请稍后重试"))?;
                let url = entry["download_url"].as_str().unwrap_or("").trim().to_owned();
                if url.is_empty() {
                    return Err(err("DOWNLOAD_FAILED", "未获取到下载直链，请稍后重试"));
                }
                return Ok(Link {
                    url,
                    name: crate::protocol::safe_name(entry["file_name"].as_str().unwrap_or("")),
                    size: entry["size"].as_u64().unwrap_or(0),
                });
            }
            let message = value["message"].as_str().unwrap_or("").trim().to_owned();
            last = err(
                "DOWNLOAD_FAILED",
                format!(
                    "获取下载直链失败（HTTP {status} / 业务码 {code}）{}",
                    if message.is_empty() {
                        String::new()
                    } else {
                        format!("：{message}")
                    }
                ),
            );
            // 23018 为直链签名抖动，重试一次通常即可。
            if code == 23018 && attempt == 0 {
                continue;
            }
            break;
        }
    }
    Err(last)
}

/// 模拟 AList 的会话保活：去掉 `__puus` 后请求 `/config`，服务端会重新下发
/// `__puus`，合并后继续使用，避免长时间挂机后直链变 403。
async fn refresh_cookie(http: &reqwest::Client, cookie: &str) -> String {
    if cookie.is_empty() {
        return String::new();
    }
    let stripped = cookie_without(cookie, &["__puus"]);
    let probe = if stripped.is_empty() { cookie } else { &stripped };
    let response = http
        .get(format!("{DRIVE_API}/config"))
        .header("Cookie", probe)
        .header("Referer", "https://pan.quark.cn/")
        .header("User-Agent", DESKTOP_UA)
        .send()
        .await;
    let Ok(response) = response else {
        return cookie.to_owned();
    };
    let mut pairs = cookie_pairs(cookie);
    for raw in response.headers().get_all(reqwest::header::SET_COOKIE).iter() {
        let Ok(raw) = raw.to_str() else { continue };
        let Some(first) = raw.split(';').next() else { continue };
        let Some((name, value)) = first.split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        match pairs.iter_mut().find(|(key, _)| key == name) {
            Some(slot) => slot.1 = value.trim().to_owned(),
            None => pairs.push((name.to_owned(), value.trim().to_owned())),
        }
    }
    pairs
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn cookie_pairs(raw: &str) -> Vec<(String, String)> {
    raw.split(';')
        .filter_map(|part| {
            let (name, value) = part.trim().split_once('=')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_owned(), value.trim().to_owned()))
        })
        .collect()
}

fn cookie_without(raw: &str, drop: &[&str]) -> String {
    cookie_pairs(raw)
        .into_iter()
        .filter(|(name, _)| !drop.contains(&name.as_str()))
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn connections(core: &Core) -> u16 {
    core.settings()["downloadParallel"]
        .as_u64()
        .unwrap_or(16)
        .clamp(1, MAX_CONNECTIONS) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_kind_reports_native_engine() {
        assert_eq!(ENGINE_KIND, "rust-native");
    }

    #[test]
    fn cookie_helpers_round_trip() {
        let raw = "__puus=abc; b-user-id=xyz; __puus=def";
        assert_eq!(cookie_without(raw, &["__puus"]), "b-user-id=xyz");
        assert_eq!(cookie_pairs(raw).len(), 3);
    }

    #[test]
    fn content_range_and_chunk_plan_are_stable() {
        assert_eq!(
            parse_content_range("bytes 0-0/12345678"),
            Some((0, Some(12345678)))
        );
        assert_eq!(parse_content_range("bytes 0-0/*"), Some((0, None)));
        let ranges = plan_ranges(100 * 1024 * 1024, 4);
        assert_eq!(ranges.len(), 4);
        assert_eq!(ranges[0].0, 0);
        assert_eq!(ranges[ranges.len() - 1].1, 100 * 1024 * 1024 - 1);
        assert_eq!(plan_ranges(1024, 16).len(), 1);
    }
}
