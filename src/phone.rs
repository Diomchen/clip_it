//! Token-protected LAN HTTP share behind the "send to phone" QR flow.
//!
//! Unlike the loopback-only picker/settings pages, this listener intentionally
//! binds LAN interfaces: the phone downloads directly from it. Every request
//! must carry the one-shot session token, and the process only serves the
//! files that were explicitly picked in the context menu.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, bail};
use qrcode::{Color, QrCode};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
    net::{TcpListener, TcpStream},
    time,
};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::panel::{BRAND, STYLE, html_escape, query_value};
use crate::protocol::{DISCOVERY_GROUP, DISCOVERY_PORT};

const STREAM_BUFFER: usize = 1024 * 1024;
const UPLOAD_BUFFER: usize = 64 * 1024;
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_UPLOAD_NAME_CHARS: usize = 180;
const MAX_RECENT_UPLOADS: usize = 20;
const MAX_LISTED_ROWS: usize = 800;
const ZIP32_LIMIT: u64 = u32::MAX as u64;
const ZIP_LOCAL_HEADER: u64 = 30;
const ZIP_DESCRIPTOR: u64 = 16;
const ZIP_CENTRAL_HEADER: u64 = 46;
const ZIP_EOCD: u64 = 22;
// 2026-01-01 00:00 in DOS date/time; stored ZIP entries all share it.
const ZIP_DOS_DATE: u16 = (46 << 9) | (1 << 5) | 1;
const ZIP_DOS_TIME: u16 = 0;

#[derive(Clone, Debug)]
pub struct SharedEntry {
    pub path: PathBuf,
    /// Forward-slash relative name shown on the phone and used inside the ZIP.
    pub name: String,
    pub size: u64,
}

/// Enumerate the regular files behind the picked paths. Directories are walked
/// recursively; symlinks and special files are skipped, matching the transfer
/// module's rules.
pub fn collect_entries(paths: &[PathBuf]) -> Result<Vec<SharedEntry>> {
    let mut entries = Vec::new();
    let mut used = HashSet::new();
    for root in paths {
        let metadata = std::fs::symlink_metadata(root)
            .with_context(|| format!("读取 {} 失败", root.display()))?;
        if metadata.is_file() {
            let name = root
                .file_name()
                .with_context(|| format!("路径缺少文件名: {}", root.display()))?
                .to_string_lossy()
                .into_owned();
            push_entry(&mut entries, &mut used, root.clone(), name, metadata.len());
        } else if metadata.is_dir() {
            let base = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "folder".into());
            for item in WalkDir::new(root) {
                let item = item.with_context(|| format!("遍历 {} 失败", root.display()))?;
                if !item.file_type().is_file() {
                    continue;
                }
                let relative = item.path().strip_prefix(root).context("目录前缀不一致")?;
                let mut name = base.clone();
                for part in relative.components() {
                    name.push('/');
                    name.push_str(&part.as_os_str().to_string_lossy());
                }
                let size = item.metadata()?.len();
                push_entry(
                    &mut entries,
                    &mut used,
                    item.path().to_path_buf(),
                    name,
                    size,
                );
            }
        }
    }
    if entries.is_empty() {
        bail!("所选内容中没有普通文件");
    }
    Ok(entries)
}

fn push_entry(
    entries: &mut Vec<SharedEntry>,
    used: &mut HashSet<String>,
    path: PathBuf,
    name: String,
    size: u64,
) {
    let mut candidate = name.clone();
    let mut counter = 2_u32;
    while !used.insert(candidate.clone()) {
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) if !extension.contains('/') && !stem.is_empty() => {
                (stem, Some(extension))
            }
            _ => (name.as_str(), None),
        };
        candidate = match extension {
            Some(extension) => format!("{stem} ({counter}).{extension}"),
            None => format!("{stem} ({counter})"),
        };
        counter += 1;
    }
    entries.push(SharedEntry {
        path,
        name: candidate,
        size,
    });
}

struct ZipPlan {
    content_length: u64,
}

pub fn upload_dir(download_dir: &Path) -> PathBuf {
    download_dir.join("Phone")
}

struct ShareContext {
    token: String,
    entries: Vec<SharedEntry>,
    page: String,
    zip_plan: Option<ZipPlan>,
    download_dir: PathBuf,
    downloads: Arc<AtomicU64>,
    uploads: Arc<AtomicU64>,
    uploaded_bytes: Arc<AtomicU64>,
    uploads_in_flight: Arc<AtomicU64>,
    upload_lock: tokio::sync::Mutex<()>,
    recent_uploads: Arc<Mutex<Vec<String>>>,
    last_activity: Arc<Mutex<Instant>>,
}

