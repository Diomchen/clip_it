//! Loopback "transmit console" opened by the file-manager context menu.
//!
//! Shows live-discovered LAN devices for direct sends and a QR code that lets
//! a phone on the same network download the picked files without installing
//! anything (see the `phone` module for the LAN-facing share server).

use std::{
    collections::HashMap,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time,
};
use uuid::Uuid;

use crate::{
    config::Identity,
    discovery::{Discovery, Peer},
    phone::{self, PhoneShare},
    transfer::send_paths,
};

const ONLINE_WINDOW: Duration = Duration::from_secs(4);
const VISIBLE_WINDOW: Duration = Duration::from_secs(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

struct SeenPeer {
    peer: Peer,
    last_seen: Instant,
}

struct PickerContext {
    token: String,
    page: String,
    paths: Vec<PathBuf>,
    identity: Identity,
    peers: Mutex<HashMap<Uuid, SeenPeer>>,
    phone: Option<PhoneShare>,
    phone_error: Option<String>,
    payload_files: usize,
    payload_bytes: u64,
    activity: Mutex<Instant>,
    sending: AtomicBool,
    shutdown: Notify,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StateView {
    payload: PayloadView,
    peers: Vec<PeerView>,
    phone: Option<PhoneView>,
    phone_error: Option<String>,
    sending: bool,
}

#[derive(Serialize)]
struct PayloadView {
    files: usize,
    bytes: u64,
}

#[derive(Serialize)]
struct PeerView {
    id: Uuid,
    name: String,
    emoji: String,
    addr: String,
    online: bool,
}

#[derive(Serialize)]
struct PhoneView {
    downloads: u64,
    zip: bool,
}

#[derive(Serialize)]
struct ApiMessage {
    ok: bool,
    message: String,
}

pub async fn run(paths: Vec<PathBuf>, identity: Identity) -> Result<()> {
    let entries = phone::collect_entries(&paths)?;
    let payload_files = entries.len();
    let payload_bytes = entries.iter().map(|entry| entry.size).sum();
    let payload_names = entries
        .iter()
        .take(4)
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    let (phone, phone_error) = match PhoneShare::start(entries, &identity.name).await {
        Ok(share) => (Some(share), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("http://{}/?token={token}", listener.local_addr()?);
    let own_id = identity.id;
    let context = Arc::new(PickerContext {
        page: picker_page(
            &token,
            payload_files,
            payload_bytes,
            &payload_names,
            phone.as_ref(),
            phone_error.as_deref(),
        ),
        token,
        paths,
        identity,
        peers: Mutex::new(HashMap::new()),
        phone,
        phone_error,
        payload_files,
        payload_bytes,
        activity: Mutex::new(Instant::now()),
        sending: AtomicBool::new(false),
        shutdown: Notify::new(),
    });
    start_discovery(own_id, Arc::clone(&context));
    println!("ClipIt 发送控制台：{url}");
    open_browser(&url)?;

    loop {
        tokio::select! {
            _ = context.shutdown.notified() => return Ok(()),
            accepted = time::timeout(Duration::from_secs(30), listener.accept()) => match accepted {
                Ok(Ok((stream, _))) => {
                    touch(&context.activity);
                    let context = Arc::clone(&context);
                    tokio::spawn(async move {
                        if let Err(error) = handle_connection(stream, &context).await {
                            eprintln!("发送控制台请求失败: {error:#}");
                        }
                    });
                }
                Ok(Err(error)) => return Err(error).context("发送控制台监听失败"),
                Err(_) => {
                    if idle_for(&context) > IDLE_TIMEOUT && !context.sending.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                }
            },
        }
    }
}

fn touch(activity: &Mutex<Instant>) {
    if let Ok(mut guard) = activity.lock() {
        *guard = Instant::now();
    }
}

fn idle_for(context: &PickerContext) -> Duration {
    let mut last = *context
        .activity
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(phone) = &context.phone {
        last = last.max(phone.last_activity());
    }
    last.elapsed()
}

fn start_discovery(own_id: Uuid, context: Arc<PickerContext>) {
    tokio::spawn(async move {
        loop {
            match Discovery::listen(Duration::from_millis(1_250)).await {
                Ok(peers) => {
                    let now = Instant::now();
                    if let Ok(mut state) = context.peers.lock() {
                        for peer in peers.into_iter().filter(|peer| peer.id != own_id) {
                            state.insert(
                                peer.id,
                                SeenPeer {
                                    peer,
                                    last_seen: now,
                                },
                            );
                        }
                        state.retain(|_, seen| now.duration_since(seen.last_seen) < VISIBLE_WINDOW);
                    }
                }
                Err(error) => eprintln!("发送控制台发现局域网设备失败: {error:#}"),
            }
            time::sleep(Duration::from_millis(100)).await;
        }
    });
}

async fn handle_connection(mut stream: TcpStream, context: &PickerContext) -> Result<()> {
    let request = read_request(&mut stream).await?;
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    if query_value(target, "token") != Some(context.token.as_str()) {
        return respond_text(&mut stream, 403, "text/plain; charset=utf-8", "Forbidden").await;
    }

    if target.starts_with("/api/state?") {
        return respond_json(&mut stream, 200, &state_view(context)).await;
    }
    if target.starts_with("/api/send?") {
        return match send_to_device(target, context).await {
            Ok(message) => respond_json(&mut stream, 200, &message).await,
            Err(error) => {
                respond_json(
                    &mut stream,
                    409,
                    &ApiMessage {
                        ok: false,
                        message: format!("{error:#}"),
                    },
                )
                .await
            }
        };
    }
    if target.starts_with("/api/close?") {
        respond_json(
            &mut stream,
            200,
            &ApiMessage {
                ok: true,
                message: "会话已结束".into(),
            },
        )
        .await?;
        context.shutdown.notify_one();
        return Ok(());
    }
    respond_text(&mut stream, 200, "text/html; charset=utf-8", &context.page).await
}

fn state_view(context: &PickerContext) -> StateView {
    let now = Instant::now();
    let mut peers = context
        .peers
        .lock()
        .map(|state| {
            state
                .values()
                .map(|seen| PeerView {
                    id: seen.peer.id,
                    name: seen.peer.name.clone(),
                    emoji: seen.peer.emoji.clone(),
                    addr: seen.peer.addr.to_string(),
                    online: now.duration_since(seen.last_seen) < ONLINE_WINDOW,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    peers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.cmp(&b.name)));
    StateView {
        payload: PayloadView {
            files: context.payload_files,
            bytes: context.payload_bytes,
        },
        peers,
        phone: context.phone.as_ref().map(|share| PhoneView {
            downloads: share.downloads(),
            zip: share.zip_available,
        }),
        phone_error: context.phone_error.clone(),
        sending: context.sending.load(Ordering::Relaxed),
    }
}

async fn send_to_device(target: &str, context: &PickerContext) -> Result<ApiMessage> {
    let id: Uuid = query_value(target, "id")
        .context("缺少设备 ID")?
        .parse()
        .context("设备 ID 无效")?;
    let peer = {
        let state = context
            .peers
            .lock()
            .map_err(|_| anyhow::anyhow!("设备状态锁已损坏"))?;
        let seen = state.get(&id).context("设备已离线")?;
        if seen.last_seen.elapsed() >= ONLINE_WINDOW {
            bail!("设备已离线");
        }
        seen.peer.clone()
    };
    if context.sending.swap(true, Ordering::SeqCst) {
        bail!("已有传输正在进行，请稍候");
    }
    let result = send_paths(peer.addr, &context.paths, &context.identity).await;
    context.sending.store(false, Ordering::SeqCst);
    let receipt = result.with_context(|| format!("发送到 {} 失败", peer.name))?;
    Ok(ApiMessage {
        ok: true,
        message: format!(
            "已发送 {} 个文件（{}）到 {}",
            receipt.files,
            phone::format_bytes(receipt.bytes),
            peer.name
        ),
    })
}

fn picker_page(
    token: &str,
    files: usize,
    bytes: u64,
    names: &[String],
    phone: Option<&PhoneShare>,
    phone_error: Option<&str>,
) -> String {
    let summary = format!("{files} FILES · {}", phone::format_bytes(bytes));
    let mut names_line = names
        .iter()
        .map(|name| html_escape(name))
        .collect::<Vec<_>>()
        .join(" · ");
    if names.len() < files {
        names_line.push_str(" · …");
    }
    let phone_panel = match (phone, phone_error) {
        (Some(share), _) => {
            let zip_note = if share.zip_available {
                "，或一键打包下载"
            } else {
                ""
            };
            format!(
                "<div class=\"phone\"><div class=\"qr-wrap\"><div class=\"qr\">{}</div><div class=\"qr-cap\">[ SCAN WITH PHONE ]</div></div><div class=\"pinfo\"><p class=\"url\">{}</p><p class=\"phint\">&gt; 手机与本机连接同一 Wi-Fi，扫码逐个下载{zip_note}。\n&gt; 链接含一次性令牌，会话结束后立即失效。</p></div></div>",
                share.qr_svg,
                html_escape(&share.url)
            )
        }
        (None, error) => format!(
            "<div class=\"qr-err\">PHONE_LINK OFFLINE<br><span>{}</span></div>",
            html_escape(error.unwrap_or("未知错误"))
        ),
    };
    PICKER_PAGE
        .replace("__TOKEN__", token)
        .replace("__PAYLOAD_SUMMARY__", &summary)
        .replace("__PAYLOAD_NAMES__", &names_line)
        .replace("__PHONE_PANEL__", &phone_panel)
}

async fn read_request(stream: &mut TcpStream) -> Result<String> {
    let mut data = vec![0_u8; 8192];
    let length = stream.read(&mut data).await?;
    Ok(String::from_utf8_lossy(&data[..length]).into_owned())
}

async fn respond_json<T: Serialize>(stream: &mut TcpStream, status: u16, value: &T) -> Result<()> {
    let body = serde_json::to_string(value)?;
    respond_text(stream, status, "application/json; charset=utf-8", &body).await
}

async fn respond_text(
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
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; connect-src 'self'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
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

#[cfg(target_os = "windows")]
fn open_browser(url: &str) -> Result<()> {
    Command::new("rundll32")
        .arg("url.dll,FileProtocolHandler")
        .arg(url)
        .spawn()
        .context("打开默认浏览器失败")?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn open_browser(url: &str) -> Result<()> {
    Command::new("open")
        .arg(url)
        .spawn()
        .context("打开默认浏览器失败")?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn open_browser(url: &str) -> Result<()> {
    Command::new("xdg-open")
        .arg(url)
        .spawn()
        .context("打开默认浏览器失败")?;
    Ok(())
}

const PICKER_PAGE: &str = include_str!("picker_page.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_page_fills_every_placeholder() {
        let page = picker_page(
            "token123",
            3,
            1_500_000,
            &["a.txt".into(), "b/c.bin".into()],
            None,
            Some("未找到局域网网卡地址"),
        );
        assert!(page.contains("token123"));
        assert!(page.contains("3 FILES"));
        assert!(page.contains("PHONE_LINK OFFLINE"));
        assert!(page.contains("id=\"grid\""));
        assert!(page.contains("/api/state"));
        assert!(page.contains("/api/send"));
        assert!(page.contains("/api/close"));
        assert!(!page.contains("__TOKEN__"));
        assert!(!page.contains("__PAYLOAD_SUMMARY__"));
        assert!(!page.contains("__PAYLOAD_NAMES__"));
        assert!(!page.contains("__PHONE_PANEL__"));
    }
}
