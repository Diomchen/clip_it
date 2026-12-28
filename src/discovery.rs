use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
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
    transfer::probe,
};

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
        loop {
            if let Err(error) = self.announce().await {
                eprintln!("设备发现暂不可用，稍后重新创建广播套接字: {error:#}");
                time::sleep(Duration::from_secs(3)).await;
            }
        }
    }

    async fn announce(&self) -> Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .context("绑定发现广播套接字失败")?;
        socket.set_broadcast(true)?;
        socket.set_multicast_ttl_v4(1)?;
        let multicast_target: SocketAddr = format!("{DISCOVERY_GROUP}:{DISCOVERY_PORT}").parse()?;
        let broadcast_target =
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, DISCOVERY_PORT));
        loop {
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
            if let (Err(multicast), Err(broadcast)) = (multicast, broadcast) {
                anyhow::bail!("组播: {multicast}; 广播: {broadcast}");
            }
            time::sleep(Duration::from_secs(1)).await;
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
        loop {
            if let Err(error) = self.paired_peers(Duration::from_millis(1400)).await {
                eprintln!("刷新配对设备失败: {error:#}");
            }
            time::sleep(Duration::from_secs(60)).await;
        }
    }

    async fn scan(&self, duration: Duration, only_paired: bool) -> Result<Vec<Peer>> {
        let paired = self.paired_devices.list()?;
        if only_paired && paired.is_empty() {
            return Ok(Vec::new());
        }
        let mut candidates = if duration.is_zero() || crate::config::loopback_only() {
            Vec::new()
        } else {
            match Self::listen(duration).await {
                Ok(peers) => peers,
                Err(error) if paired.iter().any(|d| d.addr.is_some()) => {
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
                let pong = probe(peer.addr, &sender).await.ok()?;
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
    socket.set_nonblocking(true)?;
    let std_socket: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_socket).context("创建异步发现套接字失败")
}

/// Shared by the settings and picker processes. Only keep a device online
/// while there is recent evidence its receiver is responding.
#[derive(Clone)]
pub struct Nearby {
    state: std::sync::Arc<std::sync::Mutex<NearbyState>>,
    discovery: Discovery,
}

#[derive(Default)]
struct NearbyState {
    seen: HashMap<Uuid, (Peer, Instant)>,
    direct: Option<SocketAddr>,
}

const ONLINE_WINDOW: Duration = Duration::from_secs(5);

impl Nearby {
    pub fn start(config: &AppConfig) -> Self {
        let nearby = Self {
            state: Default::default(),
            discovery: Discovery::new(config),
        };
        let state = nearby.clone();
        tokio::spawn(async move {
            let discovery = &state.discovery;
            loop {
                let mut peers = match discovery.peers(Duration::from_millis(1250)).await {
                    Ok(peers) => peers,
                    Err(error) => {
                        eprintln!("设备发现失败: {error:#}");
                        time::sleep(Duration::from_secs(1)).await;
                        Vec::new()
                    }
                };
                let direct = state.lock().direct;
                if let Some(addr) = direct
                    && !peers.iter().any(|p| p.addr == addr)
                    && let Ok(peer) = direct_peer(addr, &discovery.identity).await
                {
                    peers.push(peer);
                }
                {
                    let mut state = state.lock();
                    for peer in peers {
                        state.seen.insert(peer.id, (peer, Instant::now()));
                    }
                    state
                        .seen
                        .retain(|_, (_, seen)| seen.elapsed() < Duration::from_secs(20));
                }
                let delay = if crate::config::loopback_only() {
                    1000
                } else {
                    100
                };
                time::sleep(Duration::from_millis(delay)).await;
            }
        });
        nearby
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, NearbyState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn devices(&self) -> Vec<(Peer, bool)> {
        self.lock()
            .seen
            .values()
            .map(|(peer, seen)| (peer.clone(), seen.elapsed() < ONLINE_WINDOW))
            .collect()
    }

    pub fn confirm_link(&self, id: Uuid) {
        if let Some((peer, _)) = self.lock().seen.get_mut(&id) {
            peer.paired = true;
        }
    }

    pub async fn online(&self, id: Uuid) -> Result<Peer> {
        let peer = self
            .lock()
            .seen
            .get(&id)
            .filter(|(_, seen)| seen.elapsed() < ONLINE_WINDOW)
            .map(|(peer, _)| peer.clone())
            .context("设备已离线")?;
        let pong = probe(peer.addr, &self.discovery.identity)
            .await
            .context("设备已离线或服务无响应")?;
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
        let peer = direct_peer(address.into(), &self.discovery.identity).await?;
        if peer.paired {
            self.discovery
                .paired_devices
                .remember_address(peer.id, peer.addr)?;
        }
        let found = (peer.id, peer.name.clone());
        let mut state = self.lock();
        state.direct = Some(peer.addr);
        state.seen.insert(peer.id, (peer, Instant::now()));
        Ok(found)
    }
}

async fn direct_peer(addr: SocketAddr, identity: &Identity) -> Result<Peer> {
    let pong = probe(addr, identity)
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
