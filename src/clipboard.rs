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
        feedback_started: bool,
        succeeded_peers: Vec<String>,
        last_failed_peers: Vec<String>,
    }

    impl PendingSync {
        fn new(event: LocalClipboardEvent, now: Instant) -> Self {
            Self {
                event,
                delivered: HashSet::new(),
                attempt: 0,
                created_at: now,
                next_retry_at: now,
                feedback_started: false,
                succeeded_peers: Vec::new(),
                last_failed_peers: Vec::new(),
            }
        }

        fn item_info(&self) -> (SyncItemKind, String) {
            match &self.event {
                LocalClipboardEvent::Text { .. } => (SyncItemKind::Text, "文本".to_owned()),
                LocalClipboardEvent::Files { paths } => {
                    (SyncItemKind::Files, format!("{} 个文件", paths.len()))
                }
            }
        }

        fn notify_attempt_started(&mut self, feedback: &FeedbackReporter, target_label: &str) {
            let (item_kind, item_label) = self.item_info();
            if !self.feedback_started {
                self.feedback_started = true;
                feedback.started(
                    SyncDirection::Outgoing,
                    item_kind,
                    format!("正在同步{item_label}至 {target_label}…"),
                );
            } else {
                feedback.progress(
                    SyncDirection::Outgoing,
                    item_kind,
                    format!("正在重试同步{item_label}至 {target_label}…"),
                );
            }
        }

        fn finish_attempt(
            &mut self,
            feedback: &FeedbackReporter,
            paired_ids: &HashSet<Uuid>,
            succeeded: Vec<String>,
            failed: Vec<String>,
            now: Instant,
        ) -> bool {
            let (item_kind, item_label) = self.item_info();
            self.succeeded_peers.extend(succeeded);
            let will_retry = self.schedule_next(paired_ids, now);
            if failed.is_empty() {
                let (_, summary) = outgoing_sync_outcome(&item_label, &self.succeeded_peers, &[]);
                feedback.succeeded(SyncDirection::Outgoing, item_kind, summary);
                self.feedback_started = false;
                self.succeeded_peers.clear();
                self.last_failed_peers.clear();
            } else {
                self.last_failed_peers = failed;
                if !will_retry {
                    let (_, summary) = outgoing_sync_outcome(
                        &item_label,
                        &self.succeeded_peers,
                        &self.last_failed_peers,
                    );
                    feedback.failed(SyncDirection::Outgoing, item_kind, summary);
                    self.feedback_started = false;
                }
            }
            will_retry
        }

        fn finish_without_targets(
            &mut self,
            feedback: &FeedbackReporter,
            paired_ids: &HashSet<Uuid>,
            now: Instant,
        ) -> bool {
            let will_retry = self.schedule_next(paired_ids, now);
            if !will_retry && self.feedback_started {
                let (item_kind, item_label) = self.item_info();
                let summary = if self.last_failed_peers.is_empty() {
                    format!("同步{item_label}失败：目标设备离线")
                } else {
                    outgoing_sync_outcome(
                        &item_label,
                        &self.succeeded_peers,
                        &self.last_failed_peers,
                    )
                    .1
                };
                feedback.failed(SyncDirection::Outgoing, item_kind, summary);
                self.feedback_started = false;
            }
            will_retry
        }

        fn cancel_feedback(&mut self, feedback: &FeedbackReporter, reason: &str) {
            if self.feedback_started {
                let (item_kind, _) = self.item_info();
                feedback.failed(SyncDirection::Outgoing, item_kind, reason);
                self.feedback_started = false;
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
            let mut pending: Option<PendingSync> = None;
            loop {
                if let Some(current) = pending.as_mut() {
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
                            let inherited_active = current.feedback_started;
                            let mut next = PendingSync::new(event, Instant::now());
                            next.feedback_started = inherited_active;
                            pending = Some(next);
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
                            current.cancel_feedback(&feedback, "同步失败：读取设置出错");
                            pending = None;
                        }
                        continue;
                    }
                    Err(error) => {
                        eprintln!("读取剪贴板设置任务异常退出: {error:#}");
                        if let Some(current) = pending.as_mut()
                            && !current.schedule_next(&HashSet::new(), Instant::now())
                        {
                            current.cancel_feedback(&feedback, "同步失败：读取设置出错");
                            pending = None;
                        }
                        continue;
                    }
                };
                config = refreshed;
                if !config.settings.clipboard_sync || paired_ids.is_empty() {
                    if let Some(mut current) = pending.take() {
                        current.cancel_feedback(&feedback, "剪贴板同步已关闭");
                    }
                    continue;
                }
                let Some(current) = pending.as_mut() else {
                    continue;
                };
                let (item_kind, _) = current.item_info();
                let fallback_duration = match last_udp_fallback {
                    Some(at) if at.elapsed() < UDP_FALLBACK_COOLDOWN => Duration::ZERO,
                    _ => Duration::from_millis(1400),
                };
                let discovery = Discovery::new(&config);
                let peers = match discovery.paired_peers(fallback_duration).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        eprintln!("自动同步剪贴板时发现设备失败: {error:#}");
                        if !current.schedule_next(&paired_ids, Instant::now()) {
                            current.feedback_started = false;
                            pending = None;
                            feedback.failed(
                                SyncDirection::Outgoing,
                                item_kind,
                                "同步失败：发现设备出错",
                            );
                        }
                        continue;
                    }
                };
                if !fallback_duration.is_zero() && peers.len() < paired_ids.len() {
                    last_udp_fallback = Some(Instant::now());
                }
                let mut targets = Vec::new();
                for peer in peers {
                    if !paired_ids.contains(&peer.id) || current.delivered.contains(&peer.id) {
                        continue;
                    }
                    if !peer.paired || !peer.clipboard_sync {
                        // Peer is reachable and explicitly not configured for mutual sync.
                        current.delivered.insert(peer.id);
                        continue;
                    }
                    targets.push(peer);
                }
                if targets.is_empty() {
                    if !current.finish_without_targets(&feedback, &paired_ids, Instant::now()) {
                        pending = None;
                    }
                    continue;
                }
                let target_label = if targets.len() == 1 {
                    targets[0].name.clone()
                } else {
                    format!("{} 台设备", targets.len())
                };
                current.notify_attempt_started(&feedback, &target_label);

                let mut sends = tokio::task::JoinSet::new();
                for peer in targets {
                    let identity = config.identity.clone();
                    let event = current.event.clone();
                    sends.spawn(async move {
                        let peer_id = peer.id;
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
                        (peer_id, peer_name, result)
                    });
                }
                // Don't run overlapping sessions for repeated clipboard changes.
                let mut succeeded = Vec::new();
                let mut failed = Vec::new();
                while let Some(joined) = sends.join_next().await {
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
                }
                if !current.finish_attempt(
                    &feedback,
                    &paired_ids,
                    succeeded,
                    failed,
                    Instant::now(),
                ) {
                    pending = None;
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

        #[test]
        fn pending_sync_retries_emit_progress_and_single_terminal_feedback() {
            use crate::feedback::{FeedbackListener, SyncEventKind};

            let listener = FeedbackListener::bind().unwrap();
            let reporter = FeedbackReporter::for_target(
                std::net::SocketAddr::from(([127, 0, 0, 1], listener.port())),
                listener.token().to_owned(),
            );
            let (tx, rx) = std::sync::mpsc::channel();
            listener.spawn(move |event| {
                let _ = tx.send(event);
            });

            let now = Instant::now();
            let peer_a = Uuid::new_v4();
            let paired = HashSet::from([peer_a]);

            // Scenario 1: transient failure on attempt 0, recovery on attempt 1 ->
            // Started -> Progress -> Succeeded (no spurious Failed event).
            let mut recovering = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "recovering".into(),
                },
                now,
            );
            recovering.notify_attempt_started(&reporter, "Mac");
            assert!(recovering.finish_attempt(&reporter, &paired, vec![], vec!["Mac".into()], now));
            recovering.notify_attempt_started(&reporter, "Mac");
            recovering.delivered.insert(peer_a);
            assert!(!recovering.finish_attempt(
                &reporter,
                &paired,
                vec!["Mac".into()],
                vec![],
                now + Duration::from_secs(1),
            ));

            let mut events = Vec::new();
            for _ in 0..3 {
                events.push(rx.recv_timeout(Duration::from_secs(2)).unwrap());
            }
            assert_eq!(events[0].kind, SyncEventKind::Started);
            assert_eq!(events[1].kind, SyncEventKind::Progress);
            assert_eq!(events[2].kind, SyncEventKind::Succeeded);
            assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

            // Scenario 2: repeated failures until exhausted ->
            // Started -> Progress...(x4) -> single Failed event (no duplicate failures).
            let mut failing = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "exhausted".into(),
                },
                now,
            );
            for attempt in 0..SYNC_MAX_ATTEMPTS {
                failing.notify_attempt_started(&reporter, "PC");
                let will_retry =
                    failing.finish_attempt(&reporter, &paired, vec![], vec!["PC".into()], now);
                assert_eq!(will_retry, attempt + 1 < SYNC_MAX_ATTEMPTS);
            }

            let mut fail_events = Vec::new();
            for _ in 0..(SYNC_MAX_ATTEMPTS + 1) {
                fail_events.push(rx.recv_timeout(Duration::from_secs(2)).unwrap());
            }
            assert_eq!(fail_events[0].kind, SyncEventKind::Started);
            assert!(
                fail_events[1..SYNC_MAX_ATTEMPTS as usize]
                    .iter()
                    .all(|e| e.kind == SyncEventKind::Progress)
            );
            assert_eq!(
                fail_events[SYNC_MAX_ATTEMPTS as usize].kind,
                SyncEventKind::Failed
            );
            assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());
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
