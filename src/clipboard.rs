use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
use anyhow::bail;

use crate::config::AppConfig;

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

    use crate::{
        config::AppConfig, discovery::Discovery, protocol::TransferIntent,
        transfer::send_paths_with_intent,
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

    struct Handler {
        context: ClipboardContext,
        state: Arc<Mutex<ClipboardState>>,
        sender: mpsc::UnboundedSender<Vec<PathBuf>>,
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
                let _ = self.sender.send(paths);
            }
        }
    }

    fn watch_files(
        sender: mpsc::UnboundedSender<Vec<PathBuf>>,
        state: Arc<Mutex<ClipboardState>>,
    ) -> Result<()> {
        let context = ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?;
        let mut watcher = ClipboardWatcherContext::new()
            .map_err(|error| anyhow::anyhow!("创建文件监听器失败: {error}"))?;
        watcher.add_handler(Handler {
            context,
            state,
            sender,
        });
        watcher.start_watch();
        Ok(())
    }

    pub(super) fn start(mut config: AppConfig, bridge: ClipboardBridge) -> Result<()> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
            anyhow::bail!("当前没有图形剪贴板会话");
        }

        let (sender, mut receiver) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("clip-it-clipboard".into())
            .spawn(move || {
                while !sender.is_closed() {
                    if let Err(error) = watch_files(sender.clone(), Arc::clone(&bridge.state)) {
                        eprintln!("{error:#}，稍后重试文件监听");
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            })
            .context("启动文件监听线程失败")?;

        tokio::spawn(async move {
            while let Some(paths) = receiver.recv().await {
                // Re-check consent before each queued copy, including after a long transfer.
                if config.reload_settings().is_err() || !config.settings.clipboard_sync {
                    continue;
                }
                let discovery = Discovery::new(&config);
                let peers = match discovery.peers(Duration::from_millis(1400)).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        eprintln!("自动传输文件时发现设备失败: {error:#}");
                        continue;
                    }
                };
                let paired_ids = match config.paired_devices.list() {
                    Ok(devices) => devices.into_iter().map(|d| d.id).collect::<HashSet<_>>(),
                    Err(error) => {
                        eprintln!("读取配对设备失败: {error:#}");
                        continue;
                    }
                };
                let mut sends = tokio::task::JoinSet::new();
                for peer in peers {
                    if !paired_ids.contains(&peer.id) || !peer.paired || !peer.clipboard_sync {
                        continue;
                    }
                    let identity = config.identity.clone();
                    let paths = paths.clone();
                    sends.spawn(async move {
                        if let Err(error) = send_paths_with_intent(
                            peer.addr,
                            &paths,
                            &identity,
                            TransferIntent::Clipboard,
                        )
                        .await
                        {
                            eprintln!("自动传输文件到 {} 失败: {error:#}", peer.name);
                        }
                    });
                }
                // Don't run overlapping sessions for repeated copies of the same file.
                while sends.join_next().await.is_some() {}
            }
        });
        Ok(())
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
        fn suppresses_multiple_remote_echoes() {
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let first = files_fingerprint(&[PathBuf::from("first")]);
            let second = files_fingerprint(&[PathBuf::from("second")]);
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

pub fn start(config: AppConfig, bridge: ClipboardBridge) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    return desktop::start(config, bridge);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (config, bridge);
        bail!("当前平台不支持剪贴板同步")
    }
}
