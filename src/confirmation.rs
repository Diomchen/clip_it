use std::net::SocketAddr;

use anyhow::{Context, Result};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};
use uuid::Uuid;

use crate::{
    panel::{BRAND, STYLE, html_escape, open_browser, query_value, read_request},
    phone::format_bytes,
    protocol::SenderIdentity,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    AcceptOnce,
    TrustAndAccept,
    Reject,
}

pub struct IncomingSummary<'a> {
    pub sender: &'a SenderIdentity,
    pub peer: SocketAddr,
    pub files: usize,
    pub bytes: u64,
    pub paths: &'a [String],
}

pub async fn prompt(summary: IncomingSummary<'_>) -> Result<Decision> {
    ask(
        |token| confirmation_page(&summary, token),
        "已允许此次传输，文件接收完成前请保持 ClipIt 运行。",
        true,
    )
    .await
}

pub async fn pair(sender: &SenderIdentity, peer: SocketAddr) -> Result<bool> {
    let decision = ask(|token| {
        let content = format!(r#"<h1>允许设备配对？</h1><p>来自 {} · {}</p><code>{}</code>
            <p>开启复制同步时，你复制的文字、图片、文件和文件夹会自动发送给这台设备。只与自己的设备配对。</p>
            <div class="actions">{}{}</div>"#, html_escape(&sender.name),peer.ip(),sender.id,
            decision_form(token,"once","允许配对","primary"),decision_form(token,"reject","拒绝","danger"));
        page("设备配对",&content)
    },"已同意配对。可在设置中断开连接。", false).await?;
    Ok(decision == Decision::AcceptOnce)
}

async fn ask(
    render: impl Fn(&str) -> String,
    accepted: &str,
    allow_trust: bool,
) -> Result<Decision> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("启动接收确认页失败")?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("http://{}/?token={token}", listener.local_addr()?);
    open_browser(&url)?;

    loop {
        let (mut stream, peer) = listener.accept().await?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let Ok(request) = read_request(&mut stream).await else {
            continue;
        };
        let first_line = request.lines().next().unwrap_or_default();
        let mut request_parts = first_line.split_whitespace();
        let method = request_parts.next().unwrap_or_default();
        let target = request_parts.next().unwrap_or("/");

        if query_value(target, "token") != Some(token.as_str()) {
            respond(&mut stream, 403, "Forbidden").await?;
            continue;
        }

        if method == "POST" && target.starts_with("/decision?") {
            let decision = match query_value(target, "choice") {
                Some("once") => Decision::AcceptOnce,
                Some("always") if allow_trust => Decision::TrustAndAccept,
                Some("reject") => Decision::Reject,
                _ => {
                    respond(&mut stream, 400, "Bad request").await?;
                    continue;
                }
            };
            let message = if decision == Decision::Reject {
                "已拒绝请求，可以关闭本页。"
            } else {
                accepted
            };
            respond(&mut stream, 200, &page("接收确认", message)).await?;
            return Ok(decision);
        }

        let _ = respond(&mut stream, 200, &render(&token)).await;
    }
}

fn confirmation_page(summary: &IncomingSummary<'_>, token: &str) -> String {
    let paths = summary
        .paths
        .iter()
        .take(8)
        .map(|path| format!("<li>{}</li>", html_escape(path)))
        .collect::<String>();
    let more = if summary.paths.len() > 8 {
        format!("<li>以及另外 {} 项…</li>", summary.paths.len() - 8)
    } else {
        String::new()
    };
    let content = format!(
        "<h1>是否接收文件？</h1>\
         <dl><dt>设备</dt><dd>{}</dd><dt>设备 ID</dt><dd><code>{}</code></dd>\
         <dt>来源地址</dt><dd>{}</dd><dt>内容</dt><dd>{} 项，{}</dd></dl>\
         <ul>{paths}{more}</ul><div class=\"actions\">\
         {}{}{}\
         </div><p class=\"notice\">设备 ID 未经密码学认证；此确认功能用于避免可信局域网中的误发。</p>",
        html_escape(&summary.sender.name),
        summary.sender.id,
        html_escape(&summary.peer.to_string()),
        summary.files,
        format_bytes(summary.bytes),
        decision_form(token, "once", "仅本次允许", "primary"),
        decision_form(token, "always", "始终允许此设备", "secondary"),
        decision_form(token, "reject", "拒绝", "danger"),
    );
    page("接收确认", &content)
}

fn decision_form(token: &str, choice: &str, label: &str, class: &str) -> String {
    format!(
        "<form method=\"post\" action=\"/decision?token={token}&amp;choice={choice}\"><button class=\"{class}\" type=\"submit\">{label}</button></form>"
    )
}

fn page(title: &str, content: &str) -> String {
    format!(
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title} · ClipIt</title><style>{STYLE}</style><body><main class="compact">{BRAND}<section>{content}</section></main></body></html>"#
    )
}

async fn respond(stream: &mut TcpStream, status: u16, body: &str) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_untrusted_html() {
        assert_eq!(html_escape("<x a='b'>&"), "&lt;x a=&#39;b&#39;&gt;&amp;");
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(format_bytes(12), "12 B");
        assert_eq!(format_bytes(1536), "1.5 KiB");
    }
}
