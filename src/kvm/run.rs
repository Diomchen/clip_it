//! KVM 运行循环：把捕获、会话与 UDP 收发接成一个可运行的进程。
//!
//! **单线程、无锁**。捕获回调把事件塞进环形队列后就返回，本循环用一个线程同时
//! 做三件事：抽干队列、收 UDP、周期性 tick。这样 `Session` 不需要放进 `Mutex`，
//! 也就不存在锁竞争抬高输入延迟的问题（`docs/kvm-design.md` §5）。
//!
//! 循环节拍由**套接字读超时**提供：一次 `recv_from` 最多阻塞 `poll` 那么久，
//! 超时返回后立刻处理队列里攒下的捕获事件。空闲时自动放宽超时以省电。

use std::{
    net::SocketAddr,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use uuid::Uuid;

use super::{
    capture::{CaptureEvent, platform as capture_platform},
    inject::{Injector, platform as inject_platform},
    layout::{Edge, Layout, Link, Screen},
    net::{InputSocket, Sender},
    ring,
    session::{Session, Suppressor, Transport},
    wire::MAX_PACKET_LEN,
};

/// 有输入活动时的轮询间隔。决定捕获事件最坏情况下要等多久才被发出。
const ACTIVE_POLL: Duration = Duration::from_micros(200);

/// 空闲一段时间后放宽到这个间隔，避免持续 5000 次/秒的空转唤醒。
const IDLE_POLL: Duration = Duration::from_millis(5);

/// 多久没有任何活动就算空闲。
const IDLE_AFTER: Duration = Duration::from_millis(300);

/// 环形队列容量。1 kHz 输入下足够缓冲 4 秒，实际永远不会用满。
const RING_CAPACITY: usize = 4096;

pub struct Options {
    pub peer: SocketAddr,
    pub peer_id: Uuid,
    /// 本机哪条边通向对端。
    pub edge: Edge,
    pub key: [u8; 32],
    pub session_id: u16,
    pub switch_threshold: i32,
}

/// UDP 出口。
struct SocketTransport {
    socket: Arc<InputSocket>,
}

impl Transport for SocketTransport {
    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.socket.send(bytes).context("发送输入包失败")?;
        Ok(())
    }
}

/// 抑制标志既交给捕获后端，也交给会话状态机。
struct SharedSuppress(Arc<AtomicBool>);

impl Suppressor for SharedSuppress {
    fn set_suppress(&mut self, suppress: bool) {
        self.0.store(suppress, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn run(options: Options) -> Result<()> {
    let (width, height) = inject_platform::screen_size()?;
    let socket = Arc::new(InputSocket::bind(crate::protocol::KVM_INPUT_PORT)?);
    socket.connect(options.peer)?;

    let suppress = Arc::new(AtomicBool::new(false));
    let (producer, consumer) = ring::channel(RING_CAPACITY);
    let mut capture = capture_platform::new_capture(Arc::clone(&suppress))?;
    capture.start(producer)?;

    let layout = Layout::new(
        Screen { width, height },
        vec![Link {
            edge: options.edge,
            peer: options.peer_id,
            offset: 0,
        }],
        options.switch_threshold,
    );
    let mut session = Session::new(
        layout,
        Sender::new(options.session_id, options.key),
        options.key,
        Injector::new(inject_platform::new_inject()?),
        SocketTransport {
            socket: Arc::clone(&socket),
        },
        SharedSuppress(suppress),
    );

    println!(
        "KVM 已启动：本机 {}×{}，{} 边通向 {}。双击 Ctrl 可随时夺回控制权。",
        width,
        height,
        edge_name(options.edge),
        options.peer
    );

    let epoch = Instant::now();
    let mut buffer = [0_u8; MAX_PACKET_LEN];
    let mut batch = [0_u64; 64];
    let mut last_activity = Instant::now();
    let mut last_tick = Instant::now();

    loop {
        let idle = last_activity.elapsed() >= IDLE_AFTER;
        socket.set_read_timeout(Some(if idle { IDLE_POLL } else { ACTIVE_POLL }))?;

        // 1. 收包并注入。
        match socket.recv_from(&mut buffer) {
            Ok((length, _)) => {
                last_activity = Instant::now();
                let now = epoch.elapsed().as_micros() as u64;
                if let Err(error) = session.on_packet(&buffer[..length], now) {
                    // 伪造或损坏的包不应中断会话，但要让用户看见。
                    eprintln!("丢弃一个输入包: {error:#}");
                }
            }
            Err(error) if is_timeout(&error) => {}
            Err(error) => eprintln!("接收输入包失败: {error}"),
        }

        // 2. 抽干捕获队列。
        let count = consumer.drain(&mut batch);
        if count > 0 {
            last_activity = Instant::now();
        }
        let now = epoch.elapsed().as_micros() as u64;
        for packed in &batch[..count] {
            let Some(event) = CaptureEvent::unpack(*packed) else {
                continue;
            };
            if let Err(error) = session.on_capture(event, now) {
                eprintln!("处理输入事件失败: {error:#}");
            }
        }

        // 3. 看门狗与保活。
        if last_tick.elapsed() >= Duration::from_millis(10) {
            last_tick = Instant::now();
            if let Err(error) = session.tick(epoch.elapsed().as_micros() as u64) {
                eprintln!("会话心跳失败: {error:#}");
            }
        }
    }
}

fn is_timeout(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

fn edge_name(edge: Edge) -> &'static str {
    match edge {
        Edge::Left => "左",
        Edge::Right => "右",
        Edge::Top => "上",
        Edge::Bottom => "下",
    }
}

/// 从一段共享口令派生会话密钥。
///
/// 这是 M5 配对落地之前的**临时**手段：两端输入同一个口令即可互通。它不做
/// 密钥交换，也不防中间人，仅用于开发与真机验证。
pub fn key_from_secret(secret: &str) -> [u8; 32] {
    *blake3::hash(secret.as_bytes()).as_bytes()
}

/// 从对端地址派生一个稳定的设备 ID。
///
/// 同样是 M5 配对落地前的临时手段：它只用来在屏幕拓扑里区分链接，
/// **不参与任何信任判断**。
pub fn peer_id_from_addr(peer: SocketAddr) -> Uuid {
    let digest = blake3::hash(peer.to_string().as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    Uuid::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_secret_yields_the_same_key() {
        assert_eq!(key_from_secret("hunter2"), key_from_secret("hunter2"));
        assert_ne!(key_from_secret("hunter2"), key_from_secret("hunter3"));
    }

    #[test]
    fn peer_ids_are_stable_and_distinct() {
        let first: SocketAddr = "192.168.1.20:42492".parse().unwrap();
        let second: SocketAddr = "192.168.1.21:42492".parse().unwrap();
        assert_eq!(peer_id_from_addr(first), peer_id_from_addr(first));
        assert_ne!(peer_id_from_addr(first), peer_id_from_addr(second));
    }

    #[test]
    fn poll_intervals_keep_active_latency_low() {
        // 活跃时的轮询间隔决定捕获事件最坏要等多久，必须远小于一帧。
        assert!(ACTIVE_POLL <= Duration::from_micros(500));
        assert!(IDLE_POLL > ACTIVE_POLL);
    }

    #[test]
    fn timeouts_are_recognised_on_this_platform() {
        let would_block = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        let other = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert!(is_timeout(&would_block));
        assert!(is_timeout(&timed_out));
        assert!(!is_timeout(&other));
    }
}
