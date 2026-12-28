use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    time,
};
use uuid::Uuid;

use crate::{
    config::{AppConfig, PairedDevice, ReceivePolicy, Settings, SyncFeedbackMode},
    discovery::Nearby,
    panel::{
        LocalView, html_escape, layout, open_browser, query_value, read_request, respond_action,
        respond_json, respond_text,
    },
    protocol::Platform,
    transfer::{local_ready, set_peer_connection},
};

#[derive(Serialize)]
struct DevicesView {
    #[serde(flatten)]
    local: LocalView,
    ready: bool,
    devices: Vec<DeviceView>,
}

#[derive(Serialize)]
struct DeviceView {
    id: Uuid,
    name: String,
    emoji: String,
    platform: Platform,
    addr: String,
    online: bool,
    paired: bool,
    connected: bool,
    sync: bool,
}

struct SettingsPanel {
    config: AppConfig,
    nearby: Nearby,
    token: String,
    saved: Notify,
}

pub async fn run(config: AppConfig) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let token = Uuid::new_v4().simple().to_string();
    let url = format!("http://{}/?token={token}", listener.local_addr()?);
    let panel = Arc::new(SettingsPanel {
        nearby: Nearby::start(&config),
        config,
        token,
        saved: Notify::new(),
    });
    open_browser(&url)?;
    loop {
        tokio::select! {
            _ = panel.saved.notified() => return Ok(()),
            incoming = time::timeout(Duration::from_secs(600), listener.accept()) => {
                let (stream,_) = incoming.context("设置页等待超时")??;
                let panel = Arc::clone(&panel);
                tokio::spawn(async move {
                    if let Err(error) = panel.handle(stream).await {
                        eprintln!("设置请求失败: {error:#}");
                    }
                });
            }
        }
    }
}

impl SettingsPanel {
    async fn handle(&self, mut stream: TcpStream) -> Result<()> {
        let request = read_request(&mut stream).await?;
        let mut parts = request.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default();
        if query_value(target, "token") != Some(self.token.as_str()) {
            return respond_text(&mut stream, 403, "text/plain", "Forbidden").await;
        }
        let config = &self.config;
        let path = target.split('?').next().unwrap_or_default();
        let result = match (method, path) {
            ("GET", "/") => {
                return respond_text(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    &settings_page(&config.settings, &self.token),
                )
                .await;
            }
            ("GET", "/api/devices") => {
                let snapshot = DevicesView {
                    local: LocalView::from(&config.identity),
                    ready: local_ready(&config.identity, None).await,
                    devices: self.devices()?,
                };
                return respond_json(&mut stream, 200, &snapshot).await;
            }
            ("POST", "/api/locate") => {
                return crate::panel::locate(&mut stream, &self.nearby, target).await;
            }
            ("POST", "/api/connect") => self.change_link(target, true).await,
            ("POST", "/api/disconnect") => self.change_link(target, false).await,
            ("POST", "/save") => {
                let result = parse_settings(target).and_then(|settings| {
                    if settings.transfer_port != config.settings.transfer_port {
                        std::net::TcpListener::bind((
                            config.listen_addr().ip(),
                            settings.transfer_port,
                        ))
                        .context("无法使用此传输端口，请换一个端口")?;
                    }
                    config.save_settings(&settings)?;
                    Ok(
                        "设置已保存。托盘会自动应用更改；如果单独运行了 serve，请手动重启它。"
                            .to_owned(),
                    )
                });
                let saved = result.is_ok();
                let response = respond_action(&mut stream, result).await;
                if saved {
                    self.saved.notify_one();
                }
                return response;
            }
            _ => return respond_text(&mut stream, 404, "text/plain", "Not Found").await,
        };
        respond_action(&mut stream, result).await
    }

    fn devices(&self) -> Result<Vec<DeviceView>> {
        let mut paired = self.config.paired_devices.list()?;
        let mut devices = Vec::new();
        for (peer, online) in self.nearby.devices() {
            let before = paired.len();
            paired.retain(|d| d.id != peer.id);
            let linked = before > paired.len();
            devices.push(DeviceView {
                id: peer.id,
                name: peer.name,
                emoji: peer.emoji,
                platform: peer.platform,
                addr: peer.addr.to_string(),
                online,
                paired: linked,
                connected: online && linked && peer.paired,
                sync: peer.clipboard_sync,
            });
        }
        devices.extend(paired.into_iter().map(|device| DeviceView {
            id: device.id,
            name: device.name,
            emoji: device.emoji,
            platform: Platform::Other,
            addr: device.addr.map(|a| a.to_string()).unwrap_or_default(),
            online: false,
            paired: true,
            connected: false,
            sync: false,
        }));
        devices.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.cmp(&b.name)));
        Ok(devices)
    }

    async fn change_link(&self, target: &str, connect: bool) -> Result<String> {
        let id = query_value(target, "id")
            .context("缺少设备 ID")?
            .parse()
            .context("设备 ID 无效")?;
        let config = &self.config;
        if connect {
            let peer = self.nearby.online(id).await?;
            if peer.legacy {
                bail!("请先更新对方的 ClipIt，旧版设备仅支持手动发送");
            }
            set_peer_connection(peer.addr, &config.identity, true).await?;
            let mut device = PairedDevice::new(peer.id, peer.name.clone(), peer.emoji);
            device.addr = Some(peer.addr);
            config.paired_devices.add(device)?;
            self.nearby.confirm_link(id);
            Ok(format!("已与 {} 配对", peer.name))
        } else {
            config.paired_devices.remove(id)?;
            if let Ok(peer) = self.nearby.online(id).await
                && set_peer_connection(peer.addr, &config.identity, false)
                    .await
                    .is_ok()
            {
                return Ok(format!("已与 {} 断开", peer.name));
            }
            Ok("已移除本机配对，对方暂不可达。".to_owned())
        }
    }
}

