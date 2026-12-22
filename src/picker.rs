//! Loopback "transmit console" opened by the file-manager context menu.
//!
//! Shows live-discovered LAN devices for direct sends and a QR code that lets
//! a phone on the same network download the picked files without installing
//! anything (see the `phone` module for the LAN-facing share server).

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    time,
};
use uuid::Uuid;

use crate::{
    config::{AppConfig, Identity},
    discovery::Nearby,
    panel::{
        LocalView, html_escape, layout, open_browser, query_value, read_request, respond_action,
        respond_json, respond_text,
    },
    phone::{self, PhoneShare},
    protocol::Platform,
    transfer::send_paths,
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

struct PickerContext {
    token: String,
    page: String,
    paths: Vec<PathBuf>,
    identity: Identity,
    peers: Nearby,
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
    #[serde(flatten)]
    local: LocalView,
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
    platform: Platform,
    addr: String,
    online: bool,
}

#[derive(Serialize)]
struct PhoneView {
    downloads: u64,
    uploads: u64,
    zip: bool,
}

pub async fn run(paths: Vec<PathBuf>, config: AppConfig) -> Result<()> {
    let peers = Nearby::start(&config);
    let download_dir = config.download_dir.clone();
    let identity = config.identity;
    let entries = phone::collect_entries(&paths)?;
    let payload_files = entries.len();
    let payload_bytes = entries.iter().map(|entry| entry.size).sum();
    let payload_names = entries
        .iter()
        .take(4)
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    let (phone, phone_error) = match PhoneShare::start(entries, &identity.name, download_dir).await
    {
        Ok(share) => (Some(share), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("http://{}/?token={token}", listener.local_addr()?);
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
        peers,
        phone,
        phone_error,
        payload_files,
        payload_bytes,
        activity: Mutex::new(Instant::now()),
        sending: AtomicBool::new(false),
        shutdown: Notify::new(),
    });
    open_browser(&url)?;

    loop {
        tokio::select! {
            _ = context.shutdown.notified() => return Ok(()),
            accepted = time::timeout(Duration::from_secs(30), listener.accept()) => match accepted {
                Ok(Ok((stream, _))) => {
                    let context = Arc::clone(&context);
                    tokio::spawn(async move {
                        if let Err(error) = handle_connection(stream, &context).await {
                            eprintln!("发送控制台请求失败: {error:#}");
                        }
                    });
                }
                Ok(Err(error)) => return Err(error).context("发送控制台监听失败"),
                Err(_) => {
                    let phone_busy = context
                        .phone
                        .as_ref()
                        .is_some_and(|share| share.active_uploads() > 0);
                    if idle_for(&context) > IDLE_TIMEOUT
                        && !context.sending.load(Ordering::Relaxed)
                        && !phone_busy
                    {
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

async fn handle_connection(mut stream: TcpStream, context: &PickerContext) -> Result<()> {
    let request = read_request(&mut stream).await?;
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if query_value(target, "token") != Some(context.token.as_str()) {
        return respond_text(&mut stream, 403, "text/plain; charset=utf-8", "Forbidden").await;
    }

    touch(&context.activity);
    match (method, target.split('?').next().unwrap_or_default()) {
        ("GET", "/") => {
            respond_text(&mut stream, 200, "text/html; charset=utf-8", &context.page).await
        }
        ("GET", "/api/state") => respond_json(&mut stream, 200, &state_view(context)).await,
        ("POST", "/api/locate") => crate::panel::locate(&mut stream, &context.peers, target).await,
        ("POST", "/api/send") => {
            respond_action(&mut stream, send_to_device(target, context).await).await
        }
        ("POST", "/api/close") => {
            if context.sending.swap(true, Ordering::SeqCst) {
                return respond_action(
                    &mut stream,
                    Err(anyhow::anyhow!("正在发送文件，请稍后结束")),
                )
                .await;
            }
            let response = respond_action(&mut stream, Ok("会话已结束".into())).await;
            context.shutdown.notify_one();
            response
        }
        _ => respond_text(&mut stream, 404, "text/plain", "Not Found").await,
    }
}

fn state_view(context: &PickerContext) -> StateView {
    let mut peers: Vec<_> = context
        .peers
        .devices()
        .into_iter()
        .map(|(peer, online)| PeerView {
            id: peer.id,
            name: peer.name,
            emoji: peer.emoji,
            platform: peer.platform,
            addr: peer.addr.to_string(),
            online,
        })
        .collect();
    peers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.cmp(&b.name)));
    StateView {
        local: LocalView::from(&context.identity),
        payload: PayloadView {
            files: context.payload_files,
            bytes: context.payload_bytes,
        },
        peers,
        phone: context.phone.as_ref().map(|share| PhoneView {
            downloads: share.downloads(),
            uploads: share.uploads(),
            zip: share.zip_available,
        }),
        phone_error: context.phone_error.clone(),
        sending: context.sending.load(Ordering::Relaxed),
    }
}

async fn send_to_device(target: &str, context: &PickerContext) -> Result<String> {
    let id: Uuid = query_value(target, "id")
        .context("缺少设备 ID")?
        .parse()
        .context("设备 ID 无效")?;
    let peer = context.peers.online(id).await?;
    if context.sending.swap(true, Ordering::SeqCst) {
        bail!("已有传输正在进行，请稍候");
    }
    let result = send_paths(peer.addr, &context.paths, &context.identity).await;
    context.sending.store(false, Ordering::SeqCst);
    let receipt = result.with_context(|| format!("发送到 {} 失败", peer.name))?;
    Ok(format!(
        "已发送 {} 个文件（{}）到 {}",
        receipt.files,
        phone::format_bytes(receipt.bytes),
        peer.name
    ))
}

fn picker_page(
    token: &str,
    files: usize,
    bytes: u64,
    names: &[String],
    phone: Option<&PhoneShare>,
    phone_error: Option<&str>,
) -> String {
    let summary = format!("{files} 个文件 · {}", phone::format_bytes(bytes));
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
                r#"<div class="qr">{}</div><p>用同一局域网的手机扫码，逐个下载{zip_note}，也可以把手机文件上传到电脑。</p>
                <button type="button" id="copy">复制下载链接</button><details><summary>查看链接</summary><code id="url">{}</code></details>
                <p id="downloads"></p>"#,
                share.qr_svg,
                html_escape(&share.url)
            )
        }
        (None, error) => format!(
            "<p class=\"error\">暂时无法分享给手机：{}</p>",
            html_escape(error.unwrap_or("未知错误"))
        ),
    };
    layout(PICKER_PAGE, token)
        .replace("__PAYLOAD_SUMMARY__", &summary)
        .replace("__PHONE_PANEL__", &phone_panel)
        .replace("__PAYLOAD_NAMES__", &names_line)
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
        assert!(page.contains("3 个文件"));
        assert!(page.contains("暂时无法分享给手机"));
        assert!(page.contains("id=\"devices\""));
        assert!(page.contains("id=\"plot\""));
        assert!(page.contains("drawTopology"));
        assert!(!page.contains("__HEADER__"));
        assert!(page.contains("/api/state"));
        assert!(page.contains("/api/send"));
        assert!(page.contains("/api/close"));
        assert!(!page.contains("__TOKEN__"));
        assert!(!page.contains("__PAYLOAD_SUMMARY__"));
        assert!(!page.contains("__PAYLOAD_NAMES__"));
        assert!(!page.contains("__PHONE_PANEL__"));
    }
}
