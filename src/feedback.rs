use std::{
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::SyncFeedbackMode;

pub const TRAY_EVENT_PORT_ENV: &str = "CLIP_IT_TRAY_EVENT_PORT";
pub const TRAY_EVENT_TOKEN_ENV: &str = "CLIP_IT_TRAY_EVENT_TOKEN";

const SYNC_ANIMATION_INTERVAL: Duration = Duration::from_millis(450);
const CAPTURED_DISPLAY_DURATION: Duration = Duration::from_millis(1500);
const SKIPPED_DISPLAY_DURATION: Duration = Duration::from_secs(3);
const SUCCESS_DISPLAY_DURATION: Duration = Duration::from_millis(2500);
const FAILURE_DISPLAY_DURATION: Duration = Duration::from_secs(5);
const STALE_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const NOTIFICATION_COOLDOWN: Duration = Duration::from_millis(1500);
const MAX_DETAIL_CHARS: usize = 96;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncDirection {
    Outgoing,
    Incoming,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SyncItemKind {
    Text,
    Image,
    Files,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SyncEventKind {
    Captured,
    Started,
    Progress,
    Succeeded,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncEvent {
    pub direction: SyncDirection,
    pub item_kind: SyncItemKind,
    pub kind: SyncEventKind,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SignedSyncEvent {
    token: String,
    event: SyncEvent,
}

#[derive(Clone, Default)]
pub struct FeedbackReporter {
    target: Option<Arc<ReporterTarget>>,
}

struct ReporterTarget {
    socket: UdpSocket,
    addr: SocketAddr,
    token: String,
}

impl FeedbackReporter {
    pub fn from_env() -> Self {
        let Some(port) = std::env::var(TRAY_EVENT_PORT_ENV)
            .ok()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port != 0)
        else {
            return Self::default();
        };
        let Some(token) = std::env::var(TRAY_EVENT_TOKEN_ENV)
            .ok()
            .filter(|value| !value.is_empty())
        else {
            return Self::default();
        };
        Self::for_target(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), token)
    }

    pub fn for_target(addr: SocketAddr, token: String) -> Self {
        let Ok(socket) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else {
            return Self::default();
        };
        let _ = socket.set_nonblocking(true);
        Self {
            target: Some(Arc::new(ReporterTarget {
                socket,
                addr,
                token,
            })),
        }
    }

    pub fn emit(&self, event: SyncEvent) {
        let Some(target) = &self.target else {
            return;
        };
        let envelope = SignedSyncEvent {
            token: target.token.clone(),
            event,
        };
        if let Ok(bytes) = serde_json::to_vec(&envelope) {
            let _ = target.socket.send_to(&bytes, target.addr);
        }
    }

    pub fn captured(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Captured,
            detail: sanitize_detail(&detail.into()),
        });
    }

    pub fn started(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Started,
            detail: sanitize_detail(&detail.into()),
        });
    }

    pub fn progress(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Progress,
            detail: sanitize_detail(&detail.into()),
        });
    }

    pub fn succeeded(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Succeeded,
            detail: sanitize_detail(&detail.into()),
        });
    }

    pub fn skipped(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Skipped,
            detail: sanitize_detail(&detail.into()),
        });
    }

    pub fn failed(
        &self,
        direction: SyncDirection,
        item_kind: SyncItemKind,
        detail: impl Into<String>,
    ) {
        self.emit(SyncEvent {
            direction,
            item_kind,
            kind: SyncEventKind::Failed,
            detail: sanitize_detail(&detail.into()),
        });
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
pub struct FeedbackListener {
    socket: UdpSocket,
    port: u16,
    token: String,
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
impl FeedbackListener {
    pub fn bind() -> Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = socket.local_addr()?.port();
        let token = Uuid::new_v4().simple().to_string();
        Ok(Self {
            socket,
            port,
            token,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn spawn(self, mut on_event: impl FnMut(SyncEvent) + Send + 'static) {
        let _ = std::thread::Builder::new()
            .name("clip-it-feedback".into())
            .spawn(move || {
                let mut buffer = [0_u8; 4096];
                while let Ok((len, _)) = self.socket.recv_from(&mut buffer) {
                    if let Some(event) = parse_signed_event(&buffer[..len], &self.token) {
                        on_event(event);
                    }
                }
            });
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
fn parse_signed_event(bytes: &[u8], expected_token: &str) -> Option<SyncEvent> {
    let envelope: SignedSyncEvent = serde_json::from_slice(bytes).ok()?;
    if envelope.token != expected_token {
        return None;
    }
    let mut event = envelope.event;
    event.detail = sanitize_detail(&event.detail);
    Some(event)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedbackVisualState {
    Idle,
    Captured { detail: String },
    Syncing { frame: u8, detail: String },
    Succeeded { detail: String },
    Skipped { detail: String },
    Failed { detail: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationPayload {
    pub title: String,
    pub body: String,
    pub is_error: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedbackTransition {
    pub icon_changed: bool,
    pub tooltip_changed: bool,
    pub menu_changed: bool,
    pub notification: Option<NotificationPayload>,
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
pub struct FeedbackStateMachine {
    mode: SyncFeedbackMode,
    active_syncs: usize,
    visual: FeedbackVisualState,
    last_summary: Option<String>,
    next_deadline: Option<Instant>,
    stale_at: Option<Instant>,
    last_notification_at: Option<Instant>,
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
impl FeedbackStateMachine {
    pub fn new(mode: SyncFeedbackMode) -> Self {
        Self {
            mode,
            active_syncs: 0,
            visual: FeedbackVisualState::Idle,
            last_summary: None,
            next_deadline: None,
            stale_at: None,
            last_notification_at: None,
        }
    }

    pub fn mode(&self) -> SyncFeedbackMode {
        self.mode
    }

    pub fn visual_state(&self) -> &FeedbackVisualState {
        &self.visual
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.next_deadline
    }

    pub fn set_mode(&mut self, mode: SyncFeedbackMode) -> FeedbackTransition {
        if self.mode == mode {
            return FeedbackTransition::default();
        }
        let prev_visual = self.visual.clone();
        let prev_tooltip = self.tooltip();
        let prev_menu = self.menu_status_text();
        self.mode = mode;
        if mode == SyncFeedbackMode::Off {
            self.visual = FeedbackVisualState::Idle;
            self.next_deadline = None;
            self.stale_at = None;
        }
        FeedbackTransition {
            icon_changed: self.visual != prev_visual,
            tooltip_changed: self.tooltip() != prev_tooltip,
            menu_changed: self.menu_status_text() != prev_menu,
            notification: None,
        }
    }

    pub fn reset_active(&mut self) -> FeedbackTransition {
        let prev_visual = self.visual.clone();
        let prev_tooltip = self.tooltip();
        let prev_menu = self.menu_status_text();
        self.active_syncs = 0;
        self.stale_at = None;
        if matches!(self.visual, FeedbackVisualState::Syncing { .. }) {
            self.visual = FeedbackVisualState::Idle;
            self.next_deadline = None;
        }
        FeedbackTransition {
            icon_changed: self.visual != prev_visual,
            tooltip_changed: self.tooltip() != prev_tooltip,
            menu_changed: self.menu_status_text() != prev_menu,
            notification: None,
        }
    }

    pub fn apply_event(&mut self, event: SyncEvent, now: Instant) -> FeedbackTransition {
        let prev_visual = self.visual.clone();
        let prev_tooltip = self.tooltip();
        let prev_menu = self.menu_status_text();
        let detail = sanitize_detail(&event.detail);
        let mut notification = None;

        match event.kind {
            SyncEventKind::Captured => {
                self.last_summary = Some(detail.clone());
                if self.active_syncs == 0 && self.mode != SyncFeedbackMode::Off {
                    self.visual = FeedbackVisualState::Captured { detail };
                    self.next_deadline = Some(now + CAPTURED_DISPLAY_DURATION);
                }
            }
            SyncEventKind::Started => {
                self.active_syncs = self.active_syncs.saturating_add(1);
                self.stale_at = Some(now + STALE_SYNC_TIMEOUT);
                if self.mode != SyncFeedbackMode::Off {
                    let frame = match self.visual {
                        FeedbackVisualState::Syncing { frame, .. } => frame,
                        _ => 0,
                    };
                    self.visual = FeedbackVisualState::Syncing { frame, detail };
                    self.next_deadline = Some(now + SYNC_ANIMATION_INTERVAL);
                }
            }
            SyncEventKind::Progress => {
                if self.active_syncs > 0 {
                    self.stale_at = Some(now + STALE_SYNC_TIMEOUT);
                    if self.mode != SyncFeedbackMode::Off
                        && let FeedbackVisualState::Syncing {
                            detail: current_detail,
                            ..
                        } = &mut self.visual
                        && !detail.is_empty()
                    {
                        *current_detail = detail;
                    }
                }
            }
            SyncEventKind::Succeeded => {
                self.active_syncs = self.active_syncs.saturating_sub(1);
                self.last_summary = Some(detail.clone());
                if self.active_syncs == 0 {
                    self.stale_at = None;
                    if self.mode != SyncFeedbackMode::Off {
                        self.visual = FeedbackVisualState::Succeeded {
                            detail: detail.clone(),
                        };
                        self.next_deadline = Some(now + SUCCESS_DISPLAY_DURATION);
                    }
                }
                notification = self.maybe_notification(false, event.direction, &detail, now);
            }
            SyncEventKind::Skipped => {
                self.last_summary = Some(detail.clone());
                if self.active_syncs == 0 && self.mode != SyncFeedbackMode::Off {
                    self.visual = FeedbackVisualState::Skipped { detail };
                    self.next_deadline = Some(now + SKIPPED_DISPLAY_DURATION);
                }
            }
            SyncEventKind::Failed => {
                self.active_syncs = self.active_syncs.saturating_sub(1);
                self.last_summary = Some(detail.clone());
                if self.active_syncs == 0 {
                    self.stale_at = None;
                    if self.mode != SyncFeedbackMode::Off {
                        self.visual = FeedbackVisualState::Failed {
                            detail: detail.clone(),
                        };
                        self.next_deadline = Some(now + FAILURE_DISPLAY_DURATION);
                    }
                }
                notification = self.maybe_notification(true, event.direction, &detail, now);
            }
        }

        FeedbackTransition {
            icon_changed: self.visual != prev_visual,
            tooltip_changed: self.tooltip() != prev_tooltip,
            menu_changed: self.menu_status_text() != prev_menu,
            notification,
        }
    }

    pub fn tick(&mut self, now: Instant) -> FeedbackTransition {
        let Some(deadline) = self.next_deadline else {
            return FeedbackTransition::default();
        };
        if now < deadline {
            return FeedbackTransition::default();
        }
        let prev_visual = self.visual.clone();
        let prev_tooltip = self.tooltip();
        let prev_menu = self.menu_status_text();

        match &mut self.visual {
            FeedbackVisualState::Idle => {
                self.next_deadline = None;
            }
            FeedbackVisualState::Syncing { frame, .. } => {
                if self.stale_at.is_some_and(|stale| now >= stale) {
                    self.active_syncs = 0;
                    self.stale_at = None;
                    self.visual = FeedbackVisualState::Idle;
                    self.next_deadline = None;
                } else {
                    *frame = (*frame + 1) % 2;
                    self.next_deadline = Some(now + SYNC_ANIMATION_INTERVAL);
                }
            }
            FeedbackVisualState::Captured { .. }
            | FeedbackVisualState::Succeeded { .. }
            | FeedbackVisualState::Skipped { .. }
            | FeedbackVisualState::Failed { .. } => {
                self.visual = FeedbackVisualState::Idle;
                self.next_deadline = None;
            }
        }

        FeedbackTransition {
            icon_changed: self.visual != prev_visual,
            tooltip_changed: self.tooltip() != prev_tooltip,
            menu_changed: self.menu_status_text() != prev_menu,
            notification: None,
        }
    }

    pub fn tooltip(&self) -> String {
        if self.mode == SyncFeedbackMode::Off {
            return "ClipIt - 局域网文件传输".to_owned();
        }
        match &self.visual {
            FeedbackVisualState::Idle => match &self.last_summary {
                Some(summary) => format!("ClipIt - {summary}"),
                None => "ClipIt - 局域网文件传输".to_owned(),
            },
            FeedbackVisualState::Captured { detail } => format!("ClipIt - {detail}"),
            FeedbackVisualState::Syncing { detail, .. } => format!("ClipIt - {detail}"),
            FeedbackVisualState::Succeeded { detail } => format!("ClipIt - {detail}"),
            FeedbackVisualState::Skipped { detail } => format!("ClipIt - {detail}"),
            FeedbackVisualState::Failed { detail } => format!("ClipIt - {detail}"),
        }
    }

    pub fn menu_status_text(&self) -> String {
        if self.mode == SyncFeedbackMode::Off {
            return "同步反馈：已关闭".to_owned();
        }
        match &self.visual {
            FeedbackVisualState::Captured { detail } => {
                if detail.starts_with("已捕获") {
                    detail.clone()
                } else {
                    format!("已捕获：{detail}")
                }
            }
            FeedbackVisualState::Syncing { detail, .. } => format!("同步中：{detail}"),
            FeedbackVisualState::Succeeded { detail } => format!("最近同步：{detail}"),
            FeedbackVisualState::Skipped { detail } => format!("最近复制：{detail}"),
            FeedbackVisualState::Failed { detail } => format!("最近同步：{detail}"),
            FeedbackVisualState::Idle => match &self.last_summary {
                Some(summary) => format!("最近同步：{summary}"),
                None => "最近同步：暂无".to_owned(),
            },
        }
    }

    fn maybe_notification(
        &mut self,
        is_error: bool,
        direction: SyncDirection,
        detail: &str,
        now: Instant,
    ) -> Option<NotificationPayload> {
        if self.mode != SyncFeedbackMode::Notify {
            return None;
        }
        if !is_error
            && self
                .last_notification_at
                .is_some_and(|at| now.saturating_duration_since(at) < NOTIFICATION_COOLDOWN)
        {
            return None;
        }
        self.last_notification_at = Some(now);
        let title = match (is_error, direction) {
            (true, _) => "ClipIt 同步失败",
            (false, SyncDirection::Outgoing) => "ClipIt 已同步",
            (false, SyncDirection::Incoming) => "ClipIt 已接收",
        };
        Some(NotificationPayload {
            title: title.to_owned(),
            body: detail.to_owned(),
            is_error,
        })
    }
}

pub fn sanitize_detail(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= MAX_DETAIL_CHARS {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(MAX_DETAIL_CHARS - 1).collect();
    format!("{prefix}…")
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux", test))]
pub fn render_tray_icon_rgba(state: &FeedbackVisualState) -> (Vec<u8>, u32, u32) {
    // Base amber terminal prompt `>▊`, matching the app icon. On macOS the
    // icon is used as a template, so the alpha channel carries the state shape.
    let size = 32_u32;
    let mut rgba = vec![0_u8; (size * size * 4) as usize];
    let paint = |buf: &mut [u8], x: i32, y: i32, color: [u8; 4]| {
        if (0..size as i32).contains(&x) && (0..size as i32).contains(&y) {
            let offset = ((y as u32 * size + x as u32) * 4) as usize;
            buf[offset..offset + 4].copy_from_slice(&color);
        }
    };

    let amber = [255, 176, 0, 255];
    let bright_amber = [255, 224, 102, 255];
    let dim_amber = [255, 176, 0, 150];
    let captured_gold = [250, 204, 21, 255];
    let syncing_blue = [56, 189, 248, 255];
    let success_green = [16, 185, 129, 255];
    let skipped_slate = [148, 163, 184, 235];
    let failure_red = [239, 68, 68, 255];

    // Draw `>`
    for step in 0..=10 {
        for dx in 0..3 {
            for dy in 0..3 {
                paint(&mut rgba, 5 + step + dx, 6 + step + dy, amber);
                paint(&mut rgba, 5 + step + dx, 26 - step - dy, amber);
            }
        }
    }

    // Draw `▊` cursor block (brightens on capture, gently dims on alternate syncing frame)
    let cursor_color = match state {
        FeedbackVisualState::Captured { .. } => bright_amber,
        FeedbackVisualState::Syncing { frame: 1, .. } => dim_amber,
        _ => amber,
    };
    for x in 21..=27 {
        for y in 13..=26 {
            paint(&mut rgba, x, y, cursor_color);
        }
    }

    // Draw subtle corner badge for non-idle states
    let draw_disc = |buf: &mut [u8], cx: i32, cy: i32, r: i32, color: [u8; 4]| {
        for y in (cy - r)..=(cy + r) {
            for x in (cx - r)..=(cx + r) {
                let dx = x - cx;
                let dy = y - cy;
                if dx * dx + dy * dy <= r * r {
                    paint(buf, x, y, color);
                }
            }
        }
    };

    match state {
        FeedbackVisualState::Idle => {}
        FeedbackVisualState::Captured { .. } => {
            // Crisp diamond spark in top-right corner — immediately noticeable
            // in both full-color trays and macOS monochrome template mode.
            for dy in -4..=4_i32 {
                let span = 4 - dy.abs();
                for dx in -span..=span {
                    paint(&mut rgba, 24 + dx, 6 + dy, captured_gold);
                }
            }
        }
        FeedbackVisualState::Syncing { frame, .. } => {
            if *frame == 0 {
                draw_disc(&mut rgba, 24, 6, 3, syncing_blue);
            } else {
                // Hollow ring on frame 1 so the pulse is visible even in macOS monochrome template mode.
                for y in 2..=10 {
                    for x in 20..=28 {
                        let d2 = (x - 24) * (x - 24) + (y - 6) * (y - 6);
                        if (5..=13).contains(&d2) {
                            paint(&mut rgba, x, y, syncing_blue);
                        }
                    }
                }
            }
        }
        FeedbackVisualState::Succeeded { .. } => {
            draw_disc(&mut rgba, 24, 6, 4, success_green);
        }
        FeedbackVisualState::Skipped { .. } => {
            // Subtle hollow square badge so skipped/no-peer copies are distinct from errors and syncs.
            for x in 21..=27 {
                paint(&mut rgba, x, 3, skipped_slate);
                paint(&mut rgba, x, 9, skipped_slate);
            }
            for y in 4..=8 {
                paint(&mut rgba, 21, y, skipped_slate);
                paint(&mut rgba, 27, y, skipped_slate);
            }
        }
        FeedbackVisualState::Failed { .. } => {
            // Distinct vertical bar + dot exclamation badge for failures
            for x in 23..=25 {
                for y in 2..=6 {
                    paint(&mut rgba, x, y, failure_red);
                }
            }
            for x in 23..=25 {
                for y in 8..=10 {
                    paint(&mut rgba, x, y, failure_red);
                }
            }
        }
    }

    (rgba, size, size)
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub fn send_desktop_notification(payload: NotificationPayload) {
    let _ = std::thread::Builder::new()
        .name("clip-it-notify".into())
        .spawn(move || {
            let _ = dispatch_platform_notification(&payload);
        });
}

#[cfg(target_os = "linux")]
fn dispatch_platform_notification(payload: &NotificationPayload) -> Result<()> {
    let urgency = if payload.is_error { "normal" } else { "low" };
    let expire_ms = if payload.is_error { "4000" } else { "2500" };
    std::process::Command::new("notify-send")
        .args([
            "-a",
            "ClipIt",
            "-u",
            urgency,
            "-t",
            expire_ms,
            "-h",
            "string:x-canonical-private-synchronous:clip-it-sync",
            "--",
        ])
        .arg(&payload.title)
        .arg(&payload.body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn dispatch_platform_notification(payload: &NotificationPayload) -> Result<()> {
    // Pass title/body via argv so untrusted peer/file names are never interpolated into script code.
    std::process::Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            "--",
        ])
        .arg(&payload.title)
        .arg(&payload.body)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn dispatch_platform_notification(payload: &NotificationPayload) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = r#"
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null
$title = [Security.SecurityElement]::Escape($env:CLIP_IT_NOTIFY_TITLE)
$body = [Security.SecurityElement]::Escape($env:CLIP_IT_NOTIFY_BODY)
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$title</text><text>$body</text></binding></visual><audio silent='true'/></toast>")
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('ClipIt').Show($toast)
"#;
    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("CLIP_IT_NOTIFY_TITLE", &payload.title)
        .env("CLIP_IT_NOTIFY_BODY", &payload.body)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn sample_event(kind: SyncEventKind, detail: &str) -> SyncEvent {
        SyncEvent {
            direction: SyncDirection::Outgoing,
            item_kind: SyncItemKind::Files,
            kind,
            detail: detail.to_owned(),
        }
    }

    #[test]
    fn subtle_mode_transitions_through_syncing_success_and_auto_revert() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Subtle);
        let t0 = Instant::now();

        let tr = machine.apply_event(
            sample_event(SyncEventKind::Started, "正在同步 2 个文件至 Mac"),
            t0,
        );
        assert!(tr.icon_changed);
        assert!(tr.tooltip_changed);
        assert!(tr.menu_changed);
        assert!(tr.notification.is_none());
        assert_eq!(
            machine.visual_state(),
            &FeedbackVisualState::Syncing {
                frame: 0,
                detail: "正在同步 2 个文件至 Mac".into()
            }
        );

        let t1 = t0 + SYNC_ANIMATION_INTERVAL;
        let tr = machine.tick(t1);
        assert!(tr.icon_changed);
        assert_eq!(
            machine.visual_state(),
            &FeedbackVisualState::Syncing {
                frame: 1,
                detail: "正在同步 2 个文件至 Mac".into()
            }
        );

        let t2 = t1 + Duration::from_millis(100);
        let tr = machine.apply_event(
            sample_event(SyncEventKind::Succeeded, "已同步 2 个文件至 Mac"),
            t2,
        );
        assert!(tr.icon_changed);
        assert!(tr.notification.is_none());
        assert_eq!(
            machine.visual_state(),
            &FeedbackVisualState::Succeeded {
                detail: "已同步 2 个文件至 Mac".into()
            }
        );
        assert_eq!(
            machine.menu_status_text(),
            "最近同步：已同步 2 个文件至 Mac"
        );

        // Auto-reverts to Idle after SUCCESS_DISPLAY_DURATION, keeping last_summary in menu/tooltip
        let t3 = t2 + SUCCESS_DISPLAY_DURATION;
        let tr = machine.tick(t3);
        assert!(tr.icon_changed);
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
        assert!(machine.next_deadline().is_none());
        assert_eq!(
            machine.menu_status_text(),
            "最近同步：已同步 2 个文件至 Mac"
        );
    }

    #[test]
    fn overlapping_syncs_stay_syncing_until_all_finish() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Subtle);
        let t0 = Instant::now();

        machine.apply_event(sample_event(SyncEventKind::Started, "大文件传输中"), t0);
        machine.apply_event(sample_event(SyncEventKind::Started, "接收文本中"), t0);
        machine.apply_event(sample_event(SyncEventKind::Succeeded, "已接收文本"), t0);
        assert!(matches!(
            machine.visual_state(),
            FeedbackVisualState::Syncing { .. }
        ));

        machine.apply_event(sample_event(SyncEventKind::Failed, "大文件传输失败"), t0);
        assert_eq!(
            machine.visual_state(),
            &FeedbackVisualState::Failed {
                detail: "大文件传输失败".into()
            }
        );

        let tr = machine.tick(t0 + FAILURE_DISPLAY_DURATION);
        assert!(tr.icon_changed);
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
    }

    #[test]
    fn notify_mode_emits_throttled_success_and_immediate_failure_notifications() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Notify);
        let t0 = Instant::now();

        let tr1 = machine.apply_event(sample_event(SyncEventKind::Succeeded, "已同步文本"), t0);
        assert_eq!(
            tr1.notification,
            Some(NotificationPayload {
                title: "ClipIt 已同步".into(),
                body: "已同步文本".into(),
                is_error: false,
            })
        );

        // Second success within cooldown is coalesced/suppressed
        let tr2 = machine.apply_event(
            sample_event(SyncEventKind::Succeeded, "已同步文本 2"),
            t0 + Duration::from_millis(500),
        );
        assert!(tr2.notification.is_none());

        // Failure is not suppressed by success cooldown
        let tr3 = machine.apply_event(
            sample_event(SyncEventKind::Failed, "同步失败：连接超时"),
            t0 + Duration::from_millis(700),
        );
        assert_eq!(
            tr3.notification,
            Some(NotificationPayload {
                title: "ClipIt 同步失败".into(),
                body: "同步失败：连接超时".into(),
                is_error: true,
            })
        );

        // Success after cooldown notifies again
        let tr4 = machine.apply_event(
            sample_event(SyncEventKind::Succeeded, "已同步文件"),
            t0 + Duration::from_millis(700) + NOTIFICATION_COOLDOWN,
        );
        assert!(tr4.notification.is_some());
    }

    #[test]
    fn off_mode_suppresses_visual_changes_and_notifications() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Off);
        let t0 = Instant::now();

        let tr = machine.apply_event(sample_event(SyncEventKind::Started, "正在同步"), t0);
        assert!(!tr.icon_changed);
        assert!(tr.notification.is_none());
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
        assert!(machine.next_deadline().is_none());
        assert_eq!(machine.menu_status_text(), "同步反馈：已关闭");

        let tr = machine.apply_event(sample_event(SyncEventKind::Failed, "失败"), t0);
        assert!(!tr.icon_changed);
        assert!(tr.notification.is_none());
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
    }

    #[test]
    fn switching_to_off_mode_clears_active_animation() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Subtle);
        let t0 = Instant::now();
        machine.apply_event(sample_event(SyncEventKind::Started, "正在同步"), t0);
        assert!(machine.next_deadline().is_some());

        let tr = machine.set_mode(SyncFeedbackMode::Off);
        assert!(tr.icon_changed);
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
        assert!(machine.next_deadline().is_none());
    }

    #[test]
    fn stale_syncing_state_recovers_automatically() {
        let mut machine = FeedbackStateMachine::new(SyncFeedbackMode::Subtle);
        let t0 = Instant::now();
        machine.apply_event(sample_event(SyncEventKind::Started, "传输中"), t0);
        let tr = machine.tick(t0 + STALE_SYNC_TIMEOUT);
        assert!(tr.icon_changed);
        assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
        assert!(machine.next_deadline().is_none());
    }

    #[test]
    fn udp_ipc_round_trips_and_rejects_wrong_tokens() {
        let listener = FeedbackListener::bind().unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, listener.port()));
        let valid_token = listener.token().to_owned();
        let (tx, rx) = mpsc::channel();
        listener.spawn(move |event| {
            let _ = tx.send(event);
        });

        let invalid = FeedbackReporter::for_target(addr, "wrong-token".into());
        invalid.failed(SyncDirection::Outgoing, SyncItemKind::Text, "spoofed");

        let valid = FeedbackReporter::for_target(addr, valid_token);
        valid.succeeded(
            SyncDirection::Incoming,
            SyncItemKind::Text,
            "已接收来自 Mac 的文本",
        );

        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(received.kind, SyncEventKind::Succeeded);
        assert_eq!(received.detail, "已接收来自 Mac 的文本");
    }

    #[test]
    fn captured_and_skipped_events_provide_subtle_feedback_without_spamming_notifications() {
        for mode in [SyncFeedbackMode::Subtle, SyncFeedbackMode::Notify] {
            let mut machine = FeedbackStateMachine::new(mode);
            let t0 = Instant::now();

            let tr = machine.apply_event(
                SyncEvent {
                    direction: SyncDirection::Outgoing,
                    item_kind: SyncItemKind::Image,
                    kind: SyncEventKind::Captured,
                    detail: "已捕获图片，准备同步…".into(),
                },
                t0,
            );
            assert!(tr.icon_changed);
            assert!(tr.tooltip_changed);
            assert!(tr.menu_changed);
            assert!(tr.notification.is_none());
            assert_eq!(
                machine.visual_state(),
                &FeedbackVisualState::Captured {
                    detail: "已捕获图片，准备同步…".into()
                }
            );
            assert_eq!(machine.menu_status_text(), "已捕获图片，准备同步…");

            // Auto-reverts cleanly to Idle if nothing supersedes it
            let tr = machine.tick(t0 + CAPTURED_DISPLAY_DURATION);
            assert!(tr.icon_changed);
            assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
            assert!(machine.next_deadline().is_none());

            // Skipped event (e.g. no online peers) updates icon/tooltip/menu without intrusive toast
            let t1 = t0 + Duration::from_secs(2);
            let tr = machine.apply_event(
                SyncEvent {
                    direction: SyncDirection::Outgoing,
                    item_kind: SyncItemKind::Text,
                    kind: SyncEventKind::Skipped,
                    detail: "已捕获文本，暂无在线同步设备".into(),
                },
                t1,
            );
            assert!(tr.icon_changed);
            assert!(tr.notification.is_none());
            assert_eq!(
                machine.visual_state(),
                &FeedbackVisualState::Skipped {
                    detail: "已捕获文本，暂无在线同步设备".into()
                }
            );
            assert_eq!(
                machine.menu_status_text(),
                "最近复制：已捕获文本，暂无在线同步设备"
            );

            let tr = machine.tick(t1 + SKIPPED_DISPLAY_DURATION);
            assert!(tr.icon_changed);
            assert_eq!(machine.visual_state(), &FeedbackVisualState::Idle);
        }

        // Off mode stays completely silent for Captured and Skipped too
        let mut off = FeedbackStateMachine::new(SyncFeedbackMode::Off);
        let t0 = Instant::now();
        let tr = off.apply_event(sample_event(SyncEventKind::Captured, "已捕获文本"), t0);
        assert!(!tr.icon_changed);
        assert!(tr.notification.is_none());
        assert_eq!(off.visual_state(), &FeedbackVisualState::Idle);
        let tr = off.apply_event(sample_event(SyncEventKind::Skipped, "暂无在线设备"), t0);
        assert!(!tr.icon_changed);
        assert!(tr.notification.is_none());
        assert_eq!(off.visual_state(), &FeedbackVisualState::Idle);
    }

    #[test]
    fn renders_distinct_valid_rgba_icons_for_all_states() {
        let idle = render_tray_icon_rgba(&FeedbackVisualState::Idle);
        let captured = render_tray_icon_rgba(&FeedbackVisualState::Captured {
            detail: "captured".into(),
        });
        let sync0 = render_tray_icon_rgba(&FeedbackVisualState::Syncing {
            frame: 0,
            detail: "sync".into(),
        });
        let sync1 = render_tray_icon_rgba(&FeedbackVisualState::Syncing {
            frame: 1,
            detail: "sync".into(),
        });
        let ok = render_tray_icon_rgba(&FeedbackVisualState::Succeeded {
            detail: "ok".into(),
        });
        let skipped = render_tray_icon_rgba(&FeedbackVisualState::Skipped {
            detail: "skipped".into(),
        });
        let err = render_tray_icon_rgba(&FeedbackVisualState::Failed {
            detail: "err".into(),
        });

        let all = [&idle, &captured, &sync0, &sync1, &ok, &skipped, &err];
        for (rgba, w, h) in all {
            assert_eq!((*w, *h), (32, 32));
            assert_eq!(rgba.len(), 32 * 32 * 4);
        }
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(
                    all[i].0, all[j].0,
                    "states {i} and {j} must render distinctly"
                );
            }
        }
    }
}
