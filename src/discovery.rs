use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{Arc, Mutex, MutexGuard, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, time};
use uuid::Uuid;

use crate::{
    config::{AppConfig, Identity, PairedDevices},
    protocol::{
        Announcement, DISCOVERY_GROUP, DISCOVERY_MAGIC, DISCOVERY_PORT, PROTOCOL_VERSION, Platform,
        Pong,
    },
    transfer::{backoff_delay, probe, probe_with_timeout},
};

const ANNOUNCER_RETRY_BASE: Duration = Duration::from_secs(1);
const ANNOUNCER_RETRY_MAX: Duration = Duration::from_secs(15);
const SLEEP_WAKE_THRESHOLD: Duration = Duration::from_secs(5);
const MAX_MULTICAST_ERRORS: u32 = 3;
const MAINTAIN_RETRY_BASE: Duration = Duration::from_secs(2);
const MAINTAIN_NORMAL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Peer {
    pub id: Uuid,
    pub name: String,
    pub emoji: String,
    pub platform: Platform,
    pub addr: SocketAddr,
    pub paired: bool,
    pub legacy: bool,
    pub clipboard_sync: bool,
}

impl Peer {
    fn verified(mut self, pong: Pong, advertised: bool) -> Option<Self> {
        if !pong.receiver_id.map_or(advertised, |id| id == self.id) {
            return None;
        }
        if let Some(name) = pong.name {
            self.name = name;
        }
        if let Some(emoji) = pong.emoji {
            self.emoji = emoji;
        }
        // Old v4 pongs only confirm manual transfer support. A broadcast
        // is not consent to receive automatically copied files.
        self.legacy = pong.receiver_id.is_none();
        self.platform = pong.platform;
        self.paired = !self.legacy && pong.paired == Some(true);
        self.clipboard_sync = !self.legacy && pong.clipboard_sync == Some(true);
        Some(self)
    }
}

#[derive(Clone)]
pub struct Discovery {
    identity: Identity,
    paired_devices: PairedDevices,
}

impl Discovery {
    pub fn new(config: &AppConfig) -> Self {
        Self {
            identity: config.identity.clone(),
            paired_devices: config.paired_devices.clone(),
        }
    }

    pub async fn run_announcer(&self) {
        let mut failures = 0_u32;
        loop {
            match self.announce().await {
                Ok(()) => {
                    // Socket recreated cleanly after a network change or sleep/wake.
                    failures = 0;
                    time::sleep(Duration::from_millis(250)).await;
                }
                Err(error) => {
                    let delay = backoff_delay(failures, ANNOUNCER_RETRY_BASE, ANNOUNCER_RETRY_MAX);
                    failures = failures.saturating_add(1);
                    eprintln!(
                        "设备发现暂不可用，{} 秒后重新创建广播套接字: {error:#}",
                        delay.as_secs()
                    );
                    time::sleep(delay).await;
                }
            }
        }
    }

