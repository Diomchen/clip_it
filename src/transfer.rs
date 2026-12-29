use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Read as _, Seek as _, Write as _},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex as AsyncMutex, mpsc},
    time,
};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::{
    clipboard::{ClipboardBridge, ImageApplyMode},
    config::{
        AppConfig, Identity, PairedDevice, PairedDevices, ReceivePolicy, TrustedDevice,
        TrustedDevices,
    },
    confirmation::{self, Decision, IncomingSummary},
    feedback::{FeedbackReporter, SyncDirection, SyncItemKind},
    protocol::{
        BenchmarkRequest, ChunkRange, ClipboardText, CompleteTransfer, ConnectionUpdate, EntryKind,
        FileChunk, FileEntry, MAX_CLIPBOARD_TEXT_BYTES, MAX_MANIFEST_BYTES, Manifest,
        PROTOCOL_VERSION, Ping, Pong, Request, Response, SenderIdentity, TransferIntent,
    },
};

const BUFFER_SIZE: usize = 512 * 1024;
const BENCHMARK_BUFFER_SIZE: usize = 1024 * 1024;
const PIPELINE_BUFFERS: usize = 4;
const CHUNK_SIZE: u32 = 32 * 1024 * 1024;
const PARALLEL_STREAMS: usize = 4;
const MAX_BENCHMARK_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(120);
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(15);
const CHUNK_IO_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CHUNK_MAX_ATTEMPTS: u32 = 3;
const CHUNK_RETRY_BASE: Duration = Duration::from_millis(250);
const CHUNK_RETRY_MAX: Duration = Duration::from_secs(2);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(15);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const STALE_PARTIAL_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CLIPBOARD_RECEIVE_CACHE_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const CLIPBOARD_RECEIVE_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const INCOMING_DIR_PREFIX: &str = "Incoming-";
const PARTIAL_FILE_SUFFIX: &str = ".clipit-part";
const RESUME_FILE_NAME: &str = ".clipit-resume.json";
const RESUME_TMP_FILE_NAME: &str = ".clipit-resume.json.tmp";
const RESUME_LOG_FILE_NAME: &str = ".clipit-resume.log";

pub(crate) fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    let shift = attempt.min(10);
    let factor = 1_u32 << shift;
    base.saturating_mul(factor).min(max)
}

pub(crate) fn configure_tcp_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    let keepalive = keepalive.with_retries(3);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

#[derive(Debug)]
pub struct TransferReceipt {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug)]
pub struct BenchmarkReceipt {
    pub bytes: u64,
    pub elapsed: Duration,
    pub gigabits_per_second: f64,
}

#[derive(Clone, Default)]
pub(crate) struct TransferRegistry {
    sessions: Arc<AsyncMutex<HashMap<Uuid, Arc<AsyncMutex<ReceiveSession>>>>>,
}

impl TransferRegistry {
    pub(crate) async fn active_transfer_roots(&self) -> HashSet<PathBuf> {
        let sessions: Vec<Arc<AsyncMutex<ReceiveSession>>> =
            self.sessions.lock().await.values().cloned().collect();
        let mut roots = HashSet::with_capacity(sessions.len());
        for session in sessions {
            roots.insert(session.lock().await.transfer_root.clone());
        }
        roots
    }

    pub(crate) async fn prune_stale_sessions(&self) {
        prune_stale_sessions(self, SESSION_IDLE_TIMEOUT).await;
    }
}

struct ReceiveSession {
    manifest: Manifest,
    safe_entries: Vec<PathBuf>,
    transfer_root: PathBuf,
    is_staged_clipboard_image: bool,
    resume_path: PathBuf,
    resume_log_path: PathBuf,
    resume_io: Arc<AsyncMutex<()>>,
    fingerprint: String,
    completed: HashSet<ChunkRange>,
    last_activity: Instant,
}

#[derive(Clone)]
struct DeviceStores {
    identity: Identity,
    clipboard_sync: bool,
    trusted: TrustedDevices,
    paired: PairedDevices,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResumeState {
    transfer_id: Uuid,
    fingerprint: String,
    completed: Vec<ChunkRange>,
}

pub async fn receive_loop(
    listener: &TcpListener,
    registry: &TransferRegistry,
    config: AppConfig,
    policy: ReceivePolicy,
    clipboard: ClipboardBridge,
    feedback: FeedbackReporter,
) -> Result<()> {
    let download_dir = Arc::new(config.download_dir);
    let clipboard_cache_dir = Arc::new(crate::clipboard::received_image_cache_dir());
    let devices = DeviceStores {
        identity: config.identity,
        clipboard_sync: config.settings.clipboard_sync,
        trusted: config.trusted_devices,
        paired: config.paired_devices,
    };

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                eprintln!("接收连接失败，将重试: {error}");
                time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let download_dir = Arc::clone(&download_dir);
        let clipboard_cache_dir = Arc::clone(&clipboard_cache_dir);
        let devices = devices.clone();
        let clipboard = clipboard.clone();
        let registry = registry.clone();
        let feedback = feedback.clone();
        tokio::spawn(async move {
            if let Err(error) = receive_one(
                stream,
                peer,
                &download_dir,
                &clipboard_cache_dir,
                policy,
                &devices,
                &clipboard,
                &registry,
                &feedback,
            )
            .await
            {
                eprintln!("来自 {peer} 的传输失败: {error:#}");
            }
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn receive_one(
    mut stream: TcpStream,
    peer: SocketAddr,
    download_dir: &Path,
    clipboard_cache_dir: &Path,
    policy: ReceivePolicy,
    devices: &DeviceStores,
    clipboard: &ClipboardBridge,
    registry: &TransferRegistry,
    feedback: &FeedbackReporter,
) -> Result<()> {
    configure_tcp_stream(&stream);
    let request: Request = time::timeout(Duration::from_secs(10), read_json(&mut stream))
        .await
        .context("等待传输请求超时")??;
    match request {
        Request::FileTransfer(manifest) => {
            receive_files(
                stream,
                peer,
                download_dir,
                clipboard_cache_dir,
                policy,
                devices,
                registry,
                feedback,
                manifest,
            )
            .await
        }
        Request::ClipboardText(message) => {
            receive_clipboard_text(stream, peer, devices, clipboard, feedback, message).await
        }
        Request::Ping(message) => receive_ping(stream, devices, message).await,
        Request::Connection(message) => receive_connection(stream, &devices.paired, message).await,
        Request::FileChunk(chunk) => receive_file_chunk(stream, registry, feedback, chunk).await,
        Request::CompleteTransfer(message) => {
            complete_transfer(stream, registry, clipboard, feedback, message).await
        }
        Request::Benchmark(message) => receive_benchmark(stream, message).await,
    }
}

pub async fn local_ready(identity: &Identity, pid: Option<u32>) -> bool {
    let target = SocketAddr::from(([127, 0, 0, 1], identity.transfer_port));
    probe(target, identity).await.is_ok_and(|pong| {
        pong.receiver_id == Some(identity.id) && pid.is_none_or(|id| pong.process_id == Some(id))
    })
}

pub async fn probe(target: SocketAddr, sender: &Identity) -> Result<Pong> {
    probe_with_timeout(target, sender, PROBE_TIMEOUT).await
}

pub async fn probe_with_timeout(
    target: SocketAddr,
    sender: &Identity,
    timeout: Duration,
) -> Result<Pong> {
    time::timeout(timeout, async {
        let mut stream = connect_with_timeout(target, timeout).await?;
        write_json(
            &mut stream,
            &Request::Ping(Ping {
                version: PROTOCOL_VERSION,
                sender: sender_identity(sender),
            }),
        )
        .await?;
        let pong: Pong = read_json(&mut stream).await?;
        if !pong.ok || pong.message != "pong" {
            bail!("不是可用的 ClipIt 文件服务");
        }
        Ok(pong)
    })
    .await
    .context("文件服务无响应")?
}

async fn receive_ping(mut stream: TcpStream, devices: &DeviceStores, message: Ping) -> Result<()> {
    if message.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", message.version);
    }
    validate_sender(&message.sender)?;
    let local = stream.peer_addr()?.ip().is_loopback();
    // Tray health checks must not depend on a config lock or disk I/O.
    let paired = if local && message.sender.id == devices.identity.id {
        false
    } else {
        let store = devices.paired.clone();
        tokio::task::spawn_blocking(move || store.list())
            .await??
            .iter()
            .any(|d| d.id == message.sender.id)
    };
    write_json_timeout(
        &mut stream,
        &Pong {
            ok: true,
            message: "pong".into(),
            receiver_id: Some(devices.identity.id),
            name: Some(devices.identity.name.clone()),
            emoji: Some(devices.identity.emoji.clone()),
            platform: crate::protocol::Platform::current(),
            process_id: local.then(std::process::id),
            paired: Some(paired),
            clipboard_sync: Some(devices.clipboard_sync),
        },
        CONTROL_IO_TIMEOUT,
    )
    .await
}

async fn receive_connection(
    mut stream: TcpStream,
    paired_devices: &PairedDevices,
    message: ConnectionUpdate,
) -> Result<()> {
    if message.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", message.version);
    }
    if let Err(error) =
        validate_sender(&message.sender).and_then(|_| validate_emoji(&message.emoji))
    {
        send_response(&mut stream, false, &error.to_string(), 0, 0).await?;
        return Err(error);
    }
    if message.connected {
        // A network request alone must never subscribe another machine to
        // files copied on this computer. Existing links survive restarts.
        let known = paired_devices
            .list()?
            .iter()
            .any(|d| d.id == message.sender.id);
        if !known
            && !matches!(
                time::timeout(
                    CONFIRMATION_TIMEOUT,
                    confirmation::pair(&message.sender, stream.peer_addr()?)
                )
                .await,
                Ok(Ok(true))
            )
        {
            return send_response(&mut stream, false, "对方未同意配对或确认超时", 0, 0).await;
        }
        let mut device = PairedDevice::new(message.sender.id, message.sender.name, message.emoji);
        let ip = stream.peer_addr()?.ip();
        device.addr = message
            .transfer_port
            .filter(|port| *port != 0)
            .map(|port| SocketAddr::new(ip, port));
        paired_devices.add(device)?;
    } else {
        paired_devices.remove(message.sender.id)?;
    }
    send_response(&mut stream, true, "connection updated", 0, 0).await
}

async fn receive_clipboard_text(
    mut stream: TcpStream,
    peer: SocketAddr,
    devices: &DeviceStores,
    clipboard: &ClipboardBridge,
    feedback: &FeedbackReporter,
    message: ClipboardText,
) -> Result<()> {
    if message.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", message.version);
    }
    if let Err(error) = validate_sender(&message.sender) {
        send_response(&mut stream, false, &error.to_string(), 0, 0).await?;
        return Err(error);
    }
    if message.event_id.is_nil() || message.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        send_response(&mut stream, false, "剪贴板内容无效或过大", 0, 0).await?;
        bail!("invalid clipboard text message");
    }

    let paired = match devices.paired.list() {
        Ok(devices) => devices.iter().any(|device| device.id == message.sender.id),
        Err(error) => {
            send_response(&mut stream, false, "读取配对设备失败", 0, 0).await?;
            return Err(error);
        }
    };
    if !devices.clipboard_sync || !paired {
        return send_response(&mut stream, false, "未开启文字同步或设备尚未配对", 0, 0).await;
    }