impl ShareContext {
    fn new(
        token: String,
        entries: Vec<SharedEntry>,
        device_name: &str,
        download_dir: PathBuf,
    ) -> Arc<Self> {
        let total_bytes = entries.iter().map(|entry| entry.size).sum();
        let zip_plan = if entries.len() > 1 {
            plan_zip(&entries)
        } else {
            None
        };
        let zip_available = zip_plan.is_some();
        Arc::new(Self {
            page: phone_page(device_name, &entries, total_bytes, zip_available, &token),
            token,
            entries,
            zip_plan,
            download_dir,
            downloads: Arc::new(AtomicU64::new(0)),
            uploads: Arc::new(AtomicU64::new(0)),
            uploaded_bytes: Arc::new(AtomicU64::new(0)),
            uploads_in_flight: Arc::new(AtomicU64::new(0)),
            upload_lock: tokio::sync::Mutex::new(()),
            recent_uploads: Arc::new(Mutex::new(Vec::new())),
            last_activity: Arc::new(Mutex::new(Instant::now())),
        })
    }

    fn touch(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }
}

pub struct PhoneShare {
    pub url: String,
    pub qr_svg: String,
    pub zip_available: bool,
    downloads: Arc<AtomicU64>,
    uploads: Arc<AtomicU64>,
    uploaded_bytes: Arc<AtomicU64>,
    uploads_in_flight: Arc<AtomicU64>,
    recent_uploads: Arc<Mutex<Vec<String>>>,
    last_activity: Arc<Mutex<Instant>>,
}

impl PhoneShare {
    pub async fn start(
        entries: Vec<SharedEntry>,
        device_name: &str,
        download_dir: PathBuf,
    ) -> Result<Self> {
        fs::create_dir_all(upload_dir(&download_dir))
            .await
            .context("创建手机接收目录失败")?;
        let ip = lan_ip()?;
        let listener = TcpListener::bind((ip, 0))
            .await
            .context("绑定手机分享端口失败")?;
        let port = listener.local_addr()?.port();
        let token = Uuid::new_v4().simple().to_string();
        let url = format!("http://{}/?t={token}", std::net::SocketAddr::new(ip, port));
        let qr_svg = qr_svg(&url)?;
        let context = ShareContext::new(token, entries, device_name, download_dir);
        let phone = Self {
            url,
            qr_svg,
            zip_available: context.zip_plan.is_some(),
            downloads: Arc::clone(&context.downloads),
            uploads: Arc::clone(&context.uploads),
            uploaded_bytes: Arc::clone(&context.uploaded_bytes),
            uploads_in_flight: Arc::clone(&context.uploads_in_flight),
            recent_uploads: Arc::clone(&context.recent_uploads),
            last_activity: Arc::clone(&context.last_activity),
        };
        tokio::spawn(serve(listener, context));
        Ok(phone)
    }

    pub fn downloads(&self) -> u64 {
        self.downloads.load(Ordering::Relaxed)
    }

    pub fn uploads(&self) -> u64 {
        self.uploads.load(Ordering::Relaxed)
    }

    pub fn uploaded_bytes(&self) -> u64 {
        self.uploaded_bytes.load(Ordering::Relaxed)
    }

    pub fn active_uploads(&self) -> u64 {
        self.uploads_in_flight.load(Ordering::Relaxed)
    }