    async fn announce(&self) -> Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .context("绑定发现广播套接字失败")?;
        socket.set_broadcast(true)?;
        socket.set_multicast_ttl_v4(1)?;
        let last_lan_ip = crate::phone::lan_ip().ok();
        let mut multicast_errors = 0_u32;
        let multicast_target: SocketAddr = format!("{DISCOVERY_GROUP}:{DISCOVERY_PORT}").parse()?;
        let broadcast_target =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, DISCOVERY_PORT));
        loop {
            let tick_started = Instant::now();
            let connected_devices = match self.paired_devices.list() {
                Ok(devices) => devices.into_iter().map(|device| device.id).collect(),
                Err(error) => {
                    eprintln!("读取已连接设备列表失败，将在下次广播时重试: {error:#}");
                    Vec::new()
                }
            };
            let payload = serde_json::to_vec(&Announcement {
                magic: DISCOVERY_MAGIC.into(),
                version: PROTOCOL_VERSION,
                id: self.identity.id,
                name: self.identity.name.clone(),
                emoji: self.identity.emoji.clone(),
                transfer_port: self.identity.transfer_port,
                connected_devices,
            })?;
            let multicast = socket.send_to(&payload, multicast_target).await;
            let broadcast = socket.send_to(&payload, broadcast_target).await;
            match (&multicast, &broadcast) {
                (Err(m), Err(b)) => anyhow::bail!("组播: {m}; 广播: {b}"),
                (Err(_), Ok(_)) => {
                    multicast_errors += 1;
                    if multicast_errors >= MAX_MULTICAST_ERRORS {
                        return Ok(());
                    }
                }
                (Ok(_), _) => multicast_errors = 0,
            }
            time::sleep(Duration::from_secs(1)).await;
            let current_lan_ip = crate::phone::lan_ip().ok();
            if current_lan_ip != last_lan_ip || tick_started.elapsed() > SLEEP_WAKE_THRESHOLD {
                return Ok(());
            }
        }
    }

    /// A broadcast is a hint, not evidence that the file port is usable. Try
    /// all advertised interfaces and any saved address concurrently. A cached
    /// address alone is never sufficient: DHCP may have reassigned it.
    pub async fn peers(&self, duration: Duration) -> Result<Vec<Peer>> {
        self.scan(duration, false).await
    }

    /// Fast discovery for paired devices: probe saved addresses concurrently first,
    /// and only fall back to UDP multicast/broadcast when a paired device has no
    /// saved address or did not respond at its last known address.
    pub async fn paired_peers(&self, fallback_duration: Duration) -> Result<Vec<Peer>> {
        let store = self.paired_devices.clone();
        let paired = tokio::task::spawn_blocking(move || store.list())
            .await
            .context("读取配对设备列表任务异常退出")??;
        if paired.is_empty() {
            return Ok(Vec::new());
        }

        let loopback_only = crate::config::loopback_only();
        let mut probed_addrs = HashSet::new();
        let mut checks = tokio::task::JoinSet::new();
        for device in &paired {
            if device.id == self.identity.id || device.id.is_nil() {
                continue;
            }
            let Some(addr) = device.addr else {
                continue;
            };
            if addr.port() == 0 || (loopback_only && !addr.ip().is_loopback()) {
                continue;
            }
            probed_addrs.insert((device.id, addr));
            let peer = Peer {
                id: device.id,
                name: device.name.clone(),
                emoji: device.emoji.clone(),
                platform: Platform::Other,
                addr,
                paired: false,
                legacy: false,
                clipboard_sync: false,
            };
            let sender = self.identity.clone();
            checks.spawn(async move {
                let pong = probe(peer.addr, &sender).await.ok()?;
                peer.verified(pong, false)
            });
        }

        let mut reachable = HashMap::new();
        while let Some(result) = checks.join_next().await {
            if let Ok(Some(peer)) = result {
                reachable.insert(peer.id, peer);
            }
        }

        let missing_ids: HashSet<Uuid> = paired
            .iter()
            .filter(|device| {
                device.id != self.identity.id
                    && !device.id.is_nil()
                    && !reachable.contains_key(&device.id)
            })
            .map(|device| device.id)
            .collect();

        if !missing_ids.is_empty() && !fallback_duration.is_zero() && !loopback_only {
            match Self::listen_until(fallback_duration, Some(&missing_ids)).await {
                Ok(candidates) => {
                    let mut fallback_checks = tokio::task::JoinSet::new();
                    for peer in candidates {
                        if !missing_ids.contains(&peer.id)
                            || peer.addr.port() == 0
                            || probed_addrs.contains(&(peer.id, peer.addr))
                        {
                            continue;
                        }
                        let sender = self.identity.clone();
                        fallback_checks.spawn(async move {
                            let pong = probe(peer.addr, &sender).await.ok()?;
                            peer.verified(pong, true)
                        });
                    }
                    while let Some(result) = fallback_checks.join_next().await {
                        if let Ok(Some(peer)) = result {
                            reachable.insert(peer.id, peer);
                        }
                    }
                }
                Err(error) => {
                    if reachable.is_empty() && probed_addrs.is_empty() {
                        return Err(error);
                    }
                    eprintln!("局域网发现失败，继续使用已验证地址: {error:#}");
                }
            }
        }

        let mut peers: Vec<_> = reachable.into_values().collect();
        let updates: Vec<(Uuid, SocketAddr)> = peers
            .iter()
            .filter(|peer| peer.paired && paired.iter().any(|d| d.id == peer.id))
            .map(|peer| (peer.id, peer.addr))
            .collect();
        if !updates.is_empty() {
            let store = self.paired_devices.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for (id, addr) in updates {
                    if let Err(error) = store.remember_address(id, addr) {
                        eprintln!("保存已验证设备地址失败: {error:#}");
                    }
                }
            })
            .await;
        }
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(peers)
    }

    // Refresh addresses even when no panel is open and nothing is being copied.
    // Never extend the lease of a missing or one-sided link.
    pub async fn maintain_pairs(&self) {
        let mut failures = 0_u32;
        loop {
            let store = self.paired_devices.clone();
            let expected_pairs =
                tokio::task::spawn_blocking(move || store.list().map(|list| list.len()))
                    .await
                    .ok()
                    .and_then(|res| res.ok())
                    .unwrap_or(0);
            let delay = match self.paired_peers(Duration::from_millis(1400)).await {
                Ok(peers) if expected_pairs == 0 || peers.len() >= expected_pairs => {
                    failures = 0;
                    MAINTAIN_NORMAL_INTERVAL
                }
                Ok(_) => {
                    let delay =
                        backoff_delay(failures, MAINTAIN_RETRY_BASE, MAINTAIN_NORMAL_INTERVAL);
                    failures = failures.saturating_add(1);
                    delay
                }
                Err(error) => {
                    eprintln!("刷新配对设备失败: {error:#}");
                    let delay =
                        backoff_delay(failures, MAINTAIN_RETRY_BASE, MAINTAIN_NORMAL_INTERVAL);
                    failures = failures.saturating_add(1);
                    delay
                }
            };
            time::sleep(delay).await;
        }
    }

    async fn scan(&self, duration: Duration, only_paired: bool) -> Result<Vec<Peer>> {
        self.scan_with_extras(duration, only_paired, &[], Duration::from_millis(900))
            .await
    }

    async fn scan_with_extras(
        &self,
        duration: Duration,
        only_paired: bool,
        extras: &[Peer],
        probe_timeout: Duration,
    ) -> Result<Vec<Peer>> {
        let paired = self.paired_devices.list()?;
        if only_paired && paired.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = if duration.is_zero() || crate::config::loopback_only() {
            Vec::new()
        } else {
            match Self::listen(duration).await {
                Ok(peers) => peers,
                Err(error) if paired.iter().any(|d| d.addr.is_some()) || !extras.is_empty() => {
                    eprintln!("局域网发现失败，检查已保存的地址: {error:#}");
                    Vec::new()
                }
                Err(error) => return Err(error),
            }
        };
        let live_count = candidates.len();
        for device in &paired {
            if let Some(addr) = device.addr
                && !candidates
                    .iter()
                    .any(|p| p.id == device.id && p.addr == addr)
            {
                candidates.push(Peer {
                    id: device.id,
                    name: device.name.clone(),
                    emoji: device.emoji.clone(),
                    platform: Platform::Other,
                    addr,
                    paired: false,
                    legacy: false,
                    clipboard_sync: false,
                });
            }
        }
        for extra in extras {
            if !candidates
                .iter()
                .any(|p| p.id == extra.id && p.addr == extra.addr)
            {
                candidates.push(extra.clone());
            }
        }
        let mut checks = tokio::task::JoinSet::new();
        for (index, peer) in candidates.into_iter().enumerate() {
            if peer.id == self.identity.id
                || peer.id.is_nil()
                || peer.addr.port() == 0
                || (only_paired && !paired.iter().any(|d| d.id == peer.id))
                || (crate::config::loopback_only() && !peer.addr.ip().is_loopback())
            {
                continue;
            }
            let sender = self.identity.clone();
            checks.spawn(async move {
                let pong = probe_with_timeout(peer.addr, &sender, probe_timeout)
                    .await
                    .ok()?;
                let advertised = index < live_count;
                Some((peer.verified(pong, advertised)?, advertised))
            });
        }
        let mut reachable = HashMap::new();
        while let Some(result) = checks.join_next().await {
            if let Ok(Some((peer, advertised))) = result {
                if advertised {
                    reachable.insert(peer.id, peer);
                } else {
                    reachable.entry(peer.id).or_insert(peer);
                }
            }
        }
        let mut peers: Vec<_> = reachable.into_values().collect();
        for peer in &peers {
            if peer.paired
                && paired.iter().any(|d| d.id == peer.id)
                && let Err(error) = self.paired_devices.remember_address(peer.id, peer.addr)
            {
                eprintln!("保存已验证设备地址失败: {error:#}");
            }
        }
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(peers)
    }

    async fn listen(duration: Duration) -> Result<Vec<Peer>> {
        Self::listen_until(duration, None).await
    }

    async fn listen_until(
        duration: Duration,
        target_ids: Option<&HashSet<Uuid>>,
    ) -> Result<Vec<Peer>> {
        let group: Ipv4Addr = DISCOVERY_GROUP.parse()?;
        let socket = multicast_listener(group)?;
        let mut buffer = [0_u8; 2048];
        let deadline = Instant::now() + duration;
        let mut peers = HashMap::new();
        let mut matched_targets = HashSet::new();

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let result = time::timeout(remaining, socket.recv_from(&mut buffer)).await;
            let Ok(Ok((length, source))) = result else {
                break;
            };
            let Ok(announcement) = serde_json::from_slice::<Announcement>(&buffer[..length]) else {
                continue;
            };
            if announcement.magic != DISCOVERY_MAGIC || announcement.version != PROTOCOL_VERSION {
                continue;
            }
            if peers.len() >= 128 {
                break;
            }
            let id = announcement.id;
            peers.insert(
                (id, source.ip()),
                Peer {
                    id,
                    name: announcement.name,
                    emoji: announcement.emoji,
                    platform: Platform::Other,
                    addr: SocketAddr::new(source.ip(), announcement.transfer_port),
                    paired: false,
                    legacy: false,
                    clipboard_sync: false,
                },
            );
            if let Some(targets) = target_ids
                && targets.contains(&id)
            {
                matched_targets.insert(id);
                if matched_targets.len() == targets.len() {
                    break;
                }
            }
        }

        Ok(peers.into_values().collect())
    }
}

