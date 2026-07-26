//! Token-protected LAN HTTP share behind the "send to phone" QR flow.
//!
//! Unlike the loopback-only picker/settings pages, this listener intentionally
//! binds LAN interfaces: the phone downloads directly from it. Every request
//! must carry the one-shot session token, and the process only serves the
//! files that were explicitly picked in the context menu.

use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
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
};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::protocol::{DISCOVERY_GROUP, DISCOVERY_PORT};

const STREAM_BUFFER: usize = 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024;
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

struct ShareContext {
    token: String,
    entries: Vec<SharedEntry>,
    page: String,
    zip_plan: Option<ZipPlan>,
    downloads: Arc<AtomicU64>,
    last_activity: Arc<Mutex<Instant>>,
}

pub struct PhoneShare {
    pub url: String,
    pub qr_svg: String,
    pub zip_available: bool,
    downloads: Arc<AtomicU64>,
    last_activity: Arc<Mutex<Instant>>,
}

impl PhoneShare {
    pub async fn start(entries: Vec<SharedEntry>, device_name: &str) -> Result<Self> {
        if entries.is_empty() {
            bail!("没有可分享的文件");
        }
        let ip = lan_ip()?;
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .context("绑定手机分享端口失败")?;
        let port = listener.local_addr()?.port();
        let token = Uuid::new_v4().simple().to_string();
        let url = format!("http://{ip}:{port}/?t={token}");
        let qr_svg = qr_svg(&url)?;
        let total_bytes = entries.iter().map(|entry| entry.size).sum();
        let zip_plan = if entries.len() > 1 {
            plan_zip(&entries)
        } else {
            None
        };
        let zip_available = zip_plan.is_some();
        let downloads = Arc::new(AtomicU64::new(0));
        let last_activity = Arc::new(Mutex::new(Instant::now()));
        let context = Arc::new(ShareContext {
            page: phone_page(device_name, &entries, total_bytes, zip_available, &token),
            token,
            entries,
            zip_plan,
            downloads: Arc::clone(&downloads),
            last_activity: Arc::clone(&last_activity),
        });
        tokio::spawn(serve(listener, context));
        Ok(Self {
            url,
            qr_svg,
            zip_available,
            downloads,
            last_activity,
        })
    }

    pub fn downloads(&self) -> u64 {
        self.downloads.load(Ordering::Relaxed)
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
fn lan_ip() -> Result<IpAddr> {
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
    if let Ok(mut guard) = context.last_activity.lock() {
        *guard = Instant::now();
    }
    let head = read_head(&mut stream).await?;
    let target = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    if query_value(target, "t") != Some(context.token.as_str()) {
        return respond_text(&mut stream, 403, "text/plain; charset=utf-8", "Forbidden").await;
    }
    let path = target.split('?').next().unwrap_or("/");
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
                context.downloads.fetch_add(1, Ordering::Relaxed);
                stream_file(&mut stream, entry).await
            }
            None => respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await,
        };
    }
    if path == "/zip" {
        return match &context.zip_plan {
            Some(plan) => {
                context.downloads.fetch_add(1, Ordering::Relaxed);
                stream_zip(&mut stream, &context.entries, plan).await
            }
            None => respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await,
        };
    }
    respond_text(&mut stream, 404, "text/plain; charset=utf-8", "Not found").await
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

async fn read_head(stream: &mut TcpStream) -> Result<String> {
    let mut data = vec![0_u8; MAX_REQUEST_BYTES];
    let length = stream.read(&mut data).await?;
    Ok(String::from_utf8_lossy(&data[..length]).into_owned())
}