    let clipboard = clipboard.clone();
    let text = message.text.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || clipboard.apply_text(&text))
        .await
        .context("剪贴板写入任务异常退出")
        .and_then(|result| result)
    {
        feedback.failed(
            SyncDirection::Incoming,
            SyncItemKind::Text,
            format!("写入来自 {} 的文本失败", message.sender.name),
        );
        send_response(
            &mut stream,
            false,
            &format!("写入系统剪贴板失败: {error}"),
            0,
            0,
        )
        .await?;
        return Err(error);
    }
    feedback.succeeded(
        SyncDirection::Incoming,
        SyncItemKind::Text,
        format!("已接收来自 {} 的文本，可直接粘贴", message.sender.name),
    );
    send_response(
        &mut stream,
        true,
        "clipboard updated",
        0,
        message.text.len() as u64,
    )
    .await?;
    println!(
        "已同步来自 {} ({}) 的文本剪贴板（{} 字节）",
        message.sender.name,
        peer,
        message.text.len()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn receive_files(
    mut stream: TcpStream,
    peer: SocketAddr,
    download_dir: &Path,
    clipboard_cache_dir: &Path,
    policy: ReceivePolicy,
    devices: &DeviceStores,
    registry: &TransferRegistry,
    feedback: &FeedbackReporter,
    manifest: Manifest,
) -> Result<()> {
    if manifest.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", manifest.version);
    }

    let safe_entries = match validate_manifest(&manifest) {
        Ok(entries) => entries,
        Err(error) => {
            send_response(&mut stream, false, &error.to_string(), 0, 0).await?;
            return Err(error);
        }
    };

    let total_bytes = manifest
        .files
        .iter()
        .try_fold(0_u64, |total, entry| total.checked_add(entry.size))
        .context("传输总大小溢出")?;
    if manifest.intent == TransferIntent::Clipboard
        && (!devices.clipboard_sync
            || !devices
                .paired
                .list()?
                .iter()
                .any(|d| d.id == manifest.sender.id))
    {
        return send_response(&mut stream, false, "未开启文件同步或设备尚未配对", 0, 0).await;
    }
    let authorized = match authorize_transfer(
        policy,
        &devices.trusted,
        &manifest.sender,
        peer,
        &manifest.files,
        total_bytes,
    )
    .await
    {
        Ok(authorized) => authorized,
        Err(error) => {
            send_response(&mut stream, false, "无法完成接收确认", 0, 0).await?;
            return Err(error);
        }
    };
    if !authorized {
        send_response(&mut stream, false, "接收端未授权此次传输", 0, 0).await?;
        println!(
            "已拒绝来自 {} ({}, {}) 的传输",
            manifest.sender.name, manifest.sender.id, peer
        );
        return Ok(());
    }

    let session =
        prepare_receive_session(download_dir, clipboard_cache_dir, manifest, safe_entries).await?;
    let missing_chunks = {
        let session = session.lock().await;
        expected_chunks(&session.manifest)
            .into_iter()
            .filter(|chunk| !session.completed.contains(chunk))
            .collect::<Vec<_>>()
    };
    let (transfer_id, sender_name, file_count, is_staged_clipboard_image) = {
        let session = session.lock().await;
        let files = session
            .manifest
            .files
            .iter()
            .filter(|entry| entry.kind == EntryKind::File)
            .count();
        (
            session.manifest.transfer_id,
            session.manifest.sender.name.clone(),
            files,
            session.is_staged_clipboard_image,
        )
    };
    prune_stale_sessions(registry, SESSION_IDLE_TIMEOUT).await;
    registry
        .sessions
        .lock()
        .await
        .insert(transfer_id, Arc::clone(&session));
    if is_staged_clipboard_image {
        feedback.started(
            SyncDirection::Incoming,
            SyncItemKind::Image,
            format!("正在接收来自 {sender_name} 的图片…"),
        );
    } else {
        feedback.started(
            SyncDirection::Incoming,
            SyncItemKind::Files,
            format!("正在接收来自 {sender_name} 的 {file_count} 个文件…"),
        );
    }
    write_json_timeout(
        &mut stream,
        &Response {
            ok: true,
            message: if missing_chunks.is_empty() {
                "ready to finalize".into()
            } else {
                "ready".into()
            },
            files: 0,
            bytes: 0,
            missing_chunks,
            elapsed_micros: 0,
        },
        CONTROL_IO_TIMEOUT,
    )
    .await
}

async fn prune_stale_sessions(registry: &TransferRegistry, max_idle: Duration) {
    let entries: Vec<(Uuid, Arc<AsyncMutex<ReceiveSession>>)> = registry
        .sessions
        .lock()
        .await
        .iter()
        .map(|(id, session)| (*id, Arc::clone(session)))
        .collect();
    let mut expired = Vec::new();
    for (id, session) in entries {
        if let Ok(guard) = session.try_lock()
            && guard.last_activity.elapsed() > max_idle
        {
            expired.push(id);
        }
    }
    if !expired.is_empty() {
        let mut sessions = registry.sessions.lock().await;
        for id in expired {
            sessions.remove(&id);
        }
    }
}

fn is_staged_clipboard_image_manifest(manifest: &Manifest, safe_entries: &[PathBuf]) -> bool {
    manifest.intent == TransferIntent::Clipboard
        && manifest.files.len() == 1
        && manifest.files[0].kind == EntryKind::File
        && safe_entries.len() == 1
        && safe_entries[0].components().count() == 1
        && crate::clipboard::is_staged_clipboard_image(safe_entries)
}

async fn prepare_receive_session(
    download_dir: &Path,
    clipboard_cache_dir: &Path,
    manifest: Manifest,
    safe_entries: Vec<PathBuf>,
) -> Result<Arc<AsyncMutex<ReceiveSession>>> {
    let is_staged_clipboard_image = is_staged_clipboard_image_manifest(&manifest, &safe_entries);
    let base_dir = if is_staged_clipboard_image {
        clipboard_cache_dir
    } else {
        download_dir
    };
    let transfer_root = base_dir.join(format!(
        "{INCOMING_DIR_PREFIX}{}",
        manifest.transfer_id.simple()
    ));
    fs::create_dir_all(&transfer_root).await?;
    let resume_path = transfer_root.join(RESUME_FILE_NAME);
    let resume_log_path = transfer_root.join(RESUME_LOG_FILE_NAME);
    let fingerprint = manifest_fingerprint(&manifest)?;
    let mut completed = load_resume(
        &resume_path,
        &resume_log_path,
        manifest.transfer_id,
        &fingerprint,
    )
    .await?;

    for (index, (entry, relative_path)) in manifest.files.iter().zip(&safe_entries).enumerate() {
        let destination = transfer_root.join(relative_path);
        match entry.kind {
            EntryKind::Directory => fs::create_dir_all(&destination).await?,
            EntryKind::File => {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent).await?;
                }
                if fs::metadata(&destination)
                    .await
                    .is_ok_and(|metadata| metadata.len() == entry.size)
                {
                    completed.extend(chunks_for_file(index as u32, entry, manifest.chunk_size));
                    continue;
                }
                let partial = partial_path(&destination)?;
                let reusable_partial = fs::metadata(&partial)
                    .await
                    .is_ok_and(|metadata| metadata.len() == entry.size);
                if !reusable_partial {
                    completed.retain(|chunk| chunk.file_index != index as u32);
                }
                let file = fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .open(&partial)
                    .await?;
                file.set_len(entry.size).await?;
            }
        }
    }

    completed.retain(|chunk| {
        manifest
            .files
            .get(chunk.file_index as usize)
            .is_some_and(|entry| is_valid_chunk_range(entry, manifest.chunk_size, chunk))
    });
    let session = ReceiveSession {
        manifest,
        safe_entries,
        transfer_root,
        is_staged_clipboard_image,
        resume_path,
        resume_log_path,
        resume_io: Arc::new(AsyncMutex::new(())),
        fingerprint,
        completed,
        last_activity: Instant::now(),
    };
    persist_resume(&session).await?;
    Ok(Arc::new(AsyncMutex::new(session)))
}

pub fn cleanup_stale_transfers_on_disk(
    download_dir: &Path,
    clipboard_cache_dir: &Path,
    active_roots: &HashSet<PathBuf>,
) {
    let now = SystemTime::now();
    cleanup_stale_partials_in(download_dir, active_roots, now, STALE_PARTIAL_RETENTION);
    cleanup_clipboard_receive_cache_in(
        clipboard_cache_dir,
        active_roots,
        now,
        CLIPBOARD_RECEIVE_CACHE_RETENTION,
        CLIPBOARD_RECEIVE_CACHE_MAX_BYTES,
    );
}

fn is_transfer_artifact_name(name: &str) -> bool {
    name.ends_with(PARTIAL_FILE_SUFFIX)
        || matches!(
            name,
            RESUME_FILE_NAME | RESUME_TMP_FILE_NAME | RESUME_LOG_FILE_NAME
        )
}

fn update_latest_mtime(latest: &mut Option<SystemTime>, candidate: SystemTime) {
    if latest.is_none_or(|current| candidate > current) {
        *latest = Some(candidate);
    }
}

fn cleanup_stale_partials_in(
    download_dir: &Path,
    active_roots: &HashSet<PathBuf>,
    now: SystemTime,
    retention: Duration,
) {
    let Ok(entries) = std::fs::read_dir(download_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if active_roots.contains(&entry_path) {
            continue;
        }
        let is_incoming_dir = entry.file_type().is_ok_and(|ft| ft.is_dir())
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(INCOMING_DIR_PREFIX));
        if !is_incoming_dir {
            continue;
        }

        let mut latest_mtime = std::fs::metadata(&entry_path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        let mut artifact_files = Vec::new();
        let mut subdirs = Vec::new();
        let mut has_completed_files = false;

        for item in WalkDir::new(&entry_path)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            let path = item.path();
            if let Ok(meta) = item.metadata()
                && let Ok(modified) = meta.modified()
            {
                update_latest_mtime(&mut latest_mtime, modified);
            }
            if path == entry_path {
                continue;
            }
            let file_type = item.file_type();
            if file_type.is_dir() {
                subdirs.push(path.to_path_buf());
            } else if file_type.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_transfer_artifact_name)
            {
                artifact_files.push(path.to_path_buf());
            } else {
                has_completed_files = true;
            }
        }

        // Never touch completed user transfers.
        if artifact_files.is_empty() && has_completed_files {
            continue;
        }
        let is_stale = latest_mtime
            .is_some_and(|mtime| now.duration_since(mtime).is_ok_and(|age| age > retention));
        if !is_stale {
            continue;
        }

        for file in artifact_files {
            let _ = std::fs::remove_file(file);
        }
        // Remove empty subdirectories bottom-up (deepest paths first).
        subdirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for dir in subdirs {
            let _ = std::fs::remove_dir(dir);
        }
        if !has_completed_files {
            let _ = std::fs::remove_dir(&entry_path);
        }
    }
}

fn entry_mtime_and_size(path: &Path, is_dir: bool) -> (Option<SystemTime>, u64) {
    if !is_dir {
        let meta = std::fs::symlink_metadata(path).ok();
        let mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let size = meta.map_or(0, |m| m.len());
        return (mtime, size);
    }
    let mut latest_mtime = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let mut total_size = 0_u64;
    for item in WalkDir::new(path).follow_links(false).into_iter().flatten() {
        if let Ok(meta) = item.metadata() {
            if let Ok(modified) = meta.modified() {
                update_latest_mtime(&mut latest_mtime, modified);
            }
            if item.file_type().is_file() {
                total_size = total_size.saturating_add(meta.len());
            }
        }
    }
    (latest_mtime, total_size)
}

fn remove_cache_entry(path: &Path, is_dir: bool) {
    if is_dir {
        let _ = std::fs::remove_dir_all(path);
    } else {
        let _ = std::fs::remove_file(path);
    }
}