fn multicast_listener(group: Ipv4Addr) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT).into())?;
    if let Err(error) = socket.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED) {
        eprintln!("加入设备发现组播失败，将仅使用局域网广播: {error}");
    }
    if let Ok(IpAddr::V4(lan_v4)) = crate::phone::lan_ip()
        && !lan_v4.is_loopback()
        && !lan_v4.is_unspecified()
    {
        let _ = socket.join_multicast_v4(&group, &lan_v4);
    }
    socket.set_nonblocking(true)?;
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).context("创建异步发现套接字失败")
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct HeartbeatConfig {
    pub scan_window: Duration,
    pub poll_interval: Duration,
    pub probe_timeout: Duration,
    pub max_missed_heartbeats: u32,
    pub offline_timeout: Duration,
    pub reconnect_backoff_base: Duration,
    pub reconnect_backoff_max: Duration,
    pub stale_retention: Duration,
}

impl Default for HeartbeatConfig {
    fn default() -> Self {
        Self {
            scan_window: Duration::from_millis(1250),
            poll_interval: if crate::config::loopback_only() {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(100)
            },
            probe_timeout: Duration::from_millis(900),
            max_missed_heartbeats: 3,
            offline_timeout: Duration::from_secs(8),
            reconnect_backoff_base: Duration::from_secs(1),
            reconnect_backoff_max: Duration::from_secs(15),
            stale_retention: Duration::from_secs(60),
        }
    }
}

