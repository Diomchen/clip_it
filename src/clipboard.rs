use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
use anyhow::bail;

use crate::{config::AppConfig, feedback::FeedbackReporter};

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod desktop {
    use std::{
        collections::{HashSet, VecDeque},
        path::PathBuf,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result};
    use clipboard_rs::{
        Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
        ContentFormat,
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use crate::{
        config::AppConfig,
        discovery::Discovery,
        feedback::{FeedbackReporter, SyncDirection, SyncItemKind},
        protocol::TransferIntent,
        transfer::{send_clipboard_text, send_paths_with_intent},
    };

    use super::ClipboardBridge;

    const DUPLICATE_WINDOW: Duration = Duration::from_millis(800);
    const REMOTE_SUPPRESSION_WINDOW: Duration = Duration::from_secs(5);
    const MAX_RECENT_FINGERPRINTS: usize = 128;

    #[derive(Default)]
    pub(super) struct ClipboardState {
        recent_local: VecDeque<([u8; 32], Instant)>,
        recent_remote: VecDeque<([u8; 32], Instant)>,
    }

    #[derive(Clone, Debug)]
    enum LocalClipboardEvent {
        Text { event_id: Uuid, text: String },
        Files { paths: Vec<PathBuf> },
    }

    struct Handler {
        context: ClipboardContext,
        state: Arc<Mutex<ClipboardState>>,
        sender: mpsc::UnboundedSender<LocalClipboardEvent>,
    }

    impl ClipboardHandler for Handler {
        fn on_clipboard_change(&mut self) {
            if self.context.has(ContentFormat::Files) {
                let paths = self
                    .context
                    .get_files()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(clipboard_path)
                    .filter(|path| path.exists())
                    .collect::<Vec<_>>();
                if paths.is_empty() {
                    return;
                }
                let fingerprint = files_fingerprint(&paths);
                if should_skip(&self.state, fingerprint) {
                    return;
                }
                let _ = self.sender.send(LocalClipboardEvent::Files { paths });
                return;
            }

            if self.context.has(ContentFormat::Text)
                && let Ok(text) = self.context.get_text()
                && !text.is_empty()
            {
                let fingerprint = text_fingerprint(&text);
                if should_skip(&self.state, fingerprint) {
                    return;
                }
                let _ = self.sender.send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text,
                });
            }
        }
    }

    fn watch_clipboard(
        sender: mpsc::UnboundedSender<LocalClipboardEvent>,
        state: Arc<Mutex<ClipboardState>>,
    ) -> Result<()> {
        let context = ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?;
        let mut watcher = ClipboardWatcherContext::new()
            .map_err(|error| anyhow::anyhow!("创建剪贴板监听器失败: {error}"))?;
        watcher.add_handler(Handler {
            context,
            state,
            sender,
        });
        watcher.start_watch();
        Ok(())
    }

    pub(super) fn start(
        mut config: AppConfig,
        bridge: ClipboardBridge,
        feedback: FeedbackReporter,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
            anyhow::bail!("当前没有图形剪贴板会话");
        }

        let (sender, mut receiver) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("clip-it-clipboard".into())
            .spawn(move || {
                while !sender.is_closed() {
                    if let Err(error) = watch_clipboard(sender.clone(), Arc::clone(&bridge.state)) {
                        eprintln!("{error:#}，稍后重试剪贴板监听");
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            })
            .context("启动剪贴板监听线程失败")?;

        tokio::spawn(async move {
            const UDP_FALLBACK_COOLDOWN: Duration = Duration::from_secs(15);
            let mut last_udp_fallback: Option<Instant> = None;
            while let Some(mut event) = receiver.recv().await {
                // Keep only the newest clipboard event while a previous network
                // discovery/transfer is in progress.
                while let Ok(newer) = receiver.try_recv() {
                    event = newer;
                }
                // Re-check consent before each queued copy, including after a
                // long transfer.
                let mut refreshed = config.clone();
                let Ok(Ok((refreshed, paired_ids))) =
                    tokio::task::spawn_blocking(move || -> Result<_> {
                        refreshed.reload_settings()?;
                        let paired_ids = if refreshed.settings.clipboard_sync {
                            refreshed
                                .paired_devices
                                .list()?
                                .into_iter()
                                .map(|d| d.id)
                                .collect::<HashSet<_>>()
                        } else {
                            HashSet::new()
                        };
                        Ok((refreshed, paired_ids))
                    })
                    .await
                else {
                    continue;
                };
                config = refreshed;
                if !config.settings.clipboard_sync || paired_ids.is_empty() {
                    continue;
                }
                let (item_kind, item_label) = match &event {
                    LocalClipboardEvent::Text { .. } => (SyncItemKind::Text, "文本".to_owned()),
                    LocalClipboardEvent::Files { paths } => {
                        (SyncItemKind::Files, format!("{} 个文件", paths.len()))
                    }
                };
                let fallback_duration = match last_udp_fallback {
                    Some(at) if at.elapsed() < UDP_FALLBACK_COOLDOWN => Duration::ZERO,
                    _ => Duration::from_millis(1400),
                };
                let discovery = Discovery::new(&config);
                let peers = match discovery.paired_peers(fallback_duration).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        eprintln!("自动同步剪贴板时发现设备失败: {error:#}");
                        feedback.failed(
                            SyncDirection::Outgoing,
                            item_kind,
                            "同步失败：发现设备出错",
                        );
                        continue;
                    }
                };
                if !fallback_duration.is_zero() && peers.len() < paired_ids.len() {
                    last_udp_fallback = Some(Instant::now());
                }
                let targets = peers
                    .into_iter()
                    .filter(|peer| {
                        paired_ids.contains(&peer.id) && peer.paired && peer.clipboard_sync
                    })
                    .collect::<Vec<_>>();
                if targets.is_empty() {
                    continue;
                }
                let target_label = if targets.len() == 1 {
                    targets[0].name.clone()
                } else {
                    format!("{} 台设备", targets.len())
                };
                feedback.started(
                    SyncDirection::Outgoing,
                    item_kind,
                    format!("正在同步{item_label}至 {target_label}…"),
                );

                let mut sends = tokio::task::JoinSet::new();
                for peer in targets {
                    let identity = config.identity.clone();
                    let event = event.clone();
                    sends.spawn(async move {
                        let peer_name = peer.name;
                        let result = match event {
                            LocalClipboardEvent::Text { event_id, text } => {
                                send_clipboard_text(peer.addr, &text, event_id, &identity).await
                            }
                            LocalClipboardEvent::Files { paths } => send_paths_with_intent(
                                peer.addr,
                                &paths,
                                &identity,
                                TransferIntent::Clipboard,
                            )
                            .await
                            .map(|_| ()),
                        };
                        if let Err(error) = &result {
                            eprintln!("自动同步剪贴板到 {peer_name} 失败: {error:#}");
                        }
                        (peer_name, result.is_ok())
                    });
                }
                // Don't run overlapping sessions for repeated clipboard changes.
                let mut succeeded = Vec::new();
                let mut failed = Vec::new();
                while let Some(joined) = sends.join_next().await {
                    match joined {
                        Ok((name, true)) => succeeded.push(name),
                        Ok((name, false)) => failed.push(name),
                        Err(error) => {
                            eprintln!("剪贴板同步任务异常退出: {error}");
                            failed.push("未知设备".to_owned());
                        }
                    }
                }
                let (ok, summary) = outgoing_sync_outcome(&item_label, &succeeded, &failed);
                if ok {
                    feedback.succeeded(SyncDirection::Outgoing, item_kind, summary);
                } else {
                    feedback.failed(SyncDirection::Outgoing, item_kind, summary);
                }
            }
        });
        Ok(())
    }

    fn outgoing_sync_outcome(
        item_label: &str,
        succeeded: &[String],
        failed: &[String],
    ) -> (bool, String) {
        if failed.is_empty() {
            let target = if succeeded.len() == 1 {
                succeeded[0].as_str()
            } else {
                return (
                    true,
                    format!("已同步{item_label}至 {} 台设备", succeeded.len()),
                );
            };
            (true, format!("已同步{item_label}至 {target}"))
        } else if succeeded.is_empty() {
            if failed.len() == 1 {
                (false, format!("同步{item_label}至 {} 失败", failed[0]))
            } else {
                (
                    false,
                    format!("同步{item_label}至 {} 台设备失败", failed.len()),
                )
            }
        } else {
            (
                false,
                format!(
                    "同步{item_label}部分失败（{} 成功，{} 失败）",
                    succeeded.len(),
                    failed.len()
                ),
            )
        }
    }

    pub(super) fn apply_text(bridge: &ClipboardBridge, text: &str) -> Result<()> {
        mark_remote(&bridge.state, text_fingerprint(text));
        ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
            .set_text(text.to_owned())
            .map_err(|error| anyhow::anyhow!("写入远端文本剪贴板失败: {error}"))
    }

    pub(super) fn apply_files(bridge: &ClipboardBridge, paths: &[PathBuf]) -> Result<()> {
        mark_remote(&bridge.state, files_fingerprint(paths));
        ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
            .set_files(
                paths
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
            )
            .map_err(|error| anyhow::anyhow!("写入远端文件剪贴板失败: {error}"))
    }

    fn should_skip(state: &Arc<Mutex<ClipboardState>>, fingerprint: [u8; 32]) -> bool {
        let Ok(mut state) = state.lock() else {
            return true;
        };
        let now = Instant::now();
        prune_expired(&mut state.recent_remote, now, REMOTE_SUPPRESSION_WINDOW);
        if state
            .recent_remote
            .iter()
            .any(|(value, _)| *value == fingerprint)
        {
            return true;
        }
        prune_expired(&mut state.recent_local, now, DUPLICATE_WINDOW);
        if state
            .recent_local
            .iter()
            .any(|(value, _)| *value == fingerprint)
        {
            return true;
        }
        remember(&mut state.recent_local, fingerprint, now);
        false
    }

    fn mark_remote(state: &Arc<Mutex<ClipboardState>>, fingerprint: [u8; 32]) {
        if let Ok(mut state) = state.lock() {
            let now = Instant::now();
            prune_expired(&mut state.recent_remote, now, REMOTE_SUPPRESSION_WINDOW);
            remember(&mut state.recent_remote, fingerprint, now);
        }
    }

    fn prune_expired(entries: &mut VecDeque<([u8; 32], Instant)>, now: Instant, window: Duration) {
        entries.retain(|(_, at)| now.duration_since(*at) < window);
    }

    fn remember(entries: &mut VecDeque<([u8; 32], Instant)>, fingerprint: [u8; 32], now: Instant) {
        if entries.len() == MAX_RECENT_FINGERPRINTS {
            entries.pop_front();
        }
        entries.push_back((fingerprint, now));
    }

    fn clipboard_path(value: String) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            if value.starts_with("file://") {
                return url::Url::parse(&value).ok()?.to_file_path().ok();
            }
        }
        Some(PathBuf::from(value))
    }

    fn text_fingerprint(text: &str) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"text\0");
        hasher.update(text.as_bytes());
        *hasher.finalize().as_bytes()
    }

    fn files_fingerprint(paths: &[PathBuf]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"files\0");
        for path in paths {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(b"\0");
        }
        *hasher.finalize().as_bytes()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fingerprints_include_clipboard_kind_and_content() {
            assert_ne!(text_fingerprint("a"), text_fingerprint("b"));
            assert_ne!(
                text_fingerprint("/tmp/a"),
                files_fingerprint(&[PathBuf::from("/tmp/a")])
            );
        }

        #[test]
        fn suppresses_multiple_remote_echoes() {
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let first = text_fingerprint("first remote value");
            let second = text_fingerprint("second remote value");
            mark_remote(&state, first);
            mark_remote(&state, second);
            assert!(should_skip(&state, first));
            assert!(should_skip(&state, second));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn converts_file_uris_from_linux_clipboards() {
            assert_eq!(
                clipboard_path("file:///tmp/a%20b.txt".into()),
                Some(PathBuf::from("/tmp/a b.txt"))
            );
            assert_eq!(
                clipboard_path("/tmp/plain.txt".into()),
                Some(PathBuf::from("/tmp/plain.txt"))
            );
        }

        #[test]
        fn formats_outgoing_sync_outcomes_for_success_failure_and_partial() {
            assert_eq!(
                outgoing_sync_outcome("文本", &["Mac".into()], &[]),
                (true, "已同步文本至 Mac".into())
            );
            assert_eq!(
                outgoing_sync_outcome("2 个文件", &["Mac".into(), "PC".into()], &[]),
                (true, "已同步2 个文件至 2 台设备".into())
            );
            assert_eq!(
                outgoing_sync_outcome("文本", &[], &["PC".into()]),
                (false, "同步文本至 PC 失败".into())
            );
            assert_eq!(
                outgoing_sync_outcome("3 个文件", &["Mac".into()], &["PC".into()]),
                (false, "同步3 个文件部分失败（1 成功，1 失败）".into())
            );
        }
    }
}

#[derive(Clone, Default)]
pub struct ClipboardBridge {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    state: std::sync::Arc<std::sync::Mutex<desktop::ClipboardState>>,
}

impl ClipboardBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_text(&self, text: &str) -> Result<()> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_text(self, text);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = text;
            bail!("当前平台不支持剪贴板同步")
        }
    }

    pub fn apply_files(&self, paths: &[PathBuf]) -> Result<()> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_files(self, paths);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = paths;
            bail!("当前平台不支持剪贴板同步")
        }
    }
}

pub fn start(config: AppConfig, bridge: ClipboardBridge, feedback: FeedbackReporter) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    return desktop::start(config, bridge, feedback);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (config, bridge, feedback);
        bail!("当前平台不支持剪贴板同步")
    }
}