fn cleanup_clipboard_receive_cache_in(
    cache_dir: &Path,
    active_roots: &HashSet<PathBuf>,
    now: SystemTime,
    retention: Duration,
    max_bytes: u64,
) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut remaining: Vec<(PathBuf, bool, SystemTime, u64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if active_roots.contains(&path) {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        let (latest_mtime, size) = entry_mtime_and_size(&path, is_dir);
        let is_stale = latest_mtime
            .is_some_and(|mtime| now.duration_since(mtime).is_ok_and(|age| age > retention));
        if is_stale {
            remove_cache_entry(&path, is_dir);
        } else {
            remaining.push((path, is_dir, latest_mtime.unwrap_or(UNIX_EPOCH), size));
        }
    }

    let mut total_bytes: u64 = remaining.iter().map(|entry| entry.3).sum();
    if total_bytes <= max_bytes {
        return;
    }
    remaining.sort_by_key(|entry| entry.2);
    for (path, is_dir, _, size) in remaining {
        if total_bytes <= max_bytes {
            break;
        }
        remove_cache_entry(&path, is_dir);
        total_bytes = total_bytes.saturating_sub(size);
    }
}

async fn load_resume(
    path: &Path,
    log_path: &Path,
    transfer_id: Uuid,
    fingerprint: &str,
) -> Result<HashSet<ChunkRange>> {
    let bytes = match fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(error.into()),
    };
    let state: ResumeState = serde_json::from_slice(&bytes).context("断点状态文件格式错误")?;
    if state.transfer_id != transfer_id || state.fingerprint != fingerprint {
        return Ok(HashSet::new());
    }
    let mut completed: HashSet<ChunkRange> = state.completed.into_iter().collect();
    match fs::read(log_path).await {
        Ok(log_bytes) => {
            for line in log_bytes.split(|byte| *byte == b'\n') {
                if line.is_empty() {
                    continue;
                }
                // Ignore a truncated trailing record if the process crashed mid-append.
                if let Ok(range) = serde_json::from_slice::<ChunkRange>(line) {
                    completed.insert(range);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(completed)
}

async fn persist_resume(session: &ReceiveSession) -> Result<()> {
    let _io_guard = session.resume_io.lock().await;
    let state = ResumeState {
        transfer_id: session.manifest.transfer_id,
        fingerprint: session.fingerprint.clone(),
        completed: session.completed.iter().cloned().collect(),
    };
    let temporary = session.resume_path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec(&state)?).await?;
    fs::rename(temporary, &session.resume_path).await?;
    match fs::remove_file(&session.resume_log_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

async fn append_resume_chunk(
    log_path: PathBuf,
    resume_io: Arc<AsyncMutex<()>>,
    range: ChunkRange,
) -> Result<()> {
    let mut line = serde_json::to_vec(&range)?;
    line.push(b'\n');
    let _io_guard = resume_io.lock().await;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        file.write_all(&line)?;
        Ok(())
    })
    .await
    .context("写入断点日志任务异常退出")??;
    Ok(())
}

async fn receive_file_chunk(
    stream: TcpStream,
    registry: &TransferRegistry,
    feedback: &FeedbackReporter,
    chunk: FileChunk,
) -> Result<()> {
    receive_file_chunk_with_timeout(stream, registry, feedback, chunk, CHUNK_IO_TIMEOUT).await
}

async fn receive_file_chunk_with_timeout(
    mut stream: TcpStream,
    registry: &TransferRegistry,
    feedback: &FeedbackReporter,
    chunk: FileChunk,
    io_timeout: Duration,
) -> Result<()> {
    if chunk.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", chunk.version);
    }
    validate_sender(&chunk.sender)?;
    let session = registry
        .sessions
        .lock()
        .await
        .get(&chunk.transfer_id)
        .cloned()
        .context("传输会话不存在，请重新开始传输")?;
    let range = ChunkRange {
        file_index: chunk.file_index,
        offset: chunk.offset,
        length: chunk.length,
    };
    let (partial, entry_size, resume_log_path, resume_io) = {
        let mut session = session.lock().await;
        session.last_activity = Instant::now();
        if session.manifest.sender.id != chunk.sender.id {
            bail!("分块发送端与传输会话不匹配");
        }
        let entry = session
            .manifest
            .files
            .get(chunk.file_index as usize)
            .context("分块文件索引无效")?;
        if !is_valid_chunk_range(entry, session.manifest.chunk_size, &range) {
            bail!("分块范围无效");
        }
        let destination = session
            .transfer_root
            .join(&session.safe_entries[chunk.file_index as usize]);
        (
            partial_path(&destination)?,
            entry.size,
            session.resume_log_path.clone(),
            Arc::clone(&session.resume_io),
        )
    };
    if chunk.offset + u64::from(chunk.length) > entry_size {
        bail!("分块超出文件范围");
    }

    let computed_hash =
        stream_chunk_to_disk(&mut stream, partial, chunk.offset, chunk.length, io_timeout).await?;
    let mut expected_hash = [0_u8; 32];
    time::timeout(io_timeout, stream.read_exact(&mut expected_hash))
        .await
        .context("接收分块校验值超时")??;
    if computed_hash != expected_hash {
        feedback.failed(
            SyncDirection::Incoming,
            SyncItemKind::Files,
            format!("来自 {} 的文件校验失败", chunk.sender.name),
        );
        send_response(&mut stream, false, "分块完整性校验失败", 0, 0).await?;
        bail!("分块完整性校验失败");
    }
    let inserted = {
        let mut session = session.lock().await;
        session.last_activity = Instant::now();
        session.completed.insert(range.clone())
    };
    if inserted {
        append_resume_chunk(resume_log_path, resume_io, range).await?;
    }
    feedback.progress(SyncDirection::Incoming, SyncItemKind::Files, "");
    send_response(
        &mut stream,
        true,
        "chunk stored",
        0,
        u64::from(chunk.length),
    )
    .await
}

async fn stream_chunk_to_disk(
    stream: &mut TcpStream,
    partial: PathBuf,
    offset: u64,
    length: u32,
    io_timeout: Duration,
) -> Result<[u8; 32]> {
    let slice_size = (length as usize).clamp(1, BUFFER_SIZE);
    let pool_size = if (length as usize) <= slice_size {
        1
    } else {
        PIPELINE_BUFFERS
    };
    let (data_tx, mut data_rx) = mpsc::channel::<(Vec<u8>, usize)>(pool_size);
    let (return_tx, mut return_rx) = mpsc::channel::<Vec<u8>>(pool_size);
    for _ in 0..pool_size {
        let _ = return_tx.try_send(vec![0_u8; slice_size]);
    }

    let writer_task = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
        let mut output = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&partial)?;
        output.seek(std::io::SeekFrom::Start(offset))?;
        let mut hasher = blake3::Hasher::new();
        while let Some((buffer, valid)) = data_rx.blocking_recv() {
            output.write_all(&buffer[..valid])?;
            hasher.update(&buffer[..valid]);
            let _ = return_tx.blocking_send(buffer);
        }
        output.flush()?;
        Ok(*hasher.finalize().as_bytes())
    });

    let mut remaining = u64::from(length);
    let mut read_error: Option<anyhow::Error> = None;
    while remaining > 0 {
        let wanted = usize::try_from(remaining.min(slice_size as u64))?;
        let Some(mut buffer) = return_rx.recv().await else {
            break;
        };
        if let Err(error) = time::timeout(io_timeout, stream.read_exact(&mut buffer[..wanted]))
            .await
            .context("接收分块数据超时")
            .and_then(|res| res.map_err(anyhow::Error::from))
        {
            read_error = Some(error);
            break;
        }
        if data_tx.send((buffer, wanted)).await.is_err() {
            break;
        }
        remaining -= wanted as u64;
    }
    drop(data_tx);
    drop(return_rx);

    let write_result = writer_task.await.context("分块写入任务异常退出")?;
    if let Some(error) = read_error {
        return Err(error);
    }
    write_result
}

async fn complete_transfer(
    stream: TcpStream,
    registry: &TransferRegistry,
    clipboard: &ClipboardBridge,
    feedback: &FeedbackReporter,
    message: CompleteTransfer,
) -> Result<()> {
    complete_transfer_with(
        stream,
        registry,
        feedback,
        message,
        move |image_path| {
            let clipboard = clipboard.clone();
            async move {
                tokio::task::spawn_blocking(move || clipboard.apply_image_file(&image_path))
                    .await
                    .context("剪贴板写入任务异常退出")?
            }
        },
        move |paths| {
            let clipboard = clipboard.clone();
            async move {
                tokio::task::spawn_blocking(move || clipboard.apply_files(&paths))
                    .await
                    .context("剪贴板写入任务异常退出")?
            }
        },
    )
    .await
}

async fn complete_transfer_with<FImg, FutImg, FFiles, FutFiles>(
    mut stream: TcpStream,
    registry: &TransferRegistry,
    feedback: &FeedbackReporter,
    message: CompleteTransfer,
    apply_image: FImg,
    apply_files: FFiles,
) -> Result<()>
where
    FImg: FnOnce(PathBuf) -> FutImg,
    FutImg: std::future::Future<Output = Result<ImageApplyMode>>,
    FFiles: FnOnce(Vec<PathBuf>) -> FutFiles,
    FutFiles: std::future::Future<Output = Result<()>>,
{
    if message.version != PROTOCOL_VERSION {
        send_response(&mut stream, false, "协议版本不兼容", 0, 0).await?;
        bail!("unsupported protocol version {}", message.version);
    }
    validate_sender(&message.sender)?;
    let session = registry
        .sessions
        .lock()
        .await
        .get(&message.transfer_id)
        .cloned()
        .context("传输会话不存在")?;
    let (files, bytes, transfer_root, is_staged_clipboard_image, clipboard_paths, sender_name) = {
        let session = session.lock().await;
        if session.manifest.sender.id != message.sender.id {
            bail!("发送端与传输会话不匹配");
        }
        if !all_chunks_completed(&session.manifest, &session.completed) {
            send_response(&mut stream, false, "仍有分块未完成", 0, 0).await?;
            return Ok(());
        }
        let mut files = 0_u64;
        let mut bytes = 0_u64;
        for (entry, relative_path) in session.manifest.files.iter().zip(&session.safe_entries) {
            if entry.kind != EntryKind::File {
                continue;
            }
            let destination = session.transfer_root.join(relative_path);
            if !destination.exists() {
                fs::rename(partial_path(&destination)?, &destination).await?;
            }
            files += 1;
            bytes += entry.size;
        }
        let _ = fs::remove_file(&session.resume_path).await;
        let _ = fs::remove_file(&session.resume_log_path).await;
        let clipboard_paths = if session.manifest.intent == TransferIntent::Clipboard {
            clipboard_root_paths(&session.transfer_root, &session.safe_entries)
        } else {
            Vec::new()
        };
        (
            files,
            bytes,
            session.transfer_root.clone(),
            session.is_staged_clipboard_image,
            clipboard_paths,
            session.manifest.sender.name.clone(),
        )
    };
    registry.sessions.lock().await.remove(&message.transfer_id);
    if !clipboard_paths.is_empty() {
        let is_image = is_staged_clipboard_image
            || crate::clipboard::is_staged_clipboard_image(&clipboard_paths);
        let item_kind = if is_image {
            SyncItemKind::Image
        } else {
            SyncItemKind::Files
        };
        if is_image {
            let image_path = clipboard_paths[0].clone();
            match apply_image(image_path).await {
                Err(error) => {
                    eprintln!("文件已接收，但写入系统剪贴板失败: {error:#}");
                    feedback.failed(
                        SyncDirection::Incoming,
                        item_kind,
                        format!("已接收来自 {sender_name} 的图片，但写入剪贴板失败"),
                    );
                }
                Ok(mode) => {
                    if mode == ImageApplyMode::NativeImage && is_staged_clipboard_image {
                        // Image bytes are now stored natively in the OS clipboard;
                        // remove the temporary staged file and its Incoming-* directory.
                        let _ = fs::remove_dir_all(&transfer_root).await;
                    }
                    println!("已将接收的图片写入系统剪贴板，可直接粘贴");
                    feedback.succeeded(
                        SyncDirection::Incoming,
                        item_kind,
                        format!("已接收来自 {sender_name} 的图片，可直接粘贴"),
                    );
                }
            }
        } else {
            match apply_files(clipboard_paths).await {
                Err(error) => {
                    eprintln!("文件已接收，但写入系统剪贴板失败: {error:#}");
                    feedback.failed(
                        SyncDirection::Incoming,
                        item_kind,
                        format!("已接收来自 {sender_name} 的文件，但写入剪贴板失败"),
                    );
                }
                Ok(()) => {
                    println!("已将接收的文件写入系统剪贴板，可直接粘贴");
                    feedback.succeeded(
                        SyncDirection::Incoming,
                        item_kind,
                        format!("已接收来自 {sender_name} 的 {files} 个文件，可直接粘贴"),
                    );
                }
            }
        }
    } else {
        feedback.succeeded(
            SyncDirection::Incoming,
            SyncItemKind::Files,
            format!("已接收来自 {sender_name} 的 {files} 个文件"),
        );
    }
    send_response(
        &mut stream,
        true,
        transfer_root.to_string_lossy().as_ref(),
        files,
        bytes,
    )
    .await?;
    println!(
        "已完成断点传输 {}：{} 个文件（{} 字节），保存到 {}",
        message.transfer_id,
        files,
        bytes,
        transfer_root.display()
    );
    Ok(())
}