fn parse_settings(target: &str) -> Result<Settings> {
    let device_name = query_value_decoded(target, "name")?.trim().to_owned();
    let device_emoji = query_value_decoded(target, "emoji")?.trim().to_owned();
    let port = query_value(target, "port")
        .context("缺少传输端口")?
        .parse::<u16>()
        .context("端口必须是 1-65535 的整数")?;
    let receive_policy = match query_value(target, "policy") {
        Some("confirm") => ReceivePolicy::Confirm,
        Some("trusted-only") => ReceivePolicy::TrustedOnly,
        Some("accept-all") => ReceivePolicy::AcceptAll,
        _ => bail!("接收策略无效"),
    };
    let sync_feedback = match query_value(target, "feedback") {
        None | Some("subtle") => SyncFeedbackMode::Subtle,
        Some("notify") => SyncFeedbackMode::Notify,
        Some("off") => SyncFeedbackMode::Off,
        _ => bail!("同步反馈模式无效"),
    };
    Ok(Settings {
        device_name,
        device_emoji,
        transfer_port: port,
        receive_policy,
        clipboard_sync: query_value(target, "clipboard") == Some("on"),
        sync_feedback,
    })
}

fn settings_page(settings: &Settings, token: &str) -> String {
    layout(SETTINGS_PAGE, token)
        .replace("__DEVICE_NAME__", &html_escape(&settings.device_name))
        .replace("__DEVICE_EMOJI__", &html_escape(&settings.device_emoji))
        .replace("__PORT__", &settings.transfer_port.to_string())
        .replace(
            "__CONFIRM_SELECTED__",
            selected(settings.receive_policy == ReceivePolicy::Confirm),
        )
        .replace(
            "__TRUSTED_SELECTED__",
            selected(settings.receive_policy == ReceivePolicy::TrustedOnly),
        )
        .replace(
            "__ALL_SELECTED__",
            selected(settings.receive_policy == ReceivePolicy::AcceptAll),
        )
        .replace(
            "__FEEDBACK_SUBTLE_SELECTED__",
            selected(settings.sync_feedback == SyncFeedbackMode::Subtle),
        )
        .replace(
            "__FEEDBACK_NOTIFY_SELECTED__",
            selected(settings.sync_feedback == SyncFeedbackMode::Notify),
        )
        .replace(
            "__FEEDBACK_OFF_SELECTED__",
            selected(settings.sync_feedback == SyncFeedbackMode::Off),
        )
        .replace(
            "__CLIPBOARD_CHECKED__",
            if settings.clipboard_sync {
                " checked"
            } else {
                ""
            },
        )
}

fn selected(value: bool) -> &'static str {
    if value { " selected" } else { "" }
}

fn query_value_decoded(target: &str, key: &str) -> Result<String> {
    let encoded = query_value(target, key).with_context(|| format!("缺少参数 {key}"))?;
    let input = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        match input[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < input.len() => {
                let high = hex_value(input[index + 1]).context("URL 编码无效")?;
                let low = hex_value(input[index + 2]).context("URL 编码无效")?;
                decoded.push((high << 4) | low);
                index += 2;
            }
            b'%' => bail!("URL 编码无效"),
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8(decoded).context("设置必须使用 UTF-8 编码")
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const SETTINGS_PAGE: &str = include_str!("settings_page.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_settings_query() {
        let settings = parse_settings(
            "/save?token=x&name=%E5%AE%A2%E5%8E%85+Mac&emoji=%F0%9F%8D%8E&port=43123&policy=trusted-only&clipboard=on",
        )
        .unwrap();
        assert_eq!(settings.device_name, "客厅 Mac");
        assert_eq!(settings.device_emoji, "🍎");
        assert_eq!(settings.transfer_port, 43_123);
        assert_eq!(settings.receive_policy, ReceivePolicy::TrustedOnly);
        assert!(settings.clipboard_sync);
        assert_eq!(settings.sync_feedback, SyncFeedbackMode::Subtle);

        let notify = parse_settings(
            "/save?token=x&name=Mac&emoji=%F0%9F%8D%8E&port=42490&policy=confirm&feedback=notify",
        )
        .unwrap();
        assert_eq!(notify.sync_feedback, SyncFeedbackMode::Notify);

        let off = parse_settings(
            "/save?token=x&name=Mac&emoji=%F0%9F%8D%8E&port=42490&policy=confirm&feedback=off",
        )
        .unwrap();
        assert_eq!(off.sync_feedback, SyncFeedbackMode::Off);

        assert!(
            parse_settings(
                "/save?token=x&name=Mac&emoji=%F0%9F%8D%8E&port=42490&policy=confirm&feedback=loud"
            )
            .is_err()
        );
    }

    #[test]
    fn settings_page_renders_current_settings_and_escapes_device_names() {
        let settings = Settings {
            device_name: "<A&B>".into(),
            clipboard_sync: false,
            sync_feedback: SyncFeedbackMode::Notify,
            ..Settings::default()
        };
        let page = settings_page(&settings, "token123");
        assert!(page.contains("&lt;A&amp;B&gt;"));
        assert!(page.contains("token123"));
        assert!(page.contains("value=\"confirm\" selected"));
        assert!(page.contains("value=\"notify\" selected"));
        assert!(page.contains("id=\"plot\""));
        assert!(page.contains("id=\"showSettings\""));
        assert!(!page.contains("__HEADER__"));
        assert!(!page.contains("__DEVICE_"));
        assert!(!page.contains("__TOKEN__"));
        assert!(!page.contains("__CLIPBOARD_"));
        assert!(!page.contains("__FEEDBACK_"));
    }
}
