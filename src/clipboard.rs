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
        ContentFormat, RustImageData, common::RustImage,
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use crate::{
        config::AppConfig,
        discovery::Discovery,
        protocol::{MAX_CLIPBOARD_IMAGE_BYTES, TransferIntent},
        transfer::{send_clipboard_image, send_clipboard_text, send_paths_with_intent},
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
        Text {
            event_id: Uuid,
            text: String,
        },
        Image {
            event_id: Uuid,
            width: u32,
            height: u32,
            png: Arc<Vec<u8>>,
        },
        Files {
            paths: Vec<PathBuf>,
        },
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

            // Check images before text: browsers and chat apps often place an
            // image alongside an HTML or text representation on the pasteboard.
            if self.context.has(ContentFormat::Image)
                && let Ok(image) = self.context.get_image()
            {
                let Ok(fingerprint) = image_fingerprint(&image) else {
                    return;
                };
                if should_skip(&self.state, fingerprint) {
                    return;
                }
                match image.to_png() {
                    Ok(png) => {
                        let bytes = png.get_bytes();
                        if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                            eprintln!(
                                "图片剪贴板超过 {} MiB 限制，未同步",
                                MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
                            );
                            return;
                        }
                        let (width, height) = image.get_size();
                        let _ = self.sender.send(LocalClipboardEvent::Image {
                            event_id: Uuid::new_v4(),
                            width,
                            height,
                            png: Arc::new(bytes.to_vec()),
                        });
                    }
                    Err(error) => eprintln!("编码剪贴板图片失败: {error}"),
                }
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
                    if let Err(error) = watch_clipboard(sender.clone(), Arc::clone(&bridge.state)) {
                        eprintln!("{error:#}，稍后重试剪贴板监听");
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            })
            .context("启动剪贴板监听线程失败")?;

        tokio::spawn(async move {
            while let Some(mut event) = receiver.recv().await {
                // Keep only the newest clipboard event while a previous network
                // discovery/transfer is in progress.
                while let Ok(newer) = receiver.try_recv() {
                    event = newer;
                }
                // Re-check consent before each queued copy, including after a
                // long transfer.
                if config.reload_settings().is_err() || !config.settings.clipboard_sync {
                    continue;
                }
                let discovery = Discovery::new(&config);
                let peers = match discovery.peers(Duration::from_millis(1400)).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        eprintln!("自动同步剪贴板时发现设备失败: {error:#}");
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
                    let event = event.clone();
                    sends.spawn(async move {
                        let result = match event {
                            LocalClipboardEvent::Text { event_id, text } => {
                                send_clipboard_text(peer.addr, &text, event_id, &identity).await
                            }
                            LocalClipboardEvent::Image {
                                event_id,
                                width,
                                height,
                                png,
                            } => {
                                send_clipboard_image(
                                    peer.addr, &png, width, height, event_id, &identity,
                                )
                                .await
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
                        if let Err(error) = result {
                            eprintln!("自动同步剪贴板到 {} 失败: {error:#}", peer.name);
                        }
                    });
                }
                // Don't run overlapping sessions for repeated clipboard changes.
                while sends.join_next().await.is_some() {}
            }
        });
        Ok(())
    }

    pub(super) fn apply_text(bridge: &ClipboardBridge, text: &str) -> Result<()> {
        mark_remote(&bridge.state, text_fingerprint(text));
        ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
            .set_text(text.to_owned())
            .map_err(|error| anyhow::anyhow!("写入远端文本剪贴板失败: {error}"))
    }

    pub(super) fn apply_image(bridge: &ClipboardBridge, png: &[u8]) -> Result<()> {
        let image = RustImageData::from_bytes(png)
            .map_err(|error| anyhow::anyhow!("解析远端图片剪贴板失败: {error}"))?;
        let fingerprint = image_fingerprint(&image)?;
        mark_remote(&bridge.state, fingerprint);
        ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
            .set_image(image)
            .map_err(|error| anyhow::anyhow!("写入远端图片剪贴板失败: {error}"))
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

    fn image_fingerprint(image: &RustImageData) -> Result<[u8; 32]> {
        let (width, height) = image.get_size();
        let rgba = image
            .to_rgba8()
            .map_err(|error| anyhow::anyhow!("读取图片像素失败: {error}"))?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"image\0");
        hasher.update(&width.to_le_bytes());
        hasher.update(&height.to_le_bytes());
        hasher.update(rgba.as_raw());
        Ok(*hasher.finalize().as_bytes())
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
        fn image_fingerprint_survives_png_round_trip() {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            let png = STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
                .unwrap();
            let image = RustImageData::from_bytes(&png).unwrap();
            let first = image_fingerprint(&image).unwrap();
            let encoded = image.to_png().unwrap();
            let decoded = RustImageData::from_bytes(encoded.get_bytes()).unwrap();
            assert_eq!(first, image_fingerprint(&decoded).unwrap());
            assert_ne!(first, text_fingerprint("not an image"));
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

    pub fn apply_image(&self, png: &[u8]) -> Result<()> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_image(self, png);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = png;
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

pub fn start(config: AppConfig, bridge: ClipboardBridge) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    return desktop::start(config, bridge);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (config, bridge);
        bail!("当前平台不支持剪贴板同步")
    }
}