async fn receive_benchmark(mut stream: TcpStream, message: BenchmarkRequest) -> Result<()> {
    if message.version != PROTOCOL_VERSION || message.bytes > MAX_BENCHMARK_BYTES {
        send_response(&mut stream, false, "基准请求无效", 0, 0).await?;
        bail!("invalid benchmark request");
    }
    validate_sender(&message.sender)?;
    send_response(&mut stream, true, "ready", 0, 0).await?;
    let started = Instant::now();
    let mut remaining = message.bytes;
    let mut buffer = vec![0_u8; BENCHMARK_BUFFER_SIZE];
    while remaining > 0 {
        let wanted = usize::try_from(remaining.min(BENCHMARK_BUFFER_SIZE as u64))?;
        time::timeout(CHUNK_IO_TIMEOUT, stream.read_exact(&mut buffer[..wanted]))
            .await
            .context("接收基准测试数据超时")??;
        remaining -= wanted as u64;
    }
    let elapsed_micros = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
    write_json_timeout(
        &mut stream,
        &Response {
            ok: true,
            message: "benchmark complete".into(),
            files: 0,
            bytes: message.bytes,
            missing_chunks: Vec::new(),
            elapsed_micros,
        },
        CONTROL_IO_TIMEOUT,
    )
    .await
}

async fn connect(target: SocketAddr) -> Result<TcpStream> {
    connect_with_timeout(target, Duration::from_secs(5)).await
}

async fn connect_with_timeout(target: SocketAddr, timeout: Duration) -> Result<TcpStream> {
    let stream = time::timeout(timeout, TcpStream::connect(target))
        .await
        .with_context(|| format!("连接 {target} 超时"))?
        .with_context(|| format!("连接 {target} 失败"))?;
    configure_tcp_stream(&stream);
    Ok(stream)
}

pub async fn send_paths(
    target: SocketAddr,
    paths: &[PathBuf],
    sender: &Identity,
) -> Result<TransferReceipt> {
    send_paths_with_intent(target, paths, sender, TransferIntent::Manual).await
}

pub async fn send_clipboard_text(
    target: SocketAddr,
    text: &str,
    event_id: Uuid,
    sender: &Identity,
) -> Result<()> {
    if event_id.is_nil() {
        bail!("剪贴板事件 ID 无效");
    }
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        bail!("文本剪贴板超过 1 MiB 限制");
    }
    let mut stream = connect(target).await?;
    write_json_timeout(
        &mut stream,
        &Request::ClipboardText(ClipboardText {
            version: PROTOCOL_VERSION,
            sender: sender_identity(sender),
            event_id,
            text: text.to_owned(),
        }),
        CONTROL_IO_TIMEOUT,
    )
    .await?;
    let response: Response = time::timeout(Duration::from_secs(10), read_json(&mut stream))
        .await
        .context("等待文字剪贴板同步确认超时")??;
    if !response.ok {
        bail!("接收端拒绝文字剪贴板同步: {}", response.message);
    }
    Ok(())
}

pub async fn set_peer_connection(
    target: SocketAddr,
    sender: &Identity,
    connected: bool,
) -> Result<()> {
    let mut stream = connect_with_timeout(target, Duration::from_secs(2)).await?;
    write_json_timeout(
        &mut stream,
        &Request::Connection(ConnectionUpdate {
            version: PROTOCOL_VERSION,
            sender: sender_identity(sender),
            emoji: sender.emoji.clone(),
            connected,
            transfer_port: Some(sender.transfer_port),
        }),
        CONTROL_IO_TIMEOUT,
    )
    .await?;
    let timeout = if connected {
        CONFIRMATION_TIMEOUT + Duration::from_secs(5)
    } else {
        Duration::from_secs(2)
    };
    let response: Response = time::timeout(timeout, read_json(&mut stream))
        .await
        .context("等待设备响应超时")??;
    if !response.ok {
        bail!("设备连接状态更新失败: {}", response.message);
    }
    Ok(())
}

pub async fn send_paths_with_intent(
    target: SocketAddr,
    paths: &[PathBuf],
    sender: &Identity,
    intent: TransferIntent,
) -> Result<TransferReceipt> {
    let owned_paths = paths.to_vec();
    let sender_clone = sender.clone();
    let (sources, transfer_id) = tokio::task::spawn_blocking(move || -> Result<_> {
        let sources = build_sources(&owned_paths)?;
        let transfer_id = build_transfer_id(&sources, &sender_clone);
        Ok((Arc::new(sources), transfer_id))
    })
    .await
    .context("扫描发送文件任务异常退出")??;
    let manifest = Manifest {
        version: PROTOCOL_VERSION,
        sender: sender_identity(sender),
        intent,
        transfer_id,
        chunk_size: CHUNK_SIZE,
        files: sources.iter().map(|source| source.entry.clone()).collect(),
    };
    let mut stream = connect(target).await?;
    write_json_timeout(
        &mut stream,
        &Request::FileTransfer(manifest),
        CONTROL_IO_TIMEOUT,
    )
    .await?;

    let response: Response = time::timeout(
        CONFIRMATION_TIMEOUT + Duration::from_secs(30),
        read_json(&mut stream),
    )
    .await
    .context("等待接收端确认超时")??;
    if !response.ok {
        bail!("接收端拒绝传输: {}", response.message);
    }
    drop(stream);

    send_missing_chunks(
        target,
        Arc::clone(&sources),
        sender.clone(),
        transfer_id,
        response.missing_chunks,
    )
    .await?;

    let mut stream = connect_with_retry(target, 2, CHUNK_RETRY_BASE).await?;
    write_json_timeout(
        &mut stream,
        &Request::CompleteTransfer(CompleteTransfer {
            version: PROTOCOL_VERSION,
            sender: sender_identity(sender),
            transfer_id,
        }),
        CONTROL_IO_TIMEOUT,
    )
    .await?;
    let response: Response = time::timeout(Duration::from_secs(120), read_json(&mut stream))
        .await
        .context("等待接收端完成传输超时")??;
    if !response.ok {
        bail!("接收端完成传输失败: {}", response.message);
    }
    Ok(TransferReceipt {
        files: response.files,
        bytes: response.bytes,
    })
}

async fn send_missing_chunks(
    target: SocketAddr,
    sources: Arc<Vec<SourceEntry>>,
    sender: Identity,
    transfer_id: Uuid,
    chunks: Vec<ChunkRange>,
) -> Result<()> {
    if chunks.is_empty() {
        return Ok(());
    }
    let queue = Arc::new(AsyncMutex::new(VecDeque::from(chunks)));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..PARALLEL_STREAMS {
        let queue = Arc::clone(&queue);
        let sources = Arc::clone(&sources);
        let sender = sender.clone();
        workers.spawn(async move {
            loop {
                let Some(chunk) = queue.lock().await.pop_front() else {
                    return Ok::<(), anyhow::Error>(());
                };
                send_file_chunk(target, &sources, &sender, transfer_id, chunk).await?;
            }
        });
    }
    while let Some(result) = workers.join_next().await {
        result.context("分块传输任务异常退出")??;
    }
    Ok(())
}

async fn connect_with_retry(
    target: SocketAddr,
    max_attempts: u32,
    base_delay: Duration,
) -> Result<TcpStream> {
    let mut attempt = 0;
    loop {
        match connect(target).await {
            Ok(stream) => return Ok(stream),
            Err(_) if attempt + 1 < max_attempts => {
                let delay = backoff_delay(attempt, base_delay, CHUNK_RETRY_MAX);
                attempt += 1;
                time::sleep(delay).await;
            }
            Err(error) => return Err(error),
        }
    }
}

enum ChunkAttemptError {
    Transient(anyhow::Error),
    Permanent(anyhow::Error),
}

async fn send_file_chunk(
    target: SocketAddr,
    sources: &[SourceEntry],
    sender: &Identity,
    transfer_id: Uuid,
    chunk: ChunkRange,
) -> Result<()> {
    send_file_chunk_with_retry(
        target,
        sources,
        sender,
        transfer_id,
        chunk,
        CHUNK_MAX_ATTEMPTS,
        CHUNK_RETRY_BASE,
    )
    .await
}

async fn send_file_chunk_with_retry(
    target: SocketAddr,
    sources: &[SourceEntry],
    sender: &Identity,
    transfer_id: Uuid,
    chunk: ChunkRange,
    max_attempts: u32,
    base_delay: Duration,
) -> Result<()> {
    let mut attempt = 0;
    loop {
        match send_file_chunk_once(target, sources, sender, transfer_id, &chunk).await {
            Ok(()) => return Ok(()),
            Err(ChunkAttemptError::Permanent(error)) => return Err(error),
            Err(ChunkAttemptError::Transient(error)) if attempt + 1 < max_attempts => {
                let delay = backoff_delay(attempt, base_delay, CHUNK_RETRY_MAX);
                eprintln!(
                    "分块传输暂时中断，{}ms 后重试（第 {}/{} 次）: {error:#}",
                    delay.as_millis(),
                    attempt + 2,
                    max_attempts
                );
                attempt += 1;
                time::sleep(delay).await;
            }
            Err(ChunkAttemptError::Transient(error)) => return Err(error),
        }
    }
}

