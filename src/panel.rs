//! Small shared pieces for the embedded, dependency-free browser panels.
use std::{process::Command, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time,
};

pub const STYLE: &str = include_str!("panel.css");
pub const BRAND: &str = r#"<header><span class="brand"><svg aria-hidden="true" viewBox="0 0 32 32"><path d="m8 9 7 7-7 7M19 22h6"/></svg>ClipIt</span><span>局域网文件传输</span></header>"#;

pub fn open_browser(url: &str) -> Result<()> {
    if std::env::var_os("CLIP_IT_NO_BROWSER").is_some() {
        println!("{url}");
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    let mut command = Command::new("rundll32");
    #[cfg(target_os = "windows")]
    command.arg("url.dll,FileProtocolHandler");
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    command.arg(url).spawn().context("打开默认浏览器失败")?;
    Ok(())
}

pub fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

pub fn query_value<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    target.split_once('?')?.1.split('&').find_map(|part| {
        part.split_once('=')
            .filter(|(name, _)| *name == key)
            .map(|(_, value)| value)
    })
}

// A TCP read is not a complete HTTP request. Wait for the header terminator,
// but never let speculative browser connections stall a panel indefinitely.
pub async fn read_request(stream: &mut TcpStream) -> Result<String> {
    time::timeout(Duration::from_secs(3), async {
        let mut data = [0u8; 16 * 1024];
        let mut end = 0;
        loop {
            let n = stream.read(&mut data[end..]).await?;
            if n == 0 {
                bail!("请求头不完整或过大");
            }
            let start = end.saturating_sub(3);
            end += n;
            if data[start..end].windows(4).any(|s| s == b"\r\n\r\n") {
                let line = data[..end]
                    .split(|b| *b == b'\r')
                    .next()
                    .unwrap_or_default();
                return Ok(std::str::from_utf8(line)?.to_owned());
            }
        }
    })
    .await
    .context("等待请求超时")?
}

pub async fn respond_json<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    value: &T,
) -> Result<()> {
    respond_text(
        stream,
        status,
        "application/json; charset=utf-8",
        &serde_json::to_string(value)?,
    )
    .await
}

pub async fn respond_text(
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
        409 => "Conflict",
        _ => "Internal Server Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'self'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

pub async fn respond_action(stream: &mut TcpStream, result: Result<String>) -> Result<()> {
    let (status, message) = match result {
        Ok(message) => (200, message),
        Err(error) => (409, format!("{error:#}")),
    };
    respond_json(
        stream,
        status,
        &serde_json::json!({ "ok": status == 200, "message": message }),
    )
    .await
}

pub fn layout(template: &str, token: &str) -> String {
    template
        .replace("__STYLE__", STYLE)
        .replace("__BRAND__", BRAND)
        .replace("__DEVICES__", include_str!("devices.html"))
        .replace("__SCRIPT__", include_str!("panel.js"))
        .replace("__TOKEN__", token)
}