/// Shared by the settings and picker processes. Only keep a device online
/// while there is recent evidence its receiver is responding.
#[derive(Clone)]
pub struct Nearby {
    inner: Arc<NearbyInner>,
}

struct NearbyInner {
    state: Mutex<NearbyState>,
    discovery: Discovery,
    heartbeat: HeartbeatConfig,
}

#[derive(Default)]
struct NearbyState {
    seen: HashMap<Uuid, PeerEntry>,
    direct: Option<SocketAddr>,
}

struct PeerEntry {
    peer: Peer,
    last_seen: Instant,
    online: bool,
    missed_heartbeats: u32,
    reconnect_attempts: u32,
    next_probe_at: Instant,
}

impl Nearby {
    pub fn start(config: &AppConfig) -> Self {
        Self::start_with_config(config, HeartbeatConfig::default())
    }

    pub(crate) fn start_with_config(config: &AppConfig, heartbeat: HeartbeatConfig) -> Self {
        let inner = Arc::new(NearbyInner {
            state: Mutex::new(NearbyState::default()),
            discovery: Discovery::new(config),
            heartbeat,
        });
        let weak: Weak<NearbyInner> = Arc::downgrade(&inner);
        tokio::spawn(async move {
            let mut scan_failures = 0_u32;
            while let Some(inner) = weak.upgrade() {
                let now = Instant::now();
                let (extras, probed_ids, direct) = {
                    let state = inner.lock();
                    let mut extras = Vec::new();
                    let mut probed_ids = HashSet::new();
                    for (id, entry) in &state.seen {
                        if now >= entry.next_probe_at {
                            extras.push(entry.peer.clone());
                            probed_ids.insert(*id);
                        }
                    }
                    (extras, probed_ids, state.direct)
                };
                let mut peers = match inner
                    .discovery
                    .scan_with_extras(
                        inner.heartbeat.scan_window,
                        false,
                        &extras,
                        inner.heartbeat.probe_timeout,
                    )
                    .await
                {
                    Ok(peers) => {
                        scan_failures = 0;
                        peers
                    }
                    Err(error) => {
                        eprintln!("设备发现失败: {error:#}");
                        let delay = backoff_delay(
                            scan_failures,
                            inner.heartbeat.reconnect_backoff_base,
                            inner.heartbeat.reconnect_backoff_max,
                        );
                        scan_failures = scan_failures.saturating_add(1);
                        time::sleep(delay).await;
                        Vec::new()
                    }
                };
                if let Some(addr) = direct
                    && !peers.iter().any(|p| p.addr == addr)
                    && let Ok(peer) = direct_peer_with_timeout(
                        addr,
                        &inner.discovery.identity,
                        inner.heartbeat.probe_timeout,
                    )
                    .await
                {
                    peers.push(peer);
                }
                {
                    let finished = Instant::now();
                    let reached_ids: HashSet<Uuid> = peers.iter().map(|p| p.id).collect();
                    let mut state = inner.lock();
                    for peer in peers {
                        state.seen.insert(
                            peer.id,
                            PeerEntry {
                                peer,
                                last_seen: finished,
                                online: true,
                                missed_heartbeats: 0,
                                reconnect_attempts: 0,
                                next_probe_at: finished,
                            },
                        );
                    }
                    for (id, entry) in state.seen.iter_mut() {
                        if reached_ids.contains(id) || !probed_ids.contains(id) {
                            continue;
                        }
                        entry.missed_heartbeats = entry.missed_heartbeats.saturating_add(1);
                        if entry.online
                            && (entry.missed_heartbeats >= inner.heartbeat.max_missed_heartbeats
                                || entry.last_seen.elapsed() >= inner.heartbeat.offline_timeout)
                        {
                            entry.online = false;
                            entry.reconnect_attempts = 0;
                        }
                        if !entry.online {
                            let delay = backoff_delay(
                                entry.reconnect_attempts,
                                inner.heartbeat.reconnect_backoff_base,
                                inner.heartbeat.reconnect_backoff_max,
                            );
                            entry.reconnect_attempts = entry.reconnect_attempts.saturating_add(1);
                            entry.next_probe_at = finished + delay;
                        }
                    }
                    state.seen.retain(|_, entry| {
                        entry.online || entry.last_seen.elapsed() < inner.heartbeat.stale_retention
                    });
                }
                let poll_interval = inner.heartbeat.poll_interval;
                drop(inner);
                time::sleep(poll_interval).await;
            }
        });
        Self { inner }
    }

