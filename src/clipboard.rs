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
        discovery::{Discovery, PairedPeerEvent},
        feedback::{FeedbackReporter, SyncDirection, SyncItemKind},
        protocol::TransferIntent,
        transfer::{backoff_delay, send_clipboard_text, send_paths_with_intent},
    };

    use super::ClipboardBridge;

    const DUPLICATE_WINDOW: Duration = Duration::from_millis(800);
    const REMOTE_SUPPRESSION_WINDOW: Duration = Duration::from_secs(5);
    const MAX_RECENT_FINGERPRINTS: usize = 128;
    const SYNC_RETRY_BASE: Duration = Duration::from_secs(1);
    const SYNC_RETRY_MAX: Duration = Duration::from_secs(16);
    const SYNC_RETRY_TTL: Duration = Duration::from_secs(30);
    const SYNC_MAX_ATTEMPTS: u32 = 5;

    struct PendingSync {
        event: LocalClipboardEvent,
        delivered: HashSet<Uuid>,
        attempt: u32,
        created_at: Instant,
        next_retry_at: Instant,
    }

    impl PendingSync {
        fn new(event: LocalClipboardEvent, now: Instant) -> Self {
            Self {
                event,
                delivered: HashSet::new(),
                attempt: 0,
                created_at: now,
                next_retry_at: now,
            }
        }

        fn schedule_next(&mut self, paired_ids: &HashSet<Uuid>, now: Instant) -> bool {
            if paired_ids.is_empty() || paired_ids.iter().all(|id| self.delivered.contains(id)) {
                return false;
            }
            if self.attempt + 1 >= SYNC_MAX_ATTEMPTS
                || now.saturating_duration_since(self.created_at) >= SYNC_RETRY_TTL
            {
                return false;
            }
            let delay = backoff_delay(self.attempt, SYNC_RETRY_BASE, SYNC_RETRY_MAX);
            self.attempt = self.attempt.saturating_add(1);
            self.next_retry_at = now + delay;
            true
        }
    }

    fn is_permanent_rejection(error: &anyhow::Error) -> bool {
        let message = format!("{error:#}");
        message.contains("接收端拒绝")
    }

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
        config: AppConfig,
        bridge: ClipboardBridge,
        feedback: FeedbackReporter,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
            anyhow::bail!("当前没有图形剪贴板会话");
        }

        let (sender, receiver) = mpsc::unbounded_channel();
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

        tokio::spawn(run_sync_loop(config, receiver, feedback));
        Ok(())
    }

    async fn run_sync_loop(
        mut config: AppConfig,
        mut receiver: mpsc::UnboundedReceiver<LocalClipboardEvent>,
        feedback: FeedbackReporter,
    ) {
        const UDP_FALLBACK_COOLDOWN: Duration = Duration::from_secs(15);
        let mut last_udp_fallback: Option<Instant> = None;
        let mut pending: Option<PendingSync> = None;
        let mut next_event: Option<LocalClipboardEvent> = None;

        loop {
            if let Some(mut event) = next_event.take() {
                while let Ok(newer) = receiver.try_recv() {
                    event = newer;
                }
                pending = Some(PendingSync::new(event, Instant::now()));
            } else if let Some(current) = pending.as_mut() {
                let retry_at = tokio::time::Instant::from_std(current.next_retry_at);
                tokio::select! {
                    incoming = receiver.recv() => {
                        let Some(mut event) = incoming else {
                            break;
                        };
                        // Keep only the newest clipboard event while a previous network
                        // discovery/transfer is in progress.
                        while let Ok(newer) = receiver.try_recv() {
                            event = newer;
                        }
                        pending = Some(PendingSync::new(event, Instant::now()));
                    }
                    _ = tokio::time::sleep_until(retry_at) => {}
                }
            } else {
                let Some(mut event) = receiver.recv().await else {
                    break;
                };
                // Keep only the newest clipboard event while a previous network
                // discovery/transfer is in progress.
                while let Ok(newer) = receiver.try_recv() {
                    event = newer;
                }
                pending = Some(PendingSync::new(event, Instant::now()));
            }

            // Re-check consent before each queued copy or retry, including after a
            // long transfer.
            let mut refreshed = config.clone();
            let reload_result = tokio::task::spawn_blocking(move || -> Result<_> {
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
            .await;
            let (refreshed, paired_ids) = match reload_result {
                Ok(Ok(data)) => data,
                Ok(Err(error)) => {
                    eprintln!("读取剪贴板设置或配对设备失败: {error:#}");
                    if let Some(current) = pending.as_mut()
                        && !current.schedule_next(&HashSet::new(), Instant::now())
                    {
                        pending = None;
                    }
                    continue;
                }
                Err(error) => {
                    eprintln!("读取剪贴板设置任务异常退出: {error:#}");
                    if let Some(current) = pending.as_mut()
                        && !current.schedule_next(&HashSet::new(), Instant::now())
                    {
                        pending = None;
                    }
                    continue;
                }
            };
            config = refreshed;
            if !config.settings.clipboard_sync || paired_ids.is_empty() {
                pending = None;
                continue;
            }
            let Some(current) = pending.as_mut() else {
                continue;
            };
            if paired_ids.iter().all(|id| current.delivered.contains(id)) {
                pending = None;
                continue;
            }

            let (item_kind, item_label) = match &current.event {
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
            let mut stream =
                Some(discovery.stream_paired_peers(fallback_duration, &current.delivered));
            let mut sends = tokio::task::JoinSet::new();
            let mut batch_target_count = 0_usize;
            let mut succeeded = Vec::new();
            let mut failed = Vec::new();
            let mut any_send_started = false;
            let mut fallback_started = false;
            let mut discovery_error: Option<anyhow::Error> = None;
            let mut channel_closed = false;

            // Dispatch sends as verified peers stream in while keeping in-flight sends
            // non-overlapping across clipboard events.
            while stream.is_some() || !sends.is_empty() {
                tokio::select! {
                    event = async {
                        match stream.as_mut() {
                            Some(s) => s.next().await,
                            None => std::future::pending().await,
                        }
                    }, if stream.is_some() => {
                        match event {
                            Some(PairedPeerEvent::Peer(peer)) => {
                                if !paired_ids.contains(&peer.id)
                                    || current.delivered.contains(&peer.id)
                                {
                                    continue;
                                }
                                if !peer.paired || !peer.clipboard_sync {
                                    // Peer is reachable and explicitly not configured for mutual sync.
                                    current.delivered.insert(peer.id);
                                    continue;
                                }
                                any_send_started = true;
                                batch_target_count += 1;
                                if batch_target_count == 1 {
                                    feedback.started(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        format!("正在同步{item_label}至 {}…", peer.name),
                                    );
                                } else {
                                    feedback.progress(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        format!("正在同步{item_label}至 {batch_target_count} 台设备…"),
                                    );
                                }
                                let identity = config.identity.clone();
                                let clip_event = current.event.clone();
                                sends.spawn(async move {
                                    let peer_id = peer.id;
                                    let peer_name = peer.name;
                                    let result = match clip_event {
                                        LocalClipboardEvent::Text { event_id, text } => {
                                            send_clipboard_text(peer.addr, &text, event_id, &identity)
                                                .await
                                        }
                                        LocalClipboardEvent::Files { paths } => {
                                            send_paths_with_intent(
                                                peer.addr,
                                                &paths,
                                                &identity,
                                                TransferIntent::Clipboard,
                                            )
                                            .await
                                            .map(|_| ())
                                        }
                                    };
                                    (peer_id, peer_name, result)
                                });
                            }
                            Some(PairedPeerEvent::FallbackStarted) => {
                                fallback_started = true;
                            }
                            Some(PairedPeerEvent::Finished {
                                used_udp_fallback,
                                remaining_missing,
                            }) => {
                                stream = None;
                                if used_udp_fallback && remaining_missing > 0 {
                                    last_udp_fallback = Some(Instant::now());
                                }
                            }
                            Some(PairedPeerEvent::Failed(error)) => {
                                stream = None;
                                discovery_error = Some(error);
                            }
                            None => {
                                stream = None;
                            }
                        }
                    }
                    joined = sends.join_next(), if !sends.is_empty() => {
                        if let Some(joined) = joined {
                            match joined {
                                Ok((peer_id, peer_name, Ok(()))) => {
                                    current.delivered.insert(peer_id);
                                    succeeded.push(peer_name);
                                }
                                Ok((peer_id, peer_name, Err(error))) => {
                                    if is_permanent_rejection(&error) {
                                        current.delivered.insert(peer_id);
                                    }
                                    eprintln!("自动同步剪贴板到 {peer_name} 失败: {error:#}");
                                    failed.push(peer_name);
                                }
                                Err(error) => {
                                    eprintln!("剪贴板同步任务异常退出: {error}");
                                    failed.push("未知设备".to_owned());
                                }
                            }
                            if sends.is_empty() && batch_target_count > 0 {
                                let (ok, summary) =
                                    outgoing_sync_outcome(&item_label, &succeeded, &failed);
                                if ok {
                                    feedback.succeeded(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        summary,
                                    );
                                } else {
                                    feedback.failed(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        summary,
                                    );
                                }
                                succeeded.clear();
                                failed.clear();
                                batch_target_count = 0;
                            }
                        }
                    }
                    incoming = receiver.recv(), if stream.is_some() => {
                        // Cancel in-flight probes/UDP fallback cleanly when a newer local
                        // clipboard event arrives, while finishing active transfers.
                        stream = None;
                        if fallback_started {
                            last_udp_fallback = Some(Instant::now());
                        }
                        match incoming {
                            Some(mut event) => {
                                while let Ok(newer) = receiver.try_recv() {
                                    event = newer;
                                }
                                next_event = Some(event);
                            }
                            None => {
                                channel_closed = true;
                            }
                        }
                    }
                }
            }

            if channel_closed {
                break;
            }
            if next_event.is_some() {
                continue;
            }
            if let Some(error) = discovery_error {
                eprintln!("自动同步剪贴板时发现设备失败: {error:#}");
                if !current.schedule_next(&paired_ids, Instant::now()) {
                    pending = None;
                    if !any_send_started {
                        feedback.failed(
                            SyncDirection::Outgoing,
                            item_kind,
                            "同步失败：发现设备出错",
                        );
                    }
                }
                continue;
            }
            if !current.schedule_next(&paired_ids, Instant::now()) {
                pending = None;
            }
        }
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
        fn pending_sync_retries_with_exponential_backoff_until_all_peers_recover() {
            let now = Instant::now();
            let peer_a = Uuid::new_v4();
            let peer_b = Uuid::new_v4();
            let paired = HashSet::from([peer_a, peer_b]);
            let mut pending = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "sync after reconnect".into(),
                },
                now,
            );

            // Peer A delivered, Peer B temporarily disconnected -> schedule first retry (1s).
            pending.delivered.insert(peer_a);
            assert!(pending.schedule_next(&paired, now));
            assert_eq!(pending.attempt, 1);
            assert_eq!(
                pending.next_retry_at.duration_since(now),
                Duration::from_secs(1)
            );

            // Peer B still offline -> schedule second retry (2s exponential backoff).
            let t1 = now + Duration::from_secs(1);
            assert!(pending.schedule_next(&paired, t1));
            assert_eq!(pending.attempt, 2);
            assert_eq!(
                pending.next_retry_at.duration_since(t1),
                Duration::from_secs(2)
            );

            // Peer B reconnects and receives the pending event -> done.
            pending.delivered.insert(peer_b);
            assert!(!pending.schedule_next(&paired, t1 + Duration::from_secs(2)));
        }

        #[test]
        fn pending_sync_stops_after_max_attempts_or_ttl() {
            let start = Instant::now();
            let paired = HashSet::from([Uuid::new_v4()]);
            let mut pending = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "bounded retry".into(),
                },
                start,
            );
            for expected_attempt in 1..SYNC_MAX_ATTEMPTS {
                assert!(pending.schedule_next(&paired, start));
                assert_eq!(pending.attempt, expected_attempt);
            }
            assert!(!pending.schedule_next(&paired, start));

            let mut expired = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "expired".into(),
                },
                start,
            );
            assert!(!expired.schedule_next(&paired, start + SYNC_RETRY_TTL));
        }

        #[test]
        fn permanent_rejection_is_distinguished_from_transient_network_errors() {
            assert!(is_permanent_rejection(&anyhow::anyhow!(
                "接收端拒绝文字剪贴板同步: 未开启文字同步或设备尚未配对"
            )));
            assert!(!is_permanent_rejection(&anyhow::anyhow!(
                "连接 192.168.1.20:42490 超时"
            )));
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

        async fn spawn_mock_clipboard_peer(
            peer_id: Uuid,
            name: &'static str,
            online: Arc<std::sync::atomic::AtomicBool>,
            probe_count: Arc<std::sync::atomic::AtomicUsize>,
            delivered_tx: mpsc::UnboundedSender<String>,
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
            use std::sync::atomic::Ordering;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    if !online.load(Ordering::SeqCst) {
                        drop(stream);
                        continue;
                    }
                    let Ok(len) = stream.read_u32().await else {
                        continue;
                    };
                    let mut buf = vec![0_u8; len as usize];
                    if stream.read_exact(&mut buf).await.is_err() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_slice::<crate::protocol::Request>(&buf)
                    else {
                        continue;
                    };
                    match request {
                        crate::protocol::Request::Ping(_) => {
                            probe_count.fetch_add(1, Ordering::SeqCst);
                            let pong = serde_json::to_vec(&crate::protocol::Pong {
                                ok: true,
                                message: "pong".into(),
                                receiver_id: Some(peer_id),
                                name: Some(name.into()),
                                emoji: Some("💻".into()),
                                platform: crate::protocol::Platform::Other,
                                process_id: None,
                                paired: Some(true),
                                clipboard_sync: Some(true),
                            })
                            .unwrap();
                            let _ = stream.write_u32(pong.len() as u32).await;
                            let _ = stream.write_all(&pong).await;
                        }
                        crate::protocol::Request::ClipboardText(msg) => {
                            let _ = delivered_tx.send(msg.text);
                            let resp = serde_json::to_vec(&crate::protocol::Response {
                                ok: true,
                                message: "ok".into(),
                                files: 0,
                                bytes: 0,
                                missing_chunks: Vec::new(),
                                elapsed_micros: 0,
                            })
                            .unwrap();
                            let _ = stream.write_u32(resp.len() as u32).await;
                            let _ = stream.write_all(&resp).await;
                        }
                        _ => {}
                    }
                }
            });
            (addr, handle)
        }

        fn make_test_config(root: &std::path::Path) -> AppConfig {
            let paired_devices =
                crate::config::PairedDevices::load(root.join("paired-devices.json")).unwrap();
            let trusted_devices =
                crate::config::TrustedDevices::load(root.join("trusted-devices.json")).unwrap();
            let settings = crate::config::Settings {
                device_name: "Sender".into(),
                clipboard_sync: true,
                ..crate::config::Settings::default()
            };
            let config = AppConfig {
                config_dir: root.to_path_buf(),
                identity: crate::config::Identity {
                    id: Uuid::new_v4(),
                    name: "Sender".into(),
                    emoji: "📋".into(),
                    transfer_port: 42_490,
                },
                download_dir: root.join("downloads"),
                settings: settings.clone(),
                trusted_devices,
                paired_devices,
            };
            std::fs::write(
                root.join("settings.json"),
                serde_json::to_vec_pretty(&settings).unwrap(),
            )
            .unwrap();
            config
        }

        #[tokio::test]
        async fn clipboard_sync_delivers_to_online_peer_without_waiting_for_offline_peer() {
            use std::sync::atomic::{AtomicBool, AtomicUsize};
            use tokio::net::TcpListener;

            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-mixed-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let online_id = Uuid::new_v4();
            let offline_id = Uuid::new_v4();
            let (delivered_tx, mut delivered_rx) = mpsc::unbounded_channel();
            let (online_addr, online_server) = spawn_mock_clipboard_peer(
                online_id,
                "Online Mac",
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicUsize::new(0)),
                delivered_tx,
            )
            .await;

            // Half-open blackhole listener stalls probe for the full 900ms PROBE_TIMEOUT.
            let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let offline_addr = blackhole.local_addr().unwrap();
            let offline_server = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = blackhole.accept().await {
                    held.push(stream);
                }
            });

            let mut online_dev =
                crate::config::PairedDevice::new(online_id, "Online Mac".into(), "💻".into());
            online_dev.addr = Some(online_addr);
            config.paired_devices.add(online_dev).unwrap();

            let mut offline_dev =
                crate::config::PairedDevice::new(offline_id, "Offline PC".into(), "🖥️".into());
            offline_dev.addr = Some(offline_addr);
            config.paired_devices.add(offline_dev).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            let started = Instant::now();
            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "fast delivery".into(),
                })
                .unwrap();

            let received = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .expect("online peer must receive clipboard payload within 500ms")
                .unwrap();
            let elapsed = started.elapsed();

            assert_eq!(received, "fast delivery");
            assert!(
                elapsed < Duration::from_millis(500),
                "online peer delivery stalled behind offline peer: {elapsed:?}"
            );

            drop(event_tx);
            loop_handle.abort();
            online_server.abort();
            offline_server.abort();
            let _ = std::fs::remove_dir_all(root);
        }

        #[tokio::test]
        async fn pending_sync_retry_excludes_already_delivered_peers_from_reprobing() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            let _udp_guard = crate::discovery::tests::UDP_DISCOVERY_TEST_LOCK
                .lock()
                .await;
            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-retry-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let peer_a_id = Uuid::new_v4();
            let peer_b_id = Uuid::new_v4();
            let peer_a_probes = Arc::new(AtomicUsize::new(0));
            let peer_b_probes = Arc::new(AtomicUsize::new(0));
            let peer_b_online = Arc::new(AtomicBool::new(false));
            let (tx_a, mut rx_a) = mpsc::unbounded_channel();
            let (tx_b, mut rx_b) = mpsc::unbounded_channel();

            let (addr_a, server_a) = spawn_mock_clipboard_peer(
                peer_a_id,
                "Peer A",
                Arc::new(AtomicBool::new(true)),
                Arc::clone(&peer_a_probes),
                tx_a,
            )
            .await;
            let (addr_b, server_b) = spawn_mock_clipboard_peer(
                peer_b_id,
                "Peer B",
                Arc::clone(&peer_b_online),
                Arc::clone(&peer_b_probes),
                tx_b,
            )
            .await;

            let mut dev_a =
                crate::config::PairedDevice::new(peer_a_id, "Peer A".into(), "💻".into());
            dev_a.addr = Some(addr_a);
            config.paired_devices.add(dev_a).unwrap();

            let mut dev_b =
                crate::config::PairedDevice::new(peer_b_id, "Peer B".into(), "🖥️".into());
            dev_b.addr = Some(addr_b);
            config.paired_devices.add(dev_b).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "retry payload".into(),
                })
                .unwrap();

            // Peer A receives immediately on attempt 0.
            let got_a = tokio::time::timeout(Duration::from_millis(500), rx_a.recv())
                .await
                .expect("Peer A should receive immediately")
                .unwrap();
            assert_eq!(got_a, "retry payload");
            assert_eq!(peer_a_probes.load(Ordering::SeqCst), 1);

            // Bring Peer B online so PendingSync retry 1 delivers to Peer B.
            peer_b_online.store(true, Ordering::SeqCst);
            let got_b = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
                .await
                .expect("Peer B should receive on PendingSync retry")
                .unwrap();
            assert_eq!(got_b, "retry payload");

            assert_eq!(
                peer_a_probes.load(Ordering::SeqCst),
                1,
                "already-delivered Peer A must not be re-probed on PendingSync retries"
            );
            assert!(peer_b_probes.load(Ordering::SeqCst) >= 1);

            drop(event_tx);
            loop_handle.abort();
            server_a.abort();
            server_b.abort();
            let _ = std::fs::remove_dir_all(root);
        }

        #[tokio::test]
        async fn newer_clipboard_event_cancels_inflight_fallback_discovery() {
            use std::sync::atomic::{AtomicBool, AtomicUsize};
            use tokio::net::TcpListener;

            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-cancel-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let online_id = Uuid::new_v4();
            let offline_id = Uuid::new_v4();
            let (delivered_tx, mut delivered_rx) = mpsc::unbounded_channel();
            let (online_addr, online_server) = spawn_mock_clipboard_peer(
                online_id,
                "Online Mac",
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicUsize::new(0)),
                delivered_tx,
            )
            .await;

            let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let offline_addr = blackhole.local_addr().unwrap();
            let offline_server = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = blackhole.accept().await {
                    held.push(stream);
                }
            });

            let mut online_dev =
                crate::config::PairedDevice::new(online_id, "Online Mac".into(), "💻".into());
            online_dev.addr = Some(online_addr);
            config.paired_devices.add(online_dev).unwrap();

            let mut offline_dev =
                crate::config::PairedDevice::new(offline_id, "Offline PC".into(), "🖥️".into());
            offline_dev.addr = Some(offline_addr);
            config.paired_devices.add(offline_dev).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "first copy".into(),
                })
                .unwrap();
            let first = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first, "first copy");

            // While the offline peer's 900ms probe is still in flight, send a newer copy.
            let second_started = Instant::now();
            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "second copy".into(),
                })
                .unwrap();
            let second = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .expect("newer clipboard copy should supersede in-flight offline discovery")
                .unwrap();
            assert_eq!(second, "second copy");
            assert!(
                second_started.elapsed() < Duration::from_millis(500),
                "newer copy was blocked by previous offline discovery: {:?}",
                second_started.elapsed()
            );

            drop(event_tx);
            loop_handle.abort();
            online_server.abort();
            offline_server.abort();
            let _ = std::fs::remove_dir_all(root);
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