    pub fn recent_uploads(&self, limit: usize) -> Vec<String> {
        self.recent_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn last_activity(&self) -> Instant {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Pick the local address a phone on the LAN can reach. Connecting a UDP
/// socket never sends packets; it only asks the OS which interface routes
/// towards the target. The discovery multicast route is probed first and
/// RFC1918 addresses win, so VPN/TUN adapters that capture the default route
/// (and hand out unreachable addresses) do not hijack the QR link.
pub fn lan_ip() -> Result<IpAddr> {
    if crate::config::loopback_only() {
        return Ok(Ipv4Addr::LOCALHOST.into());
    }
    if let Some(value) = std::env::var_os("CLIP_IT_PHONE_IP") {
        return value
            .to_string_lossy()
            .trim()
            .parse()
            .context("CLIP_IT_PHONE_IP 不是有效的 IP 地址");
    }
    let mut candidates: Vec<IpAddr> = Vec::new();
    for target in [(DISCOVERY_GROUP, DISCOVERY_PORT), ("8.8.8.8", 80_u16)] {
        let Ok(socket) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        if let Ok(addr) = socket.local_addr() {
            let ip = addr.ip();
            if !ip.is_loopback() && !ip.is_unspecified() && !candidates.contains(&ip) {
                candidates.push(ip);
            }
        }
    }
    candidates
        .iter()
        .find(|ip| match ip {
            IpAddr::V4(v4) => v4.is_private(),
            IpAddr::V6(_) => false,
        })
        .or_else(|| candidates.first())
        .copied()
        .context("未找到局域网网卡地址")
}

fn qr_svg(data: &str) -> Result<String> {
    let code = QrCode::new(data.as_bytes()).context("生成二维码失败")?;
    let width = code.width() as u32;
    let quiet = 4_u32;
    let size = width + quiet * 2;
    let mut path = String::new();
    for (index, color) in code.to_colors().into_iter().enumerate() {
        if color == Color::Dark {
            let x = index as u32 % width + quiet;
            let y = index as u32 / width + quiet;
            path.push_str(&format!("M{x} {y}h1v1h-1z"));
        }
    }
    Ok(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" shape-rendering=\"crispEdges\" role=\"img\" aria-label=\"手机下载二维码\"><path d=\"{path}\" fill=\"currentColor\"/></svg>"
    ))
}

async fn serve(listener: TcpListener, context: Arc<ShareContext>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let context = Arc::clone(&context);
                tokio::spawn(async move {
                    if let Err(error) = handle(stream, &context).await {
                        eprintln!("手机分享请求失败: {error:#}");
                    }
                });
            }
            Err(error) => {
                eprintln!("手机分享监听失败: {error}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

async fn handle(mut stream: TcpStream, context: &ShareContext) -> Result<()> {
    let request = read_http_head(&mut stream).await?;
    let first_line = request.head.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or("/");
    if query_value(target, "t") != Some(context.token.as_str()) {
        return respond_text(&mut stream, 403, "text/plain; charset=utf-8", "Forbidden").await;
    }
    context.touch();
    let path = target.split('?').next().unwrap_or("/");
    if method == "POST" && path == "/u" {
        return receive_upload(
            &mut stream,
            context,
            &request.head,
            &request.leftover,
            target,
        )
        .await;
    }
    if method != "GET" {
        return respond_text(
            &mut stream,
            405,
            "text/plain; charset=utf-8",
            "Method Not Allowed",
        )
        .await;
    }
    if path == "/" {
        return respond_text(&mut stream, 200, "text/html; charset=utf-8", &context.page).await;
    }
    if let Some(index) = path.strip_prefix("/f/") {
        let entry = index
            .parse::<usize>()
            .ok()
            .and_then(|index| context.entries.get(index));
        return match entry {
            Some(entry) => {
                stream_file(&mut stream, entry).await?;
                context.downloads.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            None => respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await,
        };
    }
    if path == "/zip" {
        return match &context.zip_plan {
            Some(plan) => {
                stream_zip(&mut stream, &context.entries, plan).await?;
                context.downloads.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            None => respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await,
        };
    }
    respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await
}

async fn read_http_head(stream: &mut TcpStream) -> Result<HttpRequest> {
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = std::str::from_utf8(&buffer[..position])
                .context("请求头不是有效的 UTF-8")?
                .to_owned();
            let leftover = buffer[position + 4..].to_vec();
            return Ok(HttpRequest { head, leftover });
        }
        if buffer.len() > MAX_HEADER_BYTES {
            bail!("请求头过大");
        }
        let read = time::timeout(std::time::Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .context("等待手机请求超时")??;
        if read == 0 {
            bail!("请求头不完整");
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

struct HttpRequest {
    head: String,
    leftover: Vec<u8>,
}

async fn receive_upload(
    stream: &mut TcpStream,
    context: &ShareContext,
    head: &str,
    leftover: &[u8],
    target: &str,
) -> Result<()> {
    let Some(length) =
        header_value(head, "content-length").and_then(|value| value.parse::<u64>().ok())
    else {
        return respond_json(
            stream,
            411,
            &serde_json::json!({"ok": false, "message": "缺少有效的 Content-Length"}),
        )
        .await;
    };
    if length > MAX_UPLOAD_BYTES {
        return respond_json(
            stream,
            413,
            &serde_json::json!({
                "ok": false,
                "message": format!("单个文件不能超过 {}", format_bytes(MAX_UPLOAD_BYTES)),
            }),
        )
        .await;
    }
    let Some(raw_name) = query_value(target, "name") else {
        return respond_json(
            stream,
            400,
            &serde_json::json!({"ok": false, "message": "缺少文件名"}),
        )
        .await;
    };
    let name = match percent_decode(raw_name).and_then(|name| sanitize_upload_name(&name)) {
        Ok(name) => name,
        Err(error) => {
            return respond_json(
                stream,
                400,
                &serde_json::json!({"ok": false, "message": error.to_string()}),
            )
            .await;
        }
    };

    context.uploads_in_flight.fetch_add(1, Ordering::SeqCst);
    let result = write_upload(stream, context, leftover, length, &name).await;
    context.uploads_in_flight.fetch_sub(1, Ordering::SeqCst);
    context.touch();
    match result {
        Ok((final_name, bytes)) => {
            context.uploads.fetch_add(1, Ordering::Relaxed);
            context.uploaded_bytes.fetch_add(bytes, Ordering::Relaxed);
            if let Ok(mut recent) = context.recent_uploads.lock() {
                if recent.len() == MAX_RECENT_UPLOADS {
                    recent.remove(0);
                }
                recent.push(final_name.clone());
            }
            println!("已接收手机上传 {}（{}）", final_name, format_bytes(bytes));
            respond_json(
                stream,
                200,
                &serde_json::json!({
                    "ok": true,
                    "message": format!("已上传 {final_name}"),
                    "name": final_name,
                    "bytes": bytes,
                }),
            )
            .await
        }
        Err(error) => {
            eprintln!("手机上传失败: {error:#}");
            respond_json(
                stream,
                500,
                &serde_json::json!({"ok": false, "message": format!("上传失败: {error:#}")}),
            )
            .await
        }
    }
}

async fn write_upload(
    stream: &mut TcpStream,
    context: &ShareContext,
    leftover: &[u8],
    length: u64,
    name: &str,
) -> Result<(String, u64)> {
    let dir = upload_dir(&context.download_dir);
    fs::create_dir_all(&dir)
        .await
        .context("创建手机接收目录失败")?;
    let temp = dir.join(format!(".clipit-upload-{}.part", Uuid::new_v4().simple()));
    let result = async {
        let mut file = fs::File::create(&temp)
            .await
            .with_context(|| format!("创建临时上传文件失败: {}", temp.display()))?;
        let mut remaining = length;
        let initial = (leftover.len() as u64).min(remaining) as usize;
        if initial > 0 {
            file.write_all(&leftover[..initial]).await?;
            remaining -= initial as u64;
        }
        let mut buffer = vec![0_u8; UPLOAD_BUFFER];
        while remaining > 0 {
            let wanted = usize::try_from(remaining.min(UPLOAD_BUFFER as u64))?;
            let read = time::timeout(
                std::time::Duration::from_secs(60),
                stream.read(&mut buffer[..wanted]),
            )
            .await
            .context("等待手机上传数据超时")??;
            if read == 0 {
                bail!("手机上传连接中断");
            }
            file.write_all(&buffer[..read]).await?;
            remaining -= read as u64;
        }
        file.flush().await?;
        drop(file);
        let _guard = context.upload_lock.lock().await;
        let (final_name, destination) = choose_destination(&dir, name).await?;
        fs::rename(&temp, &destination)
            .await
            .with_context(|| format!("保存上传文件 {} 失败", final_name))?;
        Ok::<_, anyhow::Error>((final_name, length))
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&temp).await;
    }
    result
}

async fn choose_destination(dir: &Path, name: &str) -> Result<(String, PathBuf)> {
    let mut counter = 1_u32;
    loop {
        let candidate = if counter == 1 {
            name.to_owned()
        } else {
            numbered_name(name, counter)
        };
        let path = dir.join(&candidate);
        match fs::metadata(&path).await {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((candidate, path));
            }
            Err(error) => return Err(error.into()),
        }
        counter = counter.checked_add(1).context("文件重名过多")?;
    }
}

fn numbered_name(name: &str, counter: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{stem} ({counter}).{extension}")
        }
        _ => format!("{name} ({counter})"),
    }
}

fn sanitize_upload_name(raw: &str) -> Result<String> {
    let base = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    let cleaned = base
        .chars()
        .filter(|character| !character.is_control())
        .map(|character| match character {
            ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect::<String>();
    let trimmed = cleaned.trim().trim_end_matches([' ', '.']).trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        bail!("文件名无效");
    }
    let limited = trimmed
        .chars()
        .take(MAX_UPLOAD_NAME_CHARS)
        .collect::<String>();
    let limited = limited.trim_end_matches([' ', '.']);
    if limited.is_empty() {
        bail!("文件名无效");
    }
    let stem = limited.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() > 3
            && stem[3..].bytes().all(|byte| byte.is_ascii_digit()));
    Ok(if reserved {
        format!("_{limited}")
    } else {
        limited.to_owned()
    })
}

fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let high = hex_digit(bytes[index + 1]).context("文件名编码无效")?;
                let low = hex_digit(bytes[index + 2]).context("文件名编码无效")?;
                decoded.push((high << 4) | low);
                index += 3;
            }
            b'%' => bail!("文件名编码无效"),
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).context("文件名不是有效的 UTF-8")
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn stream_file(stream: &mut TcpStream, entry: &SharedEntry) -> Result<()> {
    let size = fs::metadata(&entry.path).await?.len();
    let file = fs::File::open(&entry.path)
        .await
        .with_context(|| format!("打开 {} 失败", entry.path.display()))?;
    let filename = entry.name.rsplit('/').next().unwrap_or(&entry.name);
    let header = download_header(size, "application/octet-stream", filename);
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER, stream);
    writer.write_all(header.as_bytes()).await?;
    let mut reader = file.take(size);
    let mut buffer = vec![0_u8; STREAM_BUFFER];
    let mut written = 0_u64;
    loop {
        let length = reader.read(&mut buffer).await?;
        if length == 0 {
            break;
        }
        written += length as u64;
        writer.write_all(&buffer[..length]).await?;
    }
    writer.flush().await?;
    if written != size {
        bail!("文件在分享过程中被修改: {}", entry.name);
    }
    Ok(())
}

fn plan_zip(entries: &[SharedEntry]) -> Option<ZipPlan> {
    if entries.len() > u16::MAX as usize {
        return None;
    }
    let mut offset = 0_u64;
    let mut central = 0_u64;
    for entry in entries {
        if entry.size > ZIP32_LIMIT {
            return None;
        }
        let name = entry.name.len() as u64;
        offset += ZIP_LOCAL_HEADER + name + entry.size + ZIP_DESCRIPTOR;
        central += ZIP_CENTRAL_HEADER + name;
    }
    if offset > ZIP32_LIMIT {
        return None;
    }
    Some(ZipPlan {
        content_length: offset + central + ZIP_EOCD,
    })
}

async fn stream_zip(stream: &mut TcpStream, entries: &[SharedEntry], plan: &ZipPlan) -> Result<()> {
    let header = download_header(
        plan.content_length,
        "application/zip",
        &format!("ClipIt-{}-files.zip", entries.len()),
    );
    let mut writer = BufWriter::with_capacity(STREAM_BUFFER, stream);
    writer.write_all(header.as_bytes()).await?;
    let mut central = Vec::new();
    let mut offset = 0_u64;
    let mut buffer = vec![0_u8; STREAM_BUFFER];
    for entry in entries {
        let name = entry.name.as_bytes();
        writer.write_all(&zip_local_header(name)).await?;
        let file = fs::File::open(&entry.path)
            .await
            .with_context(|| format!("打开 {} 失败", entry.path.display()))?;
        let mut reader = file.take(entry.size);
        let mut crc = 0xFFFF_FFFF_u32;
        let mut written = 0_u64;
        loop {
            let length = reader.read(&mut buffer).await?;
            if length == 0 {
                break;
            }
            crc = crc32_update(crc, &buffer[..length]);
            written += length as u64;
            writer.write_all(&buffer[..length]).await?;
        }
        if written != entry.size {
            bail!("文件在打包过程中被修改: {}", entry.name);
        }
        let crc = crc ^ 0xFFFF_FFFF;
        writer.write_all(&zip_descriptor(crc, written)).await?;
        central.extend_from_slice(&zip_central_entry(name, crc, written, offset));
        offset += ZIP_LOCAL_HEADER + name.len() as u64 + written + ZIP_DESCRIPTOR;
    }
    let central_length = central.len() as u64;
    writer.write_all(&central).await?;
    writer
        .write_all(&zip_eocd(entries.len() as u16, central_length, offset))
        .await?;
    writer.flush().await?;
    Ok(())
}

fn zip_local_header(name: &[u8]) -> Vec<u8> {
    let mut header = Vec::with_capacity(ZIP_LOCAL_HEADER as usize + name.len());
    header.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
    header.extend_from_slice(&20_u16.to_le_bytes());
    // Bit 3: sizes/CRC follow in a data descriptor. Bit 11: UTF-8 names.
    header.extend_from_slice(&0x0808_u16.to_le_bytes());
    header.extend_from_slice(&0_u16.to_le_bytes());
    header.extend_from_slice(&ZIP_DOS_TIME.to_le_bytes());
    header.extend_from_slice(&ZIP_DOS_DATE.to_le_bytes());
    header.extend_from_slice(&[0_u8; 12]);
    header.extend_from_slice(&(name.len() as u16).to_le_bytes());
    header.extend_from_slice(&0_u16.to_le_bytes());
    header.extend_from_slice(name);
    header
}

fn zip_descriptor(crc: u32, size: u64) -> Vec<u8> {
    let mut descriptor = Vec::with_capacity(ZIP_DESCRIPTOR as usize);
    descriptor.extend_from_slice(&0x0807_4b50_u32.to_le_bytes());
    descriptor.extend_from_slice(&crc.to_le_bytes());
    descriptor.extend_from_slice(&(size as u32).to_le_bytes());
    descriptor.extend_from_slice(&(size as u32).to_le_bytes());
    descriptor
}

fn zip_central_entry(name: &[u8], crc: u32, size: u64, offset: u64) -> Vec<u8> {
    let mut entry = Vec::with_capacity(ZIP_CENTRAL_HEADER as usize + name.len());
    entry.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
    entry.extend_from_slice(&20_u16.to_le_bytes());
    entry.extend_from_slice(&20_u16.to_le_bytes());
    entry.extend_from_slice(&0x0808_u16.to_le_bytes());
    entry.extend_from_slice(&0_u16.to_le_bytes());
    entry.extend_from_slice(&ZIP_DOS_TIME.to_le_bytes());
    entry.extend_from_slice(&ZIP_DOS_DATE.to_le_bytes());
    entry.extend_from_slice(&crc.to_le_bytes());
    entry.extend_from_slice(&(size as u32).to_le_bytes());
    entry.extend_from_slice(&(size as u32).to_le_bytes());
    entry.extend_from_slice(&(name.len() as u16).to_le_bytes());
    entry.extend_from_slice(&0_u16.to_le_bytes());
    entry.extend_from_slice(&0_u16.to_le_bytes());
    entry.extend_from_slice(&0_u16.to_le_bytes());
    entry.extend_from_slice(&0_u16.to_le_bytes());
    entry.extend_from_slice(&0_u32.to_le_bytes());
    entry.extend_from_slice(&(offset as u32).to_le_bytes());
    entry.extend_from_slice(name);
    entry
}

fn zip_eocd(count: u16, central_length: u64, central_offset: u64) -> Vec<u8> {
    let mut eocd = Vec::with_capacity(ZIP_EOCD as usize);
    eocd.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd.extend_from_slice(&count.to_le_bytes());
    eocd.extend_from_slice(&count.to_le_bytes());
    eocd.extend_from_slice(&(central_length as u32).to_le_bytes());
    eocd.extend_from_slice(&(central_offset as u32).to_le_bytes());
    eocd.extend_from_slice(&0_u16.to_le_bytes());
    eocd
}

fn crc32_table() -> &'static [u32; 256] {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0_u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 == 1 {
                    0xEDB8_8320 ^ (value >> 1)
                } else {
                    value >> 1
                };
            }
            *slot = value;
        }
        table
    })
}