    pub fn devices(&self) -> Vec<(Peer, bool)> {
        self.inner
            .lock()
            .seen
            .values()
            .map(|entry| (entry.peer.clone(), entry.online))
            .collect()
    }

    pub fn confirm_link(&self, id: Uuid) {
        if let Some(entry) = self.inner.lock().seen.get_mut(&id) {
            entry.peer.paired = true;
        }
    }

    pub async fn online(&self, id: Uuid) -> Result<Peer> {
        let peer = self
            .inner
            .lock()
            .seen
            .get(&id)
            .filter(|entry| entry.online)
            .map(|entry| entry.peer.clone())
            .context("设备已离线")?;
        let timeout = self.inner.heartbeat.probe_timeout;
        let pong =
            match probe_with_timeout(peer.addr, &self.inner.discovery.identity, timeout).await {
                Ok(pong) => pong,
                Err(_) => {
                    time::sleep(Duration::from_millis(150)).await;
                    probe_with_timeout(peer.addr, &self.inner.discovery.identity, timeout)
                        .await
                        .context("设备已离线或服务无响应")?
                }
            };
        let legacy = peer.legacy;
        peer.verified(pong, legacy)
            .context("设备地址已变化，请重新查找")
    }

    pub async fn locate(&self, address: &str) -> Result<(Uuid, String)> {
        let address = match address.parse::<Ipv4Addr>() {
            Ok(ip) => SocketAddrV4::new(ip, crate::protocol::TRANSFER_PORT),
            Err(_) => address
                .parse::<SocketAddrV4>()
                .context("请输入局域网 IPv4 地址，可附带端口")?,
        };
        let ip = address.ip();
        if crate::config::loopback_only() && !ip.is_loopback() {
            anyhow::bail!("当前只允许本机连接");
        }
        if address.port() == 0 || !(ip.is_private() || ip.is_link_local() || ip.is_loopback()) {
            anyhow::bail!("请输入有效的局域网地址和端口");
        }
        let peer = direct_peer_with_timeout(
            address.into(),
            &self.inner.discovery.identity,
            self.inner.heartbeat.probe_timeout,
        )
        .await?;
        if peer.paired {
            self.inner
                .discovery
                .paired_devices
                .remember_address(peer.id, peer.addr)?;
        }
        let found = (peer.id, peer.name.clone());
        let now = Instant::now();
        let mut state = self.inner.lock();
        state.direct = Some(peer.addr);
        state.seen.insert(
            peer.id,
            PeerEntry {
                peer,
                last_seen: now,
                online: true,
                missed_heartbeats: 0,
                reconnect_attempts: 0,
                next_probe_at: now,
            },
        );
        Ok(found)
    }
}