async fn send_file_chunk_once(
    target: SocketAddr,
    sources: &[SourceEntry],
    sender: &Identity,
    transfer_id: Uuid,
    chunk: &ChunkRange,
) -> std::result::Result<(), ChunkAttemptError> {
    let source = sources
        .get(chunk.file_index as usize)
        .context("接收端请求了无效文件索引")
        .map_err(ChunkAttemptError::Permanent)?;
    let mut stream = connect(target)
        .await
        .map_err(ChunkAttemptError::Transient)?;
    write_json_timeout(
        &mut stream,
        &Request::FileChunk(FileChunk {
            version: PROTOCOL_VERSION,
            sender: sender_identity(sender),
            transfer_id,
            file_index: chunk.file_index,
            offset: chunk.offset,
            length: chunk.length,
        }),
        CONTROL_IO_TIMEOUT,
    )
    .await
    .map_err(ChunkAttemptError::Transient)?;
    let hash = stream_chunk_from_disk(
        &mut stream,
        source.source_path.clone(),
        chunk.offset,
        chunk.length,
    )
    .await?;
    time::timeout(CHUNK_IO_TIMEOUT, async {
        stream.write_all(&hash).await?;
        stream.flush().await
    })
    .await
    .context("发送分块校验值超时")
    .and_then(|res| res.map_err(anyhow::Error::from))
    .map_err(ChunkAttemptError::Transient)?;
    let response: Response = time::timeout(CHUNK_IO_TIMEOUT, read_json(&mut stream))
        .await
        .context("等待分块确认超时")
        .and_then(|res| res)
        .map_err(ChunkAttemptError::Transient)?;
    if !response.ok {
        return Err(ChunkAttemptError::Permanent(anyhow::anyhow!(
            "接收端拒绝分块: {}",
            response.message
        )));
    }
    Ok(())
}

async fn stream_chunk_from_disk(
    stream: &mut TcpStream,
    source_path: PathBuf,
    offset: u64,
    length: u32,
) -> std::result::Result<[u8; 32], ChunkAttemptError> {
    let slice_size = (length as usize).clamp(1, BUFFER_SIZE);
    let pool_size = if (length as usize) <= slice_size {
        1
    } else {
        PIPELINE_BUFFERS
    };
    let (data_tx, mut data_rx) = mpsc::channel::<(Vec<u8>, usize)>(pool_size);
    let (return_tx, mut return_rx) = mpsc::channel::<Vec<u8>>(pool_size);
    for _ in 0..pool_size {
        let _ = return_tx.try_send(vec![0_u8; slice_size]);
    }

    let reader_task = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
        let mut input = std::fs::File::open(&source_path)?;
        input.seek(std::io::SeekFrom::Start(offset))?;
        let mut remaining = u64::from(length);
        let mut hasher = blake3::Hasher::new();
        while remaining > 0 {
            let Some(mut buffer) = return_rx.blocking_recv() else {
                break;
            };
            let wanted = usize::try_from(remaining.min(buffer.len() as u64))?;
            let read = input.read(&mut buffer[..wanted])?;
            if read == 0 {
                bail!("文件在传输期间被截短: {}", source_path.display());
            }
            hasher.update(&buffer[..read]);
            remaining -= read as u64;
            if data_tx.blocking_send((buffer, read)).is_err() {
                break;
            }
        }
        Ok(*hasher.finalize().as_bytes())
    });

    let mut write_error: Option<anyhow::Error> = None;
    while let Some((buffer, valid)) = data_rx.recv().await {
        if let Err(error) = time::timeout(CHUNK_IO_TIMEOUT, stream.write_all(&buffer[..valid]))
            .await
            .context("发送分块超时")
            .and_then(|res| res.map_err(anyhow::Error::from))
        {
            write_error = Some(error);
            break;
        }
        let _ = return_tx.send(buffer).await;
    }
    drop(data_rx);
    drop(return_tx);

    let read_result = reader_task
        .await
        .context("分块读取任务异常退出")
        .map_err(ChunkAttemptError::Permanent)?;
    if let Some(error) = write_error {
        return Err(ChunkAttemptError::Transient(error));
    }
    read_result.map_err(ChunkAttemptError::Permanent)
}

pub async fn run_benchmark(
    target: SocketAddr,
    total_bytes: u64,
    streams: usize,
    sender: &Identity,
) -> Result<BenchmarkReceipt> {
    if total_bytes == 0 || total_bytes > MAX_BENCHMARK_BYTES || !(1..=32).contains(&streams) {
        bail!("基准大小必须为 1 字节到 64 GiB，流数量必须为 1-32");
    }
    let base = total_bytes / streams as u64;
    let remainder = total_bytes % streams as u64;
    let started = Instant::now();
    let mut tasks = Vec::with_capacity(streams);
    for index in 0..streams {
        let bytes = base + u64::from((index as u64) < remainder);
        let sender = sender.clone();
        tasks.push(tokio::spawn(async move {
            run_benchmark_stream(target, bytes, &sender).await
        }));
    }
    for task in tasks {
        task.await.context("基准流异常退出")??;
    }
    let elapsed = started.elapsed();
    let gigabits_per_second = total_bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1_000_000_000.0;
    Ok(BenchmarkReceipt {
        bytes: total_bytes,
        elapsed,
        gigabits_per_second,
    })
}

async fn run_benchmark_stream(target: SocketAddr, bytes: u64, sender: &Identity) -> Result<()> {
    let mut stream = connect(target).await?;
    write_json_timeout(
        &mut stream,
        &Request::Benchmark(BenchmarkRequest {
            version: PROTOCOL_VERSION,
            sender: sender_identity(sender),
            bytes,
        }),
        CONTROL_IO_TIMEOUT,
    )
    .await?;
    let ready: Response = time::timeout(CONTROL_IO_TIMEOUT, read_json(&mut stream))
        .await
        .context("等待基准测试就绪超时")??;
    if !ready.ok {
        bail!("接收端拒绝基准测试: {}", ready.message);
    }
    let buffer = vec![0_u8; BENCHMARK_BUFFER_SIZE];
    let mut remaining = bytes;
    while remaining > 0 {
        let length = usize::try_from(remaining.min(BENCHMARK_BUFFER_SIZE as u64))?;
        time::timeout(CHUNK_IO_TIMEOUT, stream.write_all(&buffer[..length]))
            .await
            .context("发送基准测试数据超时")??;
        remaining -= length as u64;
    }
    time::timeout(CHUNK_IO_TIMEOUT, stream.flush())
        .await
        .context("刷新基准测试流超时")??;
    let complete: Response = time::timeout(CHUNK_IO_TIMEOUT, read_json(&mut stream))
        .await
        .context("等待基准测试结果超时")??;
    if !complete.ok || complete.bytes != bytes {
        bail!("接收端基准结果无效");
    }
    Ok(())
}

fn sender_identity(sender: &Identity) -> SenderIdentity {
    SenderIdentity {
        id: sender.id,
        name: sender.name.clone(),
    }
}

async fn authorize_transfer(
    policy: ReceivePolicy,
    trusted_devices: &TrustedDevices,
    sender: &SenderIdentity,
    peer: SocketAddr,
    files: &[FileEntry],
    total_bytes: u64,
) -> Result<bool> {
    let trusted = trusted_devices.contains(sender.id)?;
    match policy {
        ReceivePolicy::AcceptAll => Ok(true),
        ReceivePolicy::TrustedOnly => Ok(trusted),
        ReceivePolicy::Confirm if trusted => Ok(true),
        ReceivePolicy::Confirm => {
            let paths = files
                .iter()
                .map(|entry| entry.relative_path.clone())
                .collect::<Vec<_>>();
            let decision = time::timeout(
                CONFIRMATION_TIMEOUT,
                confirmation::prompt(IncomingSummary {
                    sender,
                    peer,
                    files: files.len(),
                    bytes: total_bytes,
                    paths: &paths,
                }),
            )
            .await
            .context("接收确认超时")??;
            match decision {
                Decision::AcceptOnce => Ok(true),
                Decision::TrustAndAccept => {
                    trusted_devices.add(TrustedDevice {
                        id: sender.id,
                        name: sender.name.clone(),
                    })?;
                    println!("已将 {} ({}) 加入可信设备列表", sender.name, sender.id);
                    Ok(true)
                }
                Decision::Reject => Ok(false),
            }
        }
    }
}

#[derive(Clone, Debug)]
struct SourceEntry {
    source_path: PathBuf,
    entry: FileEntry,
}

fn build_sources(paths: &[PathBuf]) -> Result<Vec<SourceEntry>> {
    let mut sources = Vec::new();
    let mut roots = HashSet::new();

    for selected in paths {
        let canonical = selected
            .canonicalize()
            .with_context(|| format!("无法读取 {}", selected.display()))?;
        let root_name = canonical
            .file_name()
            .context("不能发送文件系统根目录")?
            .to_string_lossy()
            .into_owned();
        if !roots.insert(root_name.clone()) {
            bail!("选择项存在同名根目录或文件: {root_name}");
        }

        if canonical.is_file() {
            sources.push(source_entry(&canonical, root_name, EntryKind::File)?);
            continue;
        }
        if !canonical.is_dir() {
            bail!("不支持的文件类型: {}", selected.display());
        }

        for item in WalkDir::new(&canonical).follow_links(false) {
            let item = item?;
            if item.file_type().is_symlink() {
                continue;
            }
            let suffix = item.path().strip_prefix(&canonical)?;
            let relative = if suffix.as_os_str().is_empty() {
                PathBuf::from(&root_name)
            } else {
                PathBuf::from(&root_name).join(suffix)
            };
            let kind = if item.file_type().is_dir() {
                EntryKind::Directory
            } else if item.file_type().is_file() {
                EntryKind::File
            } else {
                continue;
            };
            sources.push(source_entry(item.path(), protocol_path(&relative), kind)?);
        }
    }
    Ok(sources)
}

fn source_entry(path: &Path, relative_path: String, kind: EntryKind) -> Result<SourceEntry> {
    let metadata = path.metadata()?;
    let size = if kind == EntryKind::File {
        metadata.len()
    } else {
        0
    };
    let modified_millis = metadata
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;
    Ok(SourceEntry {
        source_path: path.to_owned(),
        entry: FileEntry {
            relative_path,
            size,
            modified_millis,
            kind,
        },
    })
}