async fn respond_text(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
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
    for (index, entry) in entries.iter().take(MAX_LISTED_ROWS).enumerate() {
        rows.push_str(&format!(
            "<li><a href=\"/f/{index}?t={token}\" download><span class=\"name\">{}</span><span class=\"size\">{}</span></a></li>",
            html_escape(&entry.name),
            format_bytes(entry.size)
        ));
    }
    let overflow = if entries.len() > MAX_LISTED_ROWS {
        format!(
            "<p class=\"more\">… 其余 {} 个文件请使用打包下载</p>",
            entries.len() - MAX_LISTED_ROWS
        )
    } else {
        String::new()
    };
    let zip_button = if zip_available {
        format!(
            "<a class=\"zip\" href=\"/zip?t={token}\" download>[ 打包下载全部 · STORED ZIP ]</a>"
        )
    } else {
        String::new()
    };
    format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>CLIP-IT PHONE LINK</title><style>\
:root{{color-scheme:dark;--p:#ffb000;--pd:#8f6c1c;--pb:#ffdf8a}}*{{box-sizing:border-box;margin:0}}\
html{{background:#020101}}body{{min-height:100vh;background:radial-gradient(ellipse at 50% 30%,#0d0803 0,#020101 80%);color:var(--p);font:13px/1.6 \"Cascadia Mono\",Consolas,ui-monospace,Menlo,monospace;padding:18px 10px 44px;text-shadow:0 0 6px rgba(255,176,0,.3)}}\
body:before{{content:\"\";position:fixed;inset:0;pointer-events:none;z-index:60;background:repeating-linear-gradient(0deg,transparent 0 2px,rgba(0,0,0,.22) 2px 3px)}}\
.screen{{max-width:640px;margin:auto;border:3px double var(--pd);background:rgba(8,5,1,.8);box-shadow:0 0 34px rgba(255,176,0,.08);padding-bottom:12px}}\
.bar{{display:flex;justify-content:space-between;gap:8px;padding:3px 10px;background:var(--p);color:#060402;text-shadow:none;font-weight:700}}\
.bar .blink{{animation:blink 1.1s steps(1) infinite}}\
.pline{{padding:4px 10px 0;overflow-wrap:anywhere}}.dim{{color:var(--pd)}}\
.rule{{display:flex;white-space:nowrap;color:var(--pd);padding:0 10px;margin-top:8px}}.rule b{{color:var(--p);font-weight:400}}.rule i{{flex:1;overflow:hidden;font-style:normal}}\
.zip{{display:block;margin:8px 10px 4px;padding:10px;border:1px solid var(--p);color:var(--pb);font-weight:700;text-align:center;text-decoration:none}}\
.zip:active{{background:var(--p);color:#060402;text-shadow:none}}\
ul{{list-style:none;padding:2px 0}}\
li a{{display:flex;justify-content:space-between;align-items:baseline;gap:10px;padding:9px 10px;color:var(--p);text-decoration:none;border-bottom:1px dashed rgba(143,108,28,.4)}}\
li a:active{{background:rgba(255,176,0,.12)}}\
.name{{overflow-wrap:anywhere}}.name:before{{content:\"> \";color:var(--pd)}}\
.size{{flex:0 0 auto;color:var(--pd);text-shadow:none}}\
.more{{padding:4px 10px;color:var(--pd)}}\
footer{{margin:10px 10px 0;padding-top:8px;border-top:1px dashed rgba(143,108,28,.5);color:var(--pd);font-size:11px;line-height:1.8}}footer:before{{content:\"SYS_NOTE: \";color:var(--p)}}\
@keyframes blink{{0%,55%{{opacity:1}}56%,100%{{opacity:0}}}}\
@media(prefers-reduced-motion:reduce){{*{{animation:none!important}}}}\
</style></head><body><div class=\"screen\"><div class=\"bar\"><span>▌CLIP-IT PHONE LINK</span><span>CARRIER:<span class=\"blink\">OK</span></span></div>\
<div class=\"pline dim\">FROM.....: {}</div>\
<div class=\"pline\">PAYLOAD..: {} 个文件 · {}</div>\
<div class=\"rule\"><b>─┤ FILES ├</b><i>──────────────────────────────────────────────────────────</i></div>\
{zip_button}<ul>{rows}</ul>{overflow}\
<footer>仅限同一局域网访问，链接含一次性令牌。传输不加密，请勿在公共 Wi-Fi 使用；下载完成后在电脑端结束会话。</footer></div></body></html>",
        html_escape(device_name),
        entries.len(),
        format_bytes(total_bytes)
    )
}

fn query_value<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    target.split_once('?')?.1.split('&').find_map(|part| {
        part.split_once('=')
            .filter(|(name, _)| *name == key)
            .map(|(_, value)| value)
    })
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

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
}