impl NearbyInner {
    fn lock(&self) -> MutexGuard<'_, NearbyState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

async fn direct_peer_with_timeout(
    addr: SocketAddr,
    identity: &Identity,
    timeout: Duration,
) -> Result<Peer> {
    let pong = probe_with_timeout(addr, identity, timeout)
        .await
        .context("对方文件服务无响应，请检查地址和防火墙")?;
    let id = pong
        .receiver_id
        .context("对方版本不支持按 IP 查找，请先更新")?;
    if id == identity.id || id.is_nil() {
        anyhow::bail!("请输入另一台设备的地址");
    }
    Ok(Peer {
        id,
        name: pong.name.unwrap_or_else(|| addr.to_string()),
        platform: pong.platform,
        emoji: pong
            .emoji
            .unwrap_or_else(crate::protocol::default_device_emoji),
        addr,
        legacy: false,
        paired: pong.paired == Some(true),
        clipboard_sync: pong.clipboard_sync == Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_pong_cannot_confirm_a_cache_entry_or_authorize_automatic_sends() {
        let peer = Peer {
            id: Uuid::new_v4(),
            name: "Older device".to_owned(),
            emoji: "📁".to_owned(),
            platform: Platform::Other,
            addr: SocketAddr::from(([127, 0, 0, 1], 42490)),
            paired: true,
            legacy: false,
            clipboard_sync: true,
        };
        let pong: Pong = serde_json::from_str(r#"{"ok":true,"message":"pong"}"#).unwrap();
        assert!(peer.clone().verified(pong.clone(), false).is_none());
        let advertised = peer.verified(pong, true).unwrap();
        assert!(advertised.legacy);
        assert_eq!(advertised.platform, Platform::Other);
        assert!(!advertised.paired && !advertised.clipboard_sync);
    }

    #[tokio::test]
    async fn heartbeat_detects_half_open_disconnect_and_auto_reconnects() {
        use std::sync::atomic::{AtomicU8, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // 0 = healthy pong, 1 = half-open blackhole (accepts TCP, never replies)
        let mode = Arc::new(AtomicU8::new(0));
        let peer_id = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let server_mode = Arc::clone(&mode);
        let server = tokio::spawn(async move {
            let mut held_sockets = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let current_mode = server_mode.load(Ordering::SeqCst);
                if current_mode == 1 {
                    // Simulate half-open connection: keep socket open without replying.
                    held_sockets.push(stream);
                    continue;
                }
                let Ok(len) = stream.read_u32().await else {
                    continue;
                };
                let mut buf = vec![0_u8; len as usize];
                if stream.read_exact(&mut buf).await.is_err() {
                    continue;
                }
                let pong = serde_json::to_vec(&Pong {
                    ok: true,
                    message: "pong".into(),
                    receiver_id: Some(peer_id),
                    name: Some("Mock Peer".into()),
                    emoji: Some("💻".into()),
                    platform: Platform::Other,
                    process_id: None,
                    paired: Some(false),
                    clipboard_sync: Some(false),
                })
                .unwrap();
                let _ = stream.write_u32(pong.len() as u32).await;
                let _ = stream.write_all(&pong).await;
            }
        });

        let root = std::env::temp_dir().join(format!("clip-it-heartbeat-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let config = AppConfig {
            config_dir: root.clone(),
            identity: Identity {
                id: Uuid::new_v4(),
                name: "Local".into(),
                emoji: "📋".into(),
                transfer_port: 42_490,
            },
            download_dir: root.join("downloads"),
            settings: crate::config::Settings::default(),
            trusted_devices: crate::config::TrustedDevices::load(root.join("trusted-devices.json"))
                .unwrap(),
            paired_devices: PairedDevices::load(root.join("paired-devices.json")).unwrap(),
        };

        let nearby = Nearby::start_with_config(
            &config,
            HeartbeatConfig {
                scan_window: Duration::ZERO,
                poll_interval: Duration::from_millis(25),
                probe_timeout: Duration::from_millis(80),
                max_missed_heartbeats: 2,
                offline_timeout: Duration::from_secs(5),
                reconnect_backoff_base: Duration::from_millis(40),
                reconnect_backoff_max: Duration::from_millis(120),
                stale_retention: Duration::from_secs(10),
            },
        );

        let (found_id, _) = nearby.locate(&peer_addr.to_string()).await.unwrap();
        assert_eq!(found_id, peer_id);
        assert!(
            nearby
                .devices()
                .iter()
                .any(|(p, online)| p.id == peer_id && *online)
        );

        // Switch peer into half-open blackhole mode; heartbeat should time out and mark offline.
        mode.store(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if nearby
                .devices()
                .iter()
                .any(|(p, online)| p.id == peer_id && !*online)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "half-open peer was not marked offline after heartbeat timeout"
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        // Restore peer responses; Nearby should auto-reconnect without user action.
        mode.store(0, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if nearby
                .devices()
                .iter()
                .any(|(p, online)| p.id == peer_id && *online)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "recovered peer did not auto-reconnect"
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        // Dropping Nearby must allow the Weak-backed monitor task to exit cleanly.
        let weak = Arc::downgrade(&nearby.inner);
        drop(nearby);
        let deadline = Instant::now() + Duration::from_secs(2);
        while weak.strong_count() > 0 {
            assert!(
                Instant::now() < deadline,
                "Nearby background task leaked after drop"
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn paired_peers_resolves_cached_device_without_udp_wait() {
        let root = std::env::temp_dir().join(format!("clip-it-discovery-test-{}", Uuid::new_v4()));
        let sender_dir = root.join("sender");
        let receiver_dir = root.join("receiver");
        std::fs::create_dir_all(&sender_dir).unwrap();
        std::fs::create_dir_all(&receiver_dir).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let sender_identity = Identity {
            id: Uuid::new_v4(),
            name: "Sender".into(),
            emoji: "💻".into(),
            transfer_port: 42_490,
        };
        let receiver_identity = Identity {
            id: Uuid::new_v4(),
            name: "Receiver".into(),
            emoji: "🖥️".into(),
            transfer_port: addr.port(),
        };

        let receiver_paired =
            PairedDevices::load(receiver_dir.join("paired-devices.json")).unwrap();
        receiver_paired
            .add(crate::config::PairedDevice::new(
                sender_identity.id,
                sender_identity.name.clone(),
                sender_identity.emoji.clone(),
            ))
            .unwrap();

        let receiver_config = AppConfig {
            config_dir: receiver_dir.clone(),
            identity: receiver_identity.clone(),
            download_dir: root.join("incoming"),
            settings: crate::config::Settings {
                clipboard_sync: true,
                ..crate::config::Settings::default()
            },
            trusted_devices: crate::config::TrustedDevices::load(
                receiver_dir.join("trusted-devices.json"),
            )
            .unwrap(),
            paired_devices: receiver_paired,
        };
        let registry = crate::transfer::TransferRegistry::default();
        let server = tokio::spawn(async move {
            let _ = crate::transfer::receive_loop(
                &listener,
                &registry,
                receiver_config,
                crate::config::ReceivePolicy::TrustedOnly,
                crate::clipboard::ClipboardBridge::new(),
                crate::feedback::FeedbackReporter::default(),
            )
            .await;
        });

        let sender_paired = PairedDevices::load(sender_dir.join("paired-devices.json")).unwrap();
        let mut device = crate::config::PairedDevice::new(
            receiver_identity.id,
            receiver_identity.name.clone(),
            receiver_identity.emoji.clone(),
        );
        device.addr = Some(addr);
        sender_paired.add(device).unwrap();

        let discovery = Discovery {
            identity: sender_identity,
            paired_devices: sender_paired.clone(),
        };
        let started = Instant::now();
        let peers = discovery
            .paired_peers(Duration::from_millis(1400))
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].id, receiver_identity.id);
        assert!(peers[0].paired);
        assert!(peers[0].clipboard_sync);
        assert!(
            elapsed < Duration::from_millis(500),
            "cached paired discovery should skip 1.4s UDP wait, took {elapsed:?}"
        );

        // Verify mismatched receiver UUID at the same address is still rejected.
        sender_paired.remove(receiver_identity.id).unwrap();
        let mut wrong_device =
            crate::config::PairedDevice::new(Uuid::new_v4(), "Wrong".into(), "❓".into());
        wrong_device.addr = Some(addr);
        sender_paired.add(wrong_device).unwrap();
        let peers = discovery.paired_peers(Duration::ZERO).await.unwrap();
        assert!(peers.is_empty());

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }
}