fn crc32_update(state: u32, data: &[u8]) -> u32 {
    let table = crc32_table();
    let mut state = state;
    for &byte in data {
        state = table[((state ^ byte as u32) & 0xFF) as usize] ^ (state >> 8);
    }
    state
}

fn download_header(length: u64, content_type: &str, filename: &str) -> String {
    let fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {length}\r\nContent-Disposition: attachment; filename=\"{fallback}\"; filename*=UTF-8''{}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        percent_encode(filename)
    )
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn respond_json(stream: &mut TcpStream, status: u16, body: &serde_json::Value) -> Result<()> {
    respond_body(
        stream,
        status,
        "application/json; charset=utf-8",
        &body.to_string(),
    )
    .await
}

async fn respond_text(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    respond_body(stream, status, content_type, body).await
}

async fn respond_body(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'self'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn phone_page(
    device_name: &str,
    entries: &[SharedEntry],
    total_bytes: u64,
    zip_available: bool,
    token: &str,
) -> String {
    let mut rows = String::new();
    let limit = if zip_available {
        MAX_LISTED_ROWS
    } else {
        entries.len()
    };
    for (index, entry) in entries.iter().take(limit).enumerate() {
        rows.push_str(&format!(
            "<li><a href=\"/f/{index}?t={token}\" download><span class=\"name\">{}</span><span class=\"size\">{}</span></a></li>",
            html_escape(&entry.name),
            format_bytes(entry.size)
        ));
    }
    let overflow = if entries.len() > limit {
        format!(
            "<p class=\"more\">… 其余 {} 个文件请使用打包下载</p>",
            entries.len() - limit
        )
    } else {
        String::new()
    };
    let zip_button = if zip_available {
        format!("<a class=\"primary zip\" href=\"/zip?t={token}\" download>下载全部文件（ZIP）</a>")
    } else {
        String::new()
    };
    let download_section = if entries.is_empty() {
        "<section><h1>手机互传</h1><p>这台电脑暂时没有待下载的文件。你可以在下方把手机里的文件传到电脑。</p></section>".to_owned()
    } else {
        format!(
            r#"<section><h1>下载文件</h1><p>来自 {} · {} 个文件 · {}</p>
            {zip_button}<ul class="files">{rows}</ul>{overflow}</section>"#,
            html_escape(device_name),
            entries.len(),
            format_bytes(total_bytes)
        )
    };
    PHONE_SHARE_PAGE
        .replace("__STYLE__", STYLE)
        .replace("__BRAND__", BRAND)
        .replace("__SECTIONS__", &download_section)
        .replace("__TOKEN__", token)
}

const PHONE_SHARE_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>手机互传 · ClipIt</title><style>__STYLE__</style></head>
<body><main class="compact">__BRAND__
__SECTIONS__
<section class="upload" aria-labelledby="uploadTitle">
  <h2 id="uploadTitle">从手机传到电脑</h2>
  <p>选择文件或照片，直接上传到这台电脑。</p>
  <form id="uploadForm">
    <input id="uploadFiles" type="file" multiple aria-label="选择要上传的文件">
    <button class="primary" id="uploadButton" type="submit">上传到电脑</button>
  </form>
  <p id="uploadStatus" class="status" role="status"></p>
  <ul id="uploadedList" class="files"></ul>
</section>
<footer>仅在可信局域网内使用。局域网内拿到链接的人都能上传或下载。上传的文件保存在电脑的 ClipIt 接收目录。用完请在电脑上结束分享。</footer>
</main>
<script>
const token = '__TOKEN__';
const form = document.getElementById('uploadForm');
const input = document.getElementById('uploadFiles');
const button = document.getElementById('uploadButton');
const status = document.getElementById('uploadStatus');
const uploaded = document.getElementById('uploadedList');
function formatBytes(bytes) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = Number(bytes) || 0, unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${units[unit]}`;
}
function addUploaded(name, bytes) {
  const item = document.createElement('li');
  const label = document.createElement('span');
  label.className = 'name';
  label.textContent = name;
  const size = document.createElement('span');
  size.className = 'size';
  size.textContent = formatBytes(bytes);
  const row = document.createElement('div');
  row.className = 'uploaded-row';
  row.append(label, size);
  item.append(row);
  uploaded.append(item);
}
form.onsubmit = async event => {
  event.preventDefault();
  const files = [...input.files];
  if (!files.length) { status.textContent = '请先选择要上传的文件'; return; }
  button.disabled = true; input.disabled = true;
  let done = 0;
  try {
    for (const file of files) {
      status.textContent = `正在上传 ${done + 1}/${files.length}：${file.name}`;
      const url = `/u?t=${encodeURIComponent(token)}&name=${encodeURIComponent(file.name)}`;
      const response = await fetch(url, {method: 'POST', headers: {'Content-Type': 'application/octet-stream'}, body: file});
      let data = null;
      try { data = await response.json(); } catch {}
      if (!response.ok || !data || !data.ok) throw Error((data && data.message) || `上传失败（HTTP ${response.status}）`);
      addUploaded(data.name || file.name, data.bytes ?? file.size);
      done++;
    }
    status.className = 'status ok';
    status.textContent = `已上传 ${done} 个文件到电脑`;
    form.reset();
  } catch (error) {
    status.className = 'status error';
    status.textContent = `已上传 ${done}/${files.length} 个文件：${error.message}`;
  } finally {
    button.disabled = false; input.disabled = false;
  }
};
</script>
</body></html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vector() {
        let crc = crc32_update(0xFFFF_FFFF, b"123456789") ^ 0xFFFF_FFFF;
        assert_eq!(crc, 0xCBF4_3926);
    }

    #[test]
    fn zip_plan_matches_streamed_layout() {
        let entries = vec![
            SharedEntry {
                path: PathBuf::from("a"),
                name: "a.txt".into(),
                size: 5,
            },
            SharedEntry {
                path: PathBuf::from("b"),
                name: "dir/b.bin".into(),
                size: 1000,
            },
        ];
        let plan = plan_zip(&entries).expect("zip 计划应当可用");
        let locals: u64 = entries
            .iter()
            .map(|entry| ZIP_LOCAL_HEADER + entry.name.len() as u64 + entry.size + ZIP_DESCRIPTOR)
            .sum();
        let central: u64 = entries
            .iter()
            .map(|entry| ZIP_CENTRAL_HEADER + entry.name.len() as u64)
            .sum();
        assert_eq!(plan.content_length, locals + central + ZIP_EOCD);
        assert_eq!(
            zip_local_header(entries[0].name.as_bytes()).len() as u64,
            ZIP_LOCAL_HEADER + entries[0].name.len() as u64
        );
        assert_eq!(zip_descriptor(0, 0).len() as u64, ZIP_DESCRIPTOR);
        assert_eq!(
            zip_central_entry(entries[1].name.as_bytes(), 0, 0, 0).len() as u64,
            ZIP_CENTRAL_HEADER + entries[1].name.len() as u64
        );
        assert_eq!(zip_eocd(2, 0, 0).len() as u64, ZIP_EOCD);
    }

    #[test]
    fn zip_plan_rejects_oversized_entries() {
        let entries = vec![SharedEntry {
            path: PathBuf::from("big"),
            name: "big.bin".into(),
            size: ZIP32_LIMIT + 1,
        }];
        assert!(plan_zip(&entries).is_none());
    }

    #[test]
    fn duplicate_names_are_disambiguated() {
        let mut entries = Vec::new();
        let mut used = HashSet::new();
        push_entry(
            &mut entries,
            &mut used,
            PathBuf::from("1"),
            "a.txt".into(),
            1,
        );
        push_entry(
            &mut entries,
            &mut used,
            PathBuf::from("2"),
            "a.txt".into(),
            1,
        );
        push_entry(
            &mut entries,
            &mut used,
            PathBuf::from("3"),
            "a.txt".into(),
            1,
        );
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[1].name, "a (2).txt");
        assert_eq!(entries[2].name, "a (3).txt");
    }

    #[test]
    fn download_header_escapes_filename() {
        let header = download_header(9, "application/octet-stream", "报 告\".pdf");
        // The ASCII fallback must not leak quotes or raw non-ASCII bytes.
        assert!(header.contains("filename=\"_ __.pdf\""));
        assert!(header.contains("filename*=UTF-8''%E6%8A%A5%20%E5%91%8A%22.pdf"));
        assert!(header.ends_with("\r\n\r\n"));
    }

    #[test]
    fn upload_names_are_reduced_to_safe_basenames() {
        assert_eq!(sanitize_upload_name("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_upload_name("C:\\temp\\a:b?.png").unwrap(),
            "a_b_.png"
        );
        assert!(sanitize_upload_name("  ..  ").is_err());
        assert_eq!(sanitize_upload_name("CON.txt").unwrap(), "_CON.txt");
        assert!(sanitize_upload_name("\0\n").is_err());
    }

    #[test]
    fn decodes_percent_encoded_upload_names() {
        assert_eq!(
            percent_decode("photo%20one%2Btwo.png").unwrap(),
            "photo one+two.png"
        );
        assert_eq!(percent_decode("a+b.png").unwrap(), "a b.png");
        assert!(percent_decode("%ZZ").is_err());
    }

    #[test]
    fn parses_content_length_case_insensitively() {
        let head = "POST /u?t=x HTTP/1.1\r\nHost: phone\r\ncontent-length: 42";
        assert_eq!(header_value(head, "Content-Length"), Some("42"));
        assert_eq!(header_value(head, "x-missing"), None);
    }

    #[test]
    fn phone_page_without_files_still_offers_upload() {
        let page = phone_page("Host", &[], 0, false, "token123");
        assert!(page.contains("id=\"uploadForm\""));
        assert!(page.contains("/u?t="));
        assert!(page.contains("token123"));
        assert!(!page.contains("__TOKEN__"));
        assert!(!page.contains("__SECTIONS__"));
        assert!(!page.contains("__BRAND__"));
    }

    #[tokio::test]
    async fn uploads_stream_to_phone_directory_and_disambiguate_names() {
        let root = tempfile::tempdir().unwrap();
        let download_dir = root.path().join("downloads");
        let context = ShareContext::new("secret".into(), Vec::new(), "Host", download_dir.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, context));

        async fn upload(
            address: std::net::SocketAddr,
            token: &str,
            name: &str,
            body: &[u8],
        ) -> String {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let request = format!(
                "POST /u?t={token}&name={name} HTTP/1.1\r\nHost: phone\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await.unwrap();
            String::from_utf8(response).unwrap()
        }

        let response = upload(
            address,
            "secret",
            "..%2F..%2Fphoto%20one.jpg",
            b"hello phone",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(
            response.contains("\"name\":\"photo one.jpg\""),
            "{response}"
        );
        let saved = upload_dir(&download_dir).join("photo one.jpg");
        assert_eq!(fs::read(&saved).await.unwrap(), b"hello phone");

        let response = upload(address, "secret", "photo%20one.jpg", b"second").await;
        assert!(
            response.contains("\"name\":\"photo one (2).jpg\""),
            "{response}"
        );
        assert_eq!(
            fs::read(upload_dir(&download_dir).join("photo one (2).jpg"))
                .await
                .unwrap(),
            b"second"
        );

        // Wrong token and missing Content-Length never touch the filesystem.
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"GET /?t=wrong HTTP/1.1\r\nHost: phone\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(
            String::from_utf8(response)
                .unwrap()
                .starts_with("HTTP/1.1 403")
        );

        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(b"POST /u?t=secret&name=a.txt HTTP/1.1\r\nHost: phone\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(
            String::from_utf8(response)
                .unwrap()
                .starts_with("HTTP/1.1 411")
        );
    }
}