fn build_transfer_id(sources: &[SourceEntry], sender: &Identity) -> Uuid {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"clip-it-transfer-v4\0");
    hasher.update(sender.id.as_bytes());
    for source in sources {
        hasher.update(source.entry.relative_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(&source.entry.size.to_le_bytes());
        hasher.update(&source.entry.modified_millis.to_le_bytes());
        hasher.update(&[match source.entry.kind {
            EntryKind::Directory => 0,
            EntryKind::File => 1,
        }]);
    }
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn is_valid_chunk_range(entry: &FileEntry, chunk_size: u32, range: &ChunkRange) -> bool {
    if entry.kind != EntryKind::File || entry.size == 0 || chunk_size == 0 {
        return false;
    }
    if range.offset >= entry.size || !range.offset.is_multiple_of(u64::from(chunk_size)) {
        return false;
    }
    let expected_length = (entry.size - range.offset).min(u64::from(chunk_size)) as u32;
    range.length == expected_length
}

fn all_chunks_completed(manifest: &Manifest, completed: &HashSet<ChunkRange>) -> bool {
    for (index, entry) in manifest.files.iter().enumerate() {
        if entry.kind != EntryKind::File || entry.size == 0 {
            continue;
        }
        let mut offset = 0_u64;
        while offset < entry.size {
            let length = (entry.size - offset).min(u64::from(manifest.chunk_size)) as u32;
            let range = ChunkRange {
                file_index: index as u32,
                offset,
                length,
            };
            if !completed.contains(&range) {
                return false;
            }
            offset += u64::from(length);
        }
    }
    true
}

fn expected_chunks(manifest: &Manifest) -> Vec<ChunkRange> {
    manifest
        .files
        .iter()
        .enumerate()
        .flat_map(|(index, entry)| chunks_for_file(index as u32, entry, manifest.chunk_size))
        .collect()
}

fn chunks_for_file(file_index: u32, entry: &FileEntry, chunk_size: u32) -> Vec<ChunkRange> {
    if entry.kind != EntryKind::File || entry.size == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut offset = 0_u64;
    while offset < entry.size {
        let length = (entry.size - offset).min(u64::from(chunk_size)) as u32;
        chunks.push(ChunkRange {
            file_index,
            offset,
            length,
        });
        offset += u64::from(length);
    }
    chunks
}

fn manifest_fingerprint(manifest: &Manifest) -> Result<String> {
    let bytes = serde_json::to_vec(manifest)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn partial_path(destination: &Path) -> Result<PathBuf> {
    let name = destination
        .file_name()
        .context("接收文件路径缺少文件名")?
        .to_string_lossy();
    Ok(destination.with_file_name(format!(".{name}.clipit-part")))
}

fn protocol_path(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn validate_manifest(manifest: &Manifest) -> Result<Vec<PathBuf>> {
    validate_sender(&manifest.sender)?;
    if manifest.transfer_id.is_nil() {
        bail!("传输 ID 无效");
    }
    if !(1024 * 1024..=256 * 1024 * 1024).contains(&manifest.chunk_size) {
        bail!("分块大小无效");
    }
    if manifest.files.is_empty() {
        bail!("清单为空");
    }
    if manifest.files.len() > 100_000 {
        bail!("文件数量超过限制");
    }
    if manifest
        .files
        .iter()
        .any(|entry| entry.kind == EntryKind::Directory && entry.size != 0)
    {
        bail!("目录条目的大小必须为 0");
    }

    manifest
        .files
        .iter()
        .map(|entry| safe_protocol_path(&entry.relative_path))
        .collect()
}

fn validate_sender(sender: &SenderIdentity) -> Result<()> {
    let sender_name = sender.name.trim();
    if sender.id.is_nil()
        || sender_name.is_empty()
        || sender_name.chars().count() > 128
        || sender_name.chars().any(char::is_control)
    {
        bail!("发送端身份无效");
    }
    Ok(())
}

fn validate_emoji(emoji: &str) -> Result<()> {
    let emoji = emoji.trim();
    if emoji.is_empty() || emoji.chars().count() > 12 || emoji.chars().any(char::is_control) {
        bail!("设备图标无效");
    }
    Ok(())
}

fn clipboard_root_paths(transfer_root: &Path, safe_entries: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for path in safe_entries {
        let Some(root) = path.components().next() else {
            continue;
        };
        let root = PathBuf::from(root.as_os_str());
        if seen.insert(root.clone()) {
            roots.push(transfer_root.join(root));
        }
    }
    roots
}

fn safe_protocol_path(value: &str) -> Result<PathBuf> {
    let mut output = PathBuf::new();
    if value.is_empty() || value.starts_with('/') || value.contains('\\') {
        bail!("不安全的相对路径");
    }
    for segment in value.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains(':') {
            bail!("不安全的路径片段: {segment}");
        }
        output.push(segment);
    }
    Ok(output)
}

async fn write_json<T: serde::Serialize>(stream: &mut TcpStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        bail!("协议消息过大");
    }
    stream.write_u32(bytes.len().try_into()?).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

async fn write_json_timeout<T: serde::Serialize>(
    stream: &mut TcpStream,
    value: &T,
    timeout: Duration,
) -> Result<()> {
    time::timeout(timeout, write_json(stream, value))
        .await
        .context("发送协议消息超时")?
}

async fn read_json<T: serde::de::DeserializeOwned>(stream: &mut TcpStream) -> Result<T> {
    let length = stream.read_u32().await? as usize;
    if length > MAX_MANIFEST_BYTES {
        bail!("协议消息过大");
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn send_response(
    stream: &mut TcpStream,
    ok: bool,
    message: &str,
    files: u64,
    bytes: u64,
) -> Result<()> {
    write_json_timeout(
        stream,
        &Response {
            ok,
            message: message.into(),
            files,
            bytes,
            missing_chunks: Vec::new(),
            elapsed_micros: 0,
        },
        CONTROL_IO_TIMEOUT,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_path_traversal() {
        assert!(safe_protocol_path("../secret").is_err());
        assert!(safe_protocol_path("ok/../../secret").is_err());
        assert!(safe_protocol_path("C:/secret").is_err());
        assert!(safe_protocol_path("/absolute").is_err());
        assert!(safe_protocol_path("ok\\secret").is_err());
    }

    #[test]
    fn accepts_nested_relative_path() {
        assert_eq!(
            safe_protocol_path("photos/2026/pic.jpg").unwrap(),
            PathBuf::from("photos").join("2026").join("pic.jpg")
        );
    }

    #[test]
    fn rejects_invalid_sender_identity() {
        let manifest = Manifest {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: Uuid::nil(),
                name: "".into(),
            },
            intent: TransferIntent::Manual,
            files: vec![FileEntry {
                relative_path: "ok.txt".into(),
                size: 1,
                modified_millis: 0,
                kind: EntryKind::File,
            }],
            transfer_id: Uuid::new_v4(),
            chunk_size: CHUNK_SIZE,
        };
        assert!(validate_manifest(&manifest).is_err());
    }

    #[tokio::test]
    async fn connection_updates_are_persisted_by_the_receiver() {
        let root = std::env::temp_dir().join(format!("clip-it-link-test-{}", Uuid::new_v4()));
        let paired = PairedDevices::load(root.join("paired-devices.json")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver_store = paired.clone();
        let receiver = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request: Request = read_json(&mut stream).await.unwrap();
                let Request::Connection(message) = request else {
                    panic!("expected connection update");
                };
                receive_connection(stream, &receiver_store, message)
                    .await
                    .unwrap();
            }
        });
        let sender = Identity {
            id: Uuid::new_v4(),
            name: "书房电脑".into(),
            emoji: "💻".into(),
            transfer_port: crate::protocol::TRANSFER_PORT,
        };

        paired
            .add(PairedDevice::new(sender.id, "旧设备名".into(), "💻".into()))
            .unwrap();
        set_peer_connection(address, &sender, true).await.unwrap();
        assert_eq!(
            paired.list().unwrap()[0].addr,
            Some(SocketAddr::from(([127, 0, 0, 1], sender.transfer_port)))
        );
        assert!(
            paired
                .list()
                .unwrap()
                .iter()
                .any(|device| device.id == sender.id)
        );
        set_peer_connection(address, &sender, false).await.unwrap();
        receiver.await.unwrap();
        assert!(
            !paired
                .list()
                .unwrap()
                .iter()
                .any(|device| device.id == sender.id)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn chunks_cover_file_without_overlap() {
        let entry = FileEntry {
            relative_path: "large.bin".into(),
            size: u64::from(CHUNK_SIZE) * 2 + 17,
            modified_millis: 0,
            kind: EntryKind::File,
        };
        let chunks = chunks_for_file(3, &entry, CHUNK_SIZE);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].offset, 0);
        assert_eq!(chunks[1].offset, u64::from(CHUNK_SIZE));
        assert_eq!(chunks[2].length, 17);
    }

    #[tokio::test]
    async fn resume_state_survives_new_session() {
        let root = std::env::temp_dir().join(format!("clip-it-resume-test-{}", Uuid::new_v4()));
        let transfer_id = Uuid::new_v4();
        let manifest = Manifest {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: Uuid::new_v4(),
                name: "sender".into(),
            },
            intent: TransferIntent::Manual,
            transfer_id,
            chunk_size: 1024 * 1024,
            files: vec![FileEntry {
                relative_path: "large.bin".into(),
                size: 1024 * 1024 + 9,
                modified_millis: 1,
                kind: EntryKind::File,
            }],
        };
        let first = ChunkRange {
            file_index: 0,
            offset: 0,
            length: 1024 * 1024,
        };
        let session = prepare_receive_session(
            &root,
            &root.join("clipboard-cache"),
            manifest.clone(),
            vec![PathBuf::from("large.bin")],
        )
        .await
        .unwrap();
        {
            let mut session = session.lock().await;
            session.completed.insert(first.clone());
            persist_resume(&session).await.unwrap();
        }
        let resumed = prepare_receive_session(
            &root,
            &root.join("clipboard-cache"),
            manifest,
            vec![PathBuf::from("large.bin")],
        )
        .await
        .unwrap();
        assert!(resumed.lock().await.completed.contains(&first));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clipboard_paths_include_each_selected_root_once() {
        let root = Path::new("/downloads/Incoming-test");
        let paths = vec![
            PathBuf::from("folder"),
            PathBuf::from("folder/a.txt"),
            PathBuf::from("single.bin"),
        ];
        assert_eq!(
            clipboard_root_paths(root, &paths),
            vec![root.join("folder"), root.join("single.bin")]
        );
    }

    #[test]
    fn backoff_delay_doubles_and_caps_without_overflow() {
        let base = Duration::from_millis(100);
        let max = Duration::from_millis(500);
        assert_eq!(backoff_delay(0, base, max), Duration::from_millis(100));
        assert_eq!(backoff_delay(1, base, max), Duration::from_millis(200));
        assert_eq!(backoff_delay(2, base, max), Duration::from_millis(400));
        assert_eq!(backoff_delay(3, base, max), Duration::from_millis(500));
        assert_eq!(backoff_delay(100, base, max), Duration::from_millis(500));
    }

    #[tokio::test]
    async fn receive_file_chunk_times_out_on_stalled_half_open_sender() {
        let root = std::env::temp_dir().join(format!("clip-it-stall-test-{}", Uuid::new_v4()));
        let sender_id = Uuid::new_v4();
        let transfer_id = Uuid::new_v4();
        let manifest = Manifest {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: sender_id,
                name: "sender".into(),
            },
            intent: TransferIntent::Manual,
            transfer_id,
            chunk_size: 1024 * 1024,
            files: vec![FileEntry {
                relative_path: "stalled.bin".into(),
                size: 1024,
                modified_millis: 1,
                kind: EntryKind::File,
            }],
        };
        let session = prepare_receive_session(
            &root,
            &root.join("clipboard-cache"),
            manifest,
            vec![PathBuf::from("stalled.bin")],
        )
        .await
        .unwrap();
        let registry = TransferRegistry::default();
        registry.sessions.lock().await.insert(transfer_id, session);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Hold the client stream open without sending chunk payload bytes.
        let _stalled_client = TcpStream::connect(addr).await.unwrap();
        let (server_stream, _) = listener.accept().await.unwrap();

        let chunk = FileChunk {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: sender_id,
                name: "sender".into(),
            },
            transfer_id,
            file_index: 0,
            offset: 0,
            length: 1024,
        };
        let started = Instant::now();
        let result = receive_file_chunk_with_timeout(
            server_stream,
            &registry,
            &FeedbackReporter::default(),
            chunk,
            Duration::from_millis(80),
        )
        .await;
        assert!(result.is_err(), "stalled half-open sender must time out");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must trigger promptly"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn send_file_chunk_retries_transient_disconnect_and_succeeds() {
        let root = std::env::temp_dir().join(format!("clip-it-retry-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file_path = root.join("payload.bin");
        let payload = b"resilient chunk transfer payload";
        std::fs::write(&file_path, payload).unwrap();

        let sender = Identity {
            id: Uuid::new_v4(),
            name: "sender".into(),
            emoji: "💻".into(),
            transfer_port: crate::protocol::TRANSFER_PORT,
        };
        let transfer_id = Uuid::new_v4();
        let sources = build_sources(&[file_path]).unwrap();
        let chunk = ChunkRange {
            file_index: 0,
            offset: 0,
            length: payload.len() as u32,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let server_attempts = Arc::clone(&attempts);
        let server = tokio::spawn(async move {
            // Attempt 1: accept and drop immediately to simulate a transient network reset.
            let (first, _) = listener.accept().await.unwrap();
            server_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(first);

            // Attempt 2: accept, read chunk + hash, verify, and acknowledge.
            let (mut second, _) = listener.accept().await.unwrap();
            server_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let Request::FileChunk(header) = read_json(&mut second).await.unwrap() else {
                panic!("expected file chunk");
            };
            let mut data = vec![0_u8; header.length as usize];
            second.read_exact(&mut data).await.unwrap();
            let mut hash = [0_u8; 32];
            second.read_exact(&mut hash).await.unwrap();
            assert_eq!(blake3::hash(&data).as_bytes(), &hash);
            send_response(&mut second, true, "chunk stored", 0, data.len() as u64)
                .await
                .unwrap();
        });

        send_file_chunk_with_retry(
            addr,
            &sources,
            &sender,
            transfer_id,
            chunk,
            3,
            Duration::from_millis(20),
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn send_file_chunk_does_not_retry_explicit_receiver_rejection() {
        let root = std::env::temp_dir().join(format!("clip-it-reject-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let file_path = root.join("payload.bin");
        let payload = b"rejected payload";
        std::fs::write(&file_path, payload).unwrap();

        let sender = Identity {
            id: Uuid::new_v4(),
            name: "sender".into(),
            emoji: "💻".into(),
            transfer_port: crate::protocol::TRANSFER_PORT,
        };
        let sources = build_sources(&[file_path]).unwrap();
        let chunk = ChunkRange {
            file_index: 0,
            offset: 0,
            length: payload.len() as u32,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let server_attempts = Arc::clone(&attempts);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            server_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let Request::FileChunk(header) = read_json(&mut stream).await.unwrap() else {
                panic!("expected file chunk");
            };
            let mut data = vec![0_u8; header.length as usize + 32];
            stream.read_exact(&mut data).await.unwrap();
            send_response(&mut stream, false, "分块完整性校验失败", 0, 0)
                .await
                .unwrap();
        });

        let result = send_file_chunk_with_retry(
            addr,
            &sources,
            &sender,
            Uuid::new_v4(),
            chunk,
            3,
            Duration::from_millis(20),
        )
        .await;
        server.await.unwrap();
        assert!(result.is_err());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn stale_receive_sessions_are_pruned() {
        let root = std::env::temp_dir().join(format!("clip-it-prune-test-{}", Uuid::new_v4()));
        let stale_id = Uuid::new_v4();
        let fresh_id = Uuid::new_v4();
        let registry = TransferRegistry::default();
        for (id, age) in [
            (stale_id, Duration::from_secs(120)),
            (fresh_id, Duration::from_secs(0)),
        ] {
            let manifest = Manifest {
                version: PROTOCOL_VERSION,
                sender: SenderIdentity {
                    id: Uuid::new_v4(),
                    name: "sender".into(),
                },
                intent: TransferIntent::Manual,
                transfer_id: id,
                chunk_size: 1024 * 1024,
                files: vec![FileEntry {
                    relative_path: "a.txt".into(),
                    size: 1,
                    modified_millis: 1,
                    kind: EntryKind::File,
                }],
            };
            let session = prepare_receive_session(
                &root,
                &root.join("clipboard-cache"),
                manifest,
                vec![PathBuf::from("a.txt")],
            )
            .await
            .unwrap();
            if !age.is_zero() {
                session.lock().await.last_activity = Instant::now() - age;
            }
            registry.sessions.lock().await.insert(id, session);
        }

        prune_stale_sessions(&registry, Duration::from_secs(60)).await;
        let sessions = registry.sessions.lock().await;
        assert!(!sessions.contains_key(&stale_id));
        assert!(sessions.contains_key(&fresh_id));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn validates_chunk_ranges_in_constant_time() {
        let entry = FileEntry {
            relative_path: "video.mp4".into(),
            size: u64::from(CHUNK_SIZE) * 2 + 17,
            modified_millis: 0,
            kind: EntryKind::File,
        };
        assert!(is_valid_chunk_range(
            &entry,
            CHUNK_SIZE,
            &ChunkRange {
                file_index: 0,
                offset: 0,
                length: CHUNK_SIZE,
            }
        ));
        assert!(is_valid_chunk_range(
            &entry,
            CHUNK_SIZE,
            &ChunkRange {
                file_index: 0,
                offset: u64::from(CHUNK_SIZE) * 2,
                length: 17,
            }
        ));
        // Misaligned offset
        assert!(!is_valid_chunk_range(
            &entry,
            CHUNK_SIZE,
            &ChunkRange {
                file_index: 0,
                offset: 1024,
                length: CHUNK_SIZE,
            }
        ));
        // Wrong length for final chunk
        assert!(!is_valid_chunk_range(
            &entry,
            CHUNK_SIZE,
            &ChunkRange {
                file_index: 0,
                offset: u64::from(CHUNK_SIZE) * 2,
                length: 16,
            }
        ));
        // Directory entry is never chunked
        let dir = FileEntry {
            relative_path: "folder".into(),
            size: 0,
            modified_millis: 0,
            kind: EntryKind::Directory,
        };
        assert!(!is_valid_chunk_range(
            &dir,
            CHUNK_SIZE,
            &ChunkRange {
                file_index: 0,
                offset: 0,
                length: 0,
            }
        ));
    }

    #[tokio::test]
    async fn append_only_resume_journal_recovers_and_ignores_truncated_tail() {
        let root = std::env::temp_dir().join(format!("clip-it-journal-test-{}", Uuid::new_v4()));
        let chunk_size = 1024 * 1024_u32;
        let chunk_count = 64_u64;
        let manifest = Manifest {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: Uuid::new_v4(),
                name: "sender".into(),
            },
            intent: TransferIntent::Manual,
            transfer_id: Uuid::new_v4(),
            chunk_size,
            files: vec![FileEntry {
                relative_path: "huge.bin".into(),
                size: chunk_count * u64::from(chunk_size),
                modified_millis: 1,
                kind: EntryKind::File,
            }],
        };
        let session = prepare_receive_session(
            &root,
            &root.join("clipboard-cache"),
            manifest.clone(),
            vec![PathBuf::from("huge.bin")],
        )
        .await
        .unwrap();
        let (log_path, resume_io) = {
            let guard = session.lock().await;
            (guard.resume_log_path.clone(), Arc::clone(&guard.resume_io))
        };
        for i in 0..chunk_count {
            let range = ChunkRange {
                file_index: 0,
                offset: i * u64::from(chunk_size),
                length: chunk_size,
            };
            append_resume_chunk(log_path.clone(), Arc::clone(&resume_io), range)
                .await
                .unwrap();
        }
        // Simulate a crash mid-append with a truncated trailing JSON line.
        {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .unwrap();
            file.write_all(br#"{"file_index":0,"off"#).unwrap();
        }
        let log_size = std::fs::metadata(&log_path).unwrap().len();
        assert!(
            log_size < chunk_count * 128,
            "resume journal should grow linearly, got {log_size} bytes"
        );

        let resumed = prepare_receive_session(
            &root,
            &root.join("clipboard-cache"),
            manifest,
            vec![PathBuf::from("huge.bin")],
        )
        .await
        .unwrap();
        assert_eq!(resumed.lock().await.completed.len(), chunk_count as usize);
        assert!(
            !log_path.exists(),
            "compaction on session resume should remove the replayed journal"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn large_multichunk_transfer_streams_without_blocking_runtime() {
        let root = std::env::temp_dir().join(format!("clip-it-large-test-{}", Uuid::new_v4()));
        let source_dir = root.join("src");
        let download_dir = root.join("incoming");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();

        // Create a multi-chunk file (~34 MiB > 32 MiB CHUNK_SIZE) and a 4 MiB image-like file.
        let large_path = source_dir.join("large-archive.bin");
        let image_path = source_dir.join("photo-4k.png");
        let large_len = CHUNK_SIZE as usize + 2 * 1024 * 1024 + 137;
        let image_len = 4 * 1024 * 1024 + 19;

        let write_pattern = |path: &Path, len: usize, seed: u8| -> blake3::Hash {
            let mut file = std::fs::File::create(path).unwrap();
            let mut hasher = blake3::Hasher::new();
            let mut block = vec![0_u8; 256 * 1024];
            let mut remaining = len;
            let mut counter = seed;
            while remaining > 0 {
                let n = remaining.min(block.len());
                for (i, byte) in block[..n].iter_mut().enumerate() {
                    *byte = counter.wrapping_add((i % 251) as u8);
                }
                counter = counter.wrapping_add(17);
                file.write_all(&block[..n]).unwrap();
                hasher.update(&block[..n]);
                remaining -= n;
            }
            hasher.finalize()
        };
        let expected_large_hash = write_pattern(&large_path, large_len, 3);
        let expected_image_hash = write_pattern(&image_path, image_len, 91);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver_identity = Identity {
            id: Uuid::new_v4(),
            name: "Receiver".into(),
            emoji: "💻".into(),
            transfer_port: addr.port(),
        };
        let receiver_config = AppConfig {
            config_dir: config_dir.clone(),
            identity: receiver_identity,
            download_dir: download_dir.clone(),
            settings: crate::config::Settings::default(),
            trusted_devices: TrustedDevices::load(config_dir.join("trusted-devices.json")).unwrap(),
            paired_devices: PairedDevices::load(config_dir.join("paired-devices.json")).unwrap(),
        };
        let registry = TransferRegistry::default();
        let server_registry = registry.clone();
        let server = tokio::spawn(async move {
            let _ = receive_loop(
                &listener,
                &server_registry,
                receiver_config,
                ReceivePolicy::AcceptAll,
                ClipboardBridge::new(),
                FeedbackReporter::default(),
            )
            .await;
        });

        // Monitor Tokio runtime responsiveness while transferring large payloads.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = Arc::clone(&done);
        let ticker = tokio::spawn(async move {
            let mut max_gap = Duration::ZERO;
            let mut ticks = 0_u32;
            let mut last = Instant::now();
            while !done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                time::sleep(Duration::from_millis(10)).await;
                let now = Instant::now();
                max_gap = max_gap.max(now.duration_since(last));
                last = now;
                ticks += 1;
            }
            (ticks, max_gap)
        });

        let sender_identity = Identity {
            id: Uuid::new_v4(),
            name: "Sender".into(),
            emoji: "🚀".into(),
            transfer_port: 42_490,
        };
        let receipt = send_paths(addr, &[large_path, image_path], &sender_identity)
            .await
            .unwrap();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let (_ticks, max_gap) = ticker.await.unwrap();
        server.abort();

        assert_eq!(receipt.files, 2);
        assert_eq!(receipt.bytes, (large_len + image_len) as u64);
        assert!(
            max_gap < Duration::from_millis(500),
            "Tokio runtime stalled for {max_gap:?} during large transfer"
        );

        let transfer_dir = std::fs::read_dir(&download_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(!transfer_dir.join(".clipit-resume.json").exists());
        assert!(!transfer_dir.join(".clipit-resume.log").exists());

        let hash_file = |path: &Path| -> blake3::Hash {
            let mut file = std::fs::File::open(path).unwrap();
            let mut hasher = blake3::Hasher::new();
            let mut buf = vec![0_u8; 256 * 1024];
            loop {
                let n = file.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            hasher.finalize()
        };
        assert_eq!(
            hash_file(&transfer_dir.join("large-archive.bin")),
            expected_large_hash
        );
        assert_eq!(
            hash_file(&transfer_dir.join("photo-4k.png")),
            expected_image_hash
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn staged_clipboard_image_routes_to_cache_and_cleans_up_only_on_native_apply() {
        let temp = tempfile::tempdir().unwrap();
        let download_dir = temp.path().join("downloads");
        let clipboard_cache_dir = temp.path().join("clipboard-cache");
        std::fs::create_dir_all(&download_dir).unwrap();
        std::fs::create_dir_all(&clipboard_cache_dir).unwrap();

        let sender_id = Uuid::new_v4();
        let make_manifest = |transfer_id: Uuid, intent: TransferIntent, filename: &str| Manifest {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: sender_id,
                name: "Sender".into(),
            },
            intent,
            transfer_id,
            chunk_size: 1024 * 1024,
            files: vec![FileEntry {
                relative_path: filename.into(),
                size: 4,
                modified_millis: 1,
                kind: EntryKind::File,
            }],
        };

        // 1. Staged clipboard image -> routed to clipboard_cache_dir, cleaned up after NativeImage.
        let native_id = Uuid::new_v4();
        let native_manifest = make_manifest(
            native_id,
            TransferIntent::Clipboard,
            "clipit-image-native.png",
        );
        let native_session = prepare_receive_session(
            &download_dir,
            &clipboard_cache_dir,
            native_manifest,
            vec![PathBuf::from("clipit-image-native.png")],
        )
        .await
        .unwrap();
        let native_root = {
            let mut guard = native_session.lock().await;
            assert!(guard.is_staged_clipboard_image);
            assert!(guard.transfer_root.starts_with(&clipboard_cache_dir));
            assert!(!guard.transfer_root.starts_with(&download_dir));
            let part = partial_path(&guard.transfer_root.join("clipit-image-native.png")).unwrap();
            std::fs::write(&part, b"data").unwrap();
            guard.completed.insert(ChunkRange {
                file_index: 0,
                offset: 0,
                length: 4,
            });
            guard.transfer_root.clone()
        };
        let registry = TransferRegistry::default();
        registry
            .sessions
            .lock()
            .await
            .insert(native_id, native_session);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let resp: Response = read_json(&mut client).await.unwrap();
            assert!(resp.ok);
        };
        let server_fut = async {
            let (server_stream, _) = listener.accept().await.unwrap();
            complete_transfer_with(
                server_stream,
                &registry,
                &FeedbackReporter::default(),
                CompleteTransfer {
                    version: PROTOCOL_VERSION,
                    sender: SenderIdentity {
                        id: sender_id,
                        name: "Sender".into(),
                    },
                    transfer_id: native_id,
                },
                |_| async { Ok(ImageApplyMode::NativeImage) },
                |_| async { panic!("should not use apply_files for staged image") },
            )
            .await
            .unwrap();
        };
        tokio::join!(client_fut, server_fut);
        assert!(
            !native_root.exists(),
            "native clipboard image apply must clean up staged file and Incoming-* dir"
        );
        assert_eq!(std::fs::read_dir(&download_dir).unwrap().count(), 0);

        // 2. Staged clipboard image with FileFallback -> stays in clipboard_cache_dir (not deleted).
        let fallback_id = Uuid::new_v4();
        let fallback_manifest = make_manifest(
            fallback_id,
            TransferIntent::Clipboard,
            "clipit-image-fallback.png",
        );
        let fallback_session = prepare_receive_session(
            &download_dir,
            &clipboard_cache_dir,
            fallback_manifest,
            vec![PathBuf::from("clipit-image-fallback.png")],
        )
        .await
        .unwrap();
        let fallback_root = {
            let mut guard = fallback_session.lock().await;
            let part =
                partial_path(&guard.transfer_root.join("clipit-image-fallback.png")).unwrap();
            std::fs::write(&part, b"data").unwrap();
            guard.completed.insert(ChunkRange {
                file_index: 0,
                offset: 0,
                length: 4,
            });
            guard.transfer_root.clone()
        };
        registry
            .sessions
            .lock()
            .await
            .insert(fallback_id, fallback_session);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_fut = async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            let resp: Response = read_json(&mut client).await.unwrap();
            assert!(resp.ok);
        };
        let server_fut = async {
            let (server_stream, _) = listener.accept().await.unwrap();
            complete_transfer_with(
                server_stream,
                &registry,
                &FeedbackReporter::default(),
                CompleteTransfer {
                    version: PROTOCOL_VERSION,
                    sender: SenderIdentity {
                        id: sender_id,
                        name: "Sender".into(),
                    },
                    transfer_id: fallback_id,
                },
                |_| async { Ok(ImageApplyMode::FileFallback) },
                |_| async { panic!("should not use apply_files directly") },
            )
            .await
            .unwrap();
        };
        tokio::join!(client_fut, server_fut);
        assert!(
            fallback_root.join("clipit-image-fallback.png").is_file(),
            "FileFallback must retain received staged image on disk for OS clipboard reference"
        );
        assert_eq!(std::fs::read_dir(&download_dir).unwrap().count(), 0);

        // 3. Regular clipboard file copy (non-staged filename) -> routed to download_dir and kept.
        let file_id = Uuid::new_v4();
        let file_manifest = make_manifest(file_id, TransferIntent::Clipboard, "vacation.png");
        let file_session = prepare_receive_session(
            &download_dir,
            &clipboard_cache_dir,
            file_manifest,
            vec![PathBuf::from("vacation.png")],
        )
        .await
        .unwrap();
        let file_root = file_session.lock().await.transfer_root.clone();
        assert!(!file_session.lock().await.is_staged_clipboard_image);
        assert!(file_root.starts_with(&download_dir));
    }

    #[test]
    fn cleanup_stale_partials_removes_old_artifacts_and_preserves_active_recent_and_completed() {
        let temp = tempfile::tempdir().unwrap();
        let download_dir = temp.path();

        let set_old = |path: &Path, age: Duration| {
            let mtime = SystemTime::now() - age;
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        };

        // 1. Stale incomplete transfer (> 7 days) -> should be fully removed.
        let stale_dir = download_dir.join("Incoming-stale1");
        std::fs::create_dir_all(stale_dir.join("nested")).unwrap();
        let stale_part = stale_dir.join("nested").join(".big.bin.clipit-part");
        let stale_resume = stale_dir.join(RESUME_FILE_NAME);
        let stale_log = stale_dir.join(RESUME_LOG_FILE_NAME);
        std::fs::write(&stale_part, b"partial").unwrap();
        std::fs::write(&stale_resume, b"{}").unwrap();
        std::fs::write(&stale_log, b"").unwrap();
        let eight_days = Duration::from_secs(8 * 24 * 60 * 60);
        set_old(&stale_part, eight_days);
        set_old(&stale_resume, eight_days);
        set_old(&stale_log, eight_days);

        // 2. Active incomplete transfer -> must be preserved even if old.
        let active_dir = download_dir.join("Incoming-active1");
        std::fs::create_dir_all(&active_dir).unwrap();
        let active_part = active_dir.join(".active.bin.clipit-part");
        std::fs::write(&active_part, b"active").unwrap();
        set_old(&active_part, eight_days);

        // 3. Recent incomplete transfer (< 7 days) -> must be preserved for resume.
        let recent_dir = download_dir.join("Incoming-recent1");
        std::fs::create_dir_all(&recent_dir).unwrap();
        let recent_part = recent_dir.join(".recent.bin.clipit-part");
        let recent_resume = recent_dir.join(RESUME_FILE_NAME);
        std::fs::write(&recent_part, b"recent").unwrap();
        std::fs::write(&recent_resume, b"{}").unwrap();

        // 4. Completed user transfer (> 7 days) -> must NEVER be removed.
        let completed_dir = download_dir.join("Incoming-done1");
        std::fs::create_dir_all(&completed_dir).unwrap();
        let completed_file = completed_dir.join("report.pdf");
        std::fs::write(&completed_file, b"important user file").unwrap();
        set_old(&completed_file, eight_days);

        // 5. Mixed dir with both a completed file and a stale partial (> 7 days) ->
        //    removes stale partial/resume artifacts but preserves completed user file.
        let mixed_dir = download_dir.join("Incoming-mixed1");
        std::fs::create_dir_all(&mixed_dir).unwrap();
        let mixed_done = mixed_dir.join("keep.txt");
        let mixed_part = mixed_dir.join(".abandoned.bin.clipit-part");
        std::fs::write(&mixed_done, b"completed").unwrap();
        std::fs::write(&mixed_part, b"partial").unwrap();
        set_old(&mixed_done, eight_days);
        set_old(&mixed_part, eight_days);

        // 6. Unrelated user directory -> must never be touched.
        let user_dir = download_dir.join("MyFolder");
        std::fs::create_dir_all(&user_dir).unwrap();

        let active_roots = HashSet::from([active_dir.clone()]);
        // Use a `now` 8 days in the future relative to creation so directory mtimes
        // (which cannot always be set with File::set_modified) are also > 7 days old
        // for the stale dirs, while recent_dir gets a fresh mtime right at `now`.
        let now = SystemTime::now() + eight_days;
        let fresh_time = now - Duration::from_secs(60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&recent_part)
            .unwrap()
            .set_modified(fresh_time)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&recent_resume)
            .unwrap()
            .set_modified(fresh_time)
            .unwrap();

        cleanup_stale_partials_in(download_dir, &active_roots, now, STALE_PARTIAL_RETENTION);

        assert!(!stale_dir.exists(), "stale incomplete dir must be removed");
        assert!(active_part.exists(), "active session must be preserved");
        assert!(recent_part.exists(), "recent partial must be preserved");
        assert!(recent_resume.exists(), "recent resume must be preserved");
        assert!(completed_file.exists(), "completed file must be preserved");
        assert!(
            mixed_done.exists(),
            "completed file in mixed dir must be preserved"
        );
        assert!(
            !mixed_part.exists(),
            "stale partial in mixed dir must be removed"
        );
        assert!(user_dir.is_dir(), "unrelated user dir must be preserved");
    }

    #[test]
    fn cleanup_clipboard_receive_cache_enforces_retention_and_size_cap() {
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = temp.path();

        let make_entry = |name: &str, bytes: usize| {
            let dir = cache_dir.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("clipit-image-test.png");
            std::fs::write(&file, vec![1_u8; bytes]).unwrap();
            (dir, file)
        };

        let (expired_dir, expired_file) = make_entry("Incoming-expired", 100);
        let (oldest_dir, oldest_file) = make_entry("Incoming-oldest", 100);
        let (newest_dir, newest_file) = make_entry("Incoming-newest", 100);
        let (active_dir, active_file) = make_entry("Incoming-active", 200);

        let now = SystemTime::now() + Duration::from_secs(48 * 60 * 60);
        let set_time = |file: &Path, time: SystemTime| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        set_time(&expired_file, now - Duration::from_secs(30 * 60 * 60));
        set_time(&oldest_file, now - Duration::from_secs(5 * 60 * 60));
        set_time(&newest_file, now - Duration::from_secs(60));
        set_time(&active_file, now - Duration::from_secs(40 * 60 * 60));

        let active_roots = HashSet::from([active_dir.clone()]);
        cleanup_clipboard_receive_cache_in(
            cache_dir,
            &active_roots,
            now,
            Duration::from_secs(24 * 60 * 60),
            120,
        );

        assert!(!expired_dir.exists(), "expired cache dir must be removed");
        assert!(
            !oldest_dir.exists(),
            "oldest cache dir should be evicted to respect size cap"
        );
        assert!(
            newest_dir.exists(),
            "newest cache dir within size cap must be kept"
        );
        assert!(
            active_dir.exists(),
            "active clipboard image transfer must never be removed"
        );
    }
}
