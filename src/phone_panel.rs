//! Loopback control panel for the standalone "phone transfer" share opened from
//! the tray. The LAN-facing server lives in `phone`; this page only binds
//! 127.0.0.1 and shows the QR code, upload progress and an end-share button.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    time,
};
use uuid::Uuid;

use crate::{
    config::AppConfig,
    panel::{
        BRAND, STYLE, html_escape, open_browser, query_value, read_request, respond_action,
        respond_json, respond_text,
    },
    phone::{self, PhoneShare},
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

struct PhonePanelContext {
    token: String,
    page: String,
    share: PhoneShare,
    activity: Mutex<Instant>,
    closing: AtomicBool,
    shutdown: Notify,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PhonePanelState {
    ok: bool,
    downloads: u64,
    uploads: u64,
    uploaded_bytes: u64,
    uploading: u64,
    latest: Vec<String>,
}

pub async fn run(paths: Vec<PathBuf>, config: AppConfig) -> Result<()> {
    let entries = if paths.is_empty() {
        Vec::new()
    } else {
        phone::collect_entries(&paths)?
    };
    let upload_dir = phone::upload_dir(&config.download_dir);
    let share =
        PhoneShare::start(entries, &config.identity.name, config.download_dir.clone()).await?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("http://{}/?token={token}", listener.local_addr()?);
    let page = panel_page(&token, &share, &upload_dir);
    let context = Arc::new(PhonePanelContext {
        token,
        page,
        share,
        activity: Mutex::new(Instant::now()),
        closing: AtomicBool::new(false),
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
                            eprintln!("手机互传面板请求失败: {error:#}");
                        }
                    });
                }
                Ok(Err(error)) => return Err(error).context("手机互传面板监听失败"),
                Err(_) => {
                    if idle_for(&context) > IDLE_TIMEOUT && context.share.active_uploads() == 0 {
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

fn idle_for(context: &PhonePanelContext) -> Duration {
    let local = *context
        .activity
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    local.max(context.share.last_activity()).elapsed()
}

async fn handle_connection(mut stream: TcpStream, context: &PhonePanelContext) -> Result<()> {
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
        ("POST", "/api/close") => {
            if context.closing.swap(true, Ordering::SeqCst) {
                return respond_action(&mut stream, Err(anyhow::anyhow!("分享已结束"))).await;
            }
            let response = respond_action(
                &mut stream,
                Ok("分享已结束，上传链接已失效。可以关闭本页。".into()),
            )
            .await;
            context.shutdown.notify_one();
            response
        }
        _ => respond_text(&mut stream, 404, "text/plain", "Not Found").await,
    }
}

fn state_view(context: &PhonePanelContext) -> PhonePanelState {
    PhonePanelState {
        ok: true,
        downloads: context.share.downloads(),
        uploads: context.share.uploads(),
        uploaded_bytes: context.share.uploaded_bytes(),
        uploading: context.share.active_uploads(),
        latest: context.share.recent_uploads(5),
    }
}

fn panel_page(token: &str, share: &PhoneShare, upload_dir: &std::path::Path) -> String {
    PHONE_PANEL_PAGE
        .replace("__STYLE__", STYLE)
        .replace("__BRAND__", BRAND)
        .replace("__QR__", &share.qr_svg)
        .replace("__URL__", &html_escape(&share.url))
        .replace(
            "__UPLOAD_DIR__",
            &html_escape(&upload_dir.to_string_lossy()),
        )
        .replace("__TOKEN__", token)
}

const PHONE_PANEL_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>手机互传 · ClipIt</title><style>__STYLE__
.qr { width:min(230px,76vw); margin:20px auto; color:#111 }
.qr svg { display:block; width:100%; height:auto }
.actions { display:flex; flex-wrap:wrap; gap:10px; margin-top:20px }
.danger { color:var(--red) }
p#stats { margin-top:16px }
</style></head>
<body><main class="compact">__BRAND__
<section>
  <h1>手机互传</h1>
  <p>用同一局域网的手机扫码，在浏览器里把手机文件上传到这台电脑。</p>
  <div class="qr">__QR__</div>
  <button type="button" id="copy">复制手机链接</button>
  <details><summary>查看链接</summary><code id="url">__URL__</code></details>
  <p id="stats" role="status">正在等待手机连接…</p>
  <p id="latest"></p>
  <div class="actions"><button type="button" class="danger" id="close">结束分享</button></div>
</section>
<footer>局域网内拿到链接的人都能上传文件。上传的文件保存在 <code>__UPLOAD_DIR__</code>。用完请结束分享；本页 10 分钟无活动会自动关闭。</footer>
</main>
<script>
const token = '__TOKEN__';
const stats = document.getElementById('stats');
const latest = document.getElementById('latest');
let finished = false;
function formatBytes(bytes) {
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  let value = Number(bytes) || 0, unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return unit === 0 ? `${value} B` : `${value.toFixed(1)} ${units[unit]}`;
}
async function api(path, method = 'GET') {
  const response = await fetch(`${path}?token=${token}`, {method, cache: 'no-store'});
  const data = await response.json();
  if (!response.ok || data.ok === false) throw Error(data.message || '请求失败');
  return data;
}
async function refresh() {
  if (finished) return;
  try {
    const data = await api('/api/state');
    const uploading = data.uploading ? ` · 正在上传 ${data.uploading} 个` : '';
    stats.textContent = `已从手机接收 ${data.uploads} 个文件（${formatBytes(data.uploadedBytes)}）${uploading} · 已下载 ${data.downloads} 次`;
    latest.textContent = data.latest.length ? `最近：${data.latest.join('、')}` : '';
    stats.className = '';
  } catch (error) {
    stats.textContent = error.message;
    stats.className = 'error';
  }
}
document.getElementById('copy').onclick = async () => {
  const button = document.getElementById('copy');
  try {
    await navigator.clipboard.writeText(document.getElementById('url').textContent);
    button.textContent = '链接已复制';
  } catch {
    document.querySelector('details').open = true;
    button.textContent = '请手动复制下方链接';
  }
};
document.getElementById('close').onclick = async () => {
  try {
    const result = await api('/api/close', 'POST');
    finished = true;
    clearInterval(timer);
    const main = document.querySelector('main');
    const section = document.createElement('section');
    section.setAttribute('role', 'status');
    section.textContent = result.message;
    main.replaceChildren(document.querySelector('.brand'), section);
    document.querySelectorAll('footer, .actions').forEach(node => node.remove());
  } catch (error) {
    stats.textContent = error.message;
    stats.className = 'error';
  }
};
refresh();
const timer = setInterval(refresh, 1500);
</script>
</body></html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_template_defines_every_placeholder() {
        for placeholder in [
            "__STYLE__",
            "__BRAND__",
            "__QR__",
            "__URL__",
            "__UPLOAD_DIR__",
            "__TOKEN__",
        ] {
            assert!(PHONE_PANEL_PAGE.contains(placeholder));
        }
        assert!(PHONE_PANEL_PAGE.contains("id=\"close\""));
        assert!(PHONE_PANEL_PAGE.contains("/api/state"));
    }
}
