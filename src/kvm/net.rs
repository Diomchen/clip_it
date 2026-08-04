//! KVM 输入数据面的 UDP 会话。
//!
//! 这里只做三件事：把套接字调成低延迟形态、按 `docs/kvm-design.md` §7 的冗余
//! 策略组包、以及维护发送端的会话状态（累计位移、事件序号、关键帧节奏）。
//!
//! 刻意使用**阻塞式** `std::net::UdpSocket` 而不是 tokio：输入线程独占一个 OS
//! 线程，一次 `recv_from` 直接落在系统调用上，没有 reactor 唤醒与任务调度开销。

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};

use super::wire::{
    Action, Decoded, EventKind, Header, InputEvent, KEYFRAME_LEN, MAX_EVENTS, MAX_PACKET_LEN,
    POSITION_SCALE, Receiver, WireError, decode, encode, flags,
};

/// DSCP EF（Expedited Forwarding，46）左移 2 位得到 TOS 字节。Wi‑Fi 驱动据此把
/// 报文放进 WMM AC_VO 语音队列，这是无线链路上尾部延迟的主要改善来源。
const TOS_EXPEDITED_FORWARDING: u32 = 46 << 2;

/// 收发缓冲。够吸收突发，又不至于制造额外排队。
const SOCKET_BUFFER_BYTES: usize = 256 * 1024;

/// 位置允许越过屏幕边界的余量，约相当于 1920 宽屏幕上的 120 px。
///
/// 够攒出跨屏所需的推进量，又不至于让位置无限增长。
pub const EDGE_MARGIN: i32 = POSITION_SCALE / 16;

/// 每个包捎带的历史事件数。2 意味着要连丢 3 个包才可能漏事件。
pub const REDUNDANCY: usize = 2;

/// 关键帧间隔。与 5 Hz 心跳无关，这是按键位图的对齐节奏。
pub const KEYFRAME_INTERVAL: Duration = Duration::from_millis(100);

/// 空闲时的保活间隔，用于保持链路热、NAT/ARP 表新鲜并采样时钟。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(200);

/// 空闲保活包该带的标志。
pub fn heartbeat_flags() -> u8 {
    flags::HEARTBEAT
}

/// 建好并调优过的输入套接字。
pub struct InputSocket {
    socket: UdpSocket,
}

impl InputSocket {
    /// 绑定并调优。`port` 传 0 表示由系统分配临时端口（基准测试用）。
    pub fn bind(port: u16) -> Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
            .context("创建 KVM 输入套接字失败")?;
        socket.set_reuse_address(true)?;
        socket
            .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
            .context("绑定 KVM 输入端口失败")?;

        // 以下三项都是「尽力而为」：某些平台或受限网络会拒绝，但都不影响正确性，
        // 只影响延迟表现，因此不能让它们中断会话建立。
        if let Err(error) = socket.set_tos_v4(TOS_EXPEDITED_FORWARDING) {
            eprintln!("设置 KVM 输入包 QoS 标记失败，无线链路延迟可能变差: {error}");
        }
        if let Err(error) = socket.set_send_buffer_size(SOCKET_BUFFER_BYTES) {
            eprintln!("设置 KVM 发送缓冲失败: {error}");
        }
        if let Err(error) = socket.set_recv_buffer_size(SOCKET_BUFFER_BYTES) {
            eprintln!("设置 KVM 接收缓冲失败: {error}");
        }
        #[cfg(target_os = "windows")]
        if let Err(error) = disable_conn_reset(&socket) {
            eprintln!("{error:#}");
        }

        Ok(Self {
            socket: socket.into(),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.local_addr().context("读取 KVM 本地地址失败")
    }

    /// 固定对端后，每次发送就省掉一次路由查找。
    pub fn connect(&self, peer: SocketAddr) -> Result<()> {
        self.socket.connect(peer).context("连接 KVM 对端失败")
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.socket
            .set_read_timeout(timeout)
            .context("设置 KVM 读超时失败")
    }

    pub fn send(&self, bytes: &[u8]) -> io::Result<usize> {
        self.socket.send(bytes)
    }

    pub fn send_to(&self, bytes: &[u8], peer: SocketAddr) -> io::Result<usize> {
        self.socket.send_to(bytes, peer)
    }

    pub fn recv_from(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buffer)
    }
}

/// 关掉 Windows 上 UDP 的 ICMP 复位语义。
///
/// `connect()` 之后若对端不在线，系统会把收到的 ICMP「端口不可达」翻译成
/// `WSAECONNRESET` 从 `recv_from` 返回。这个错误既不是超时、又会**立刻**返回，
/// 运行循环于是既收不到包也不再阻塞，退化成一边刷屏一边满速空转的忙等——
/// 对端重启一次就足以触发（`docs/kvm-design.md` §10）。
#[cfg(target_os = "windows")]
fn disable_conn_reset(socket: &Socket) -> Result<()> {
    use std::os::windows::io::AsRawSocket;

    use windows::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, SOCKET, WSAIoctl};

    // FALSE = 不要把 ICMP 不可达变成套接字错误。
    let disabled = 0_u32;
    let mut returned = 0_u32;
    // SAFETY: 入参缓冲是本地变量且长度如实给出；不使用重叠 I/O，因此后两个
    // 参数为空，调用是同步的，不会保留任何指针。
    let result = unsafe {
        WSAIoctl(
            SOCKET(socket.as_raw_socket() as usize),
            SIO_UDP_CONNRESET,
            Some(std::ptr::from_ref(&disabled).cast()),
            size_of::<u32>() as u32,
            None,
            0,
            &mut returned,
            None,
            None,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error())
            .context("关闭 UDP 复位语义失败，对端重启可能导致输入线程空转");
    }
    Ok(())
}

/// 发送端会话状态。
///
/// 它负责把「一串输入事件」变成「一串自愈的包」：维护累计位移、分配事件序号、
/// 保存最近事件用于冗余捎带、并按节奏插入关键帧。
pub struct Sender {
    key: [u8; 32],
    session_id: u16,
    seq: u32,
    serial: u32,
    /// 光标在**对端屏幕**上的归一化位置。控制端独家维护，接收端照单落位。
    pos_x: i32,
    pos_y: i32,
    history: [InputEvent; REDUNDANCY],
    history_len: usize,
    keys: [u8; KEYFRAME_LEN],
    epoch: Instant,
    last_keyframe: Instant,
    /// 会话的第一个包必须携带关键帧，否则对端无从知道修饰键的初始状态。
    keyframe_due: bool,
    buffer: [u8; MAX_PACKET_LEN],
}

impl Sender {
    pub fn new(session_id: u16, key: [u8; 32]) -> Self {
        let now = Instant::now();
        Self {
            key,
            session_id,
            seq: 0,
            serial: 0,
            pos_x: 0,
            pos_y: 0,
            history: [InputEvent {
                kind: EventKind::Key,
                code: 0,
                state: 0,
                serial: 0,
            }; REDUNDANCY],
            history_len: 0,
            keys: [0; KEYFRAME_LEN],
            epoch: now,
            last_keyframe: now,
            keyframe_due: true,
            buffer: [0; MAX_PACKET_LEN],
        }
    }

    pub fn session_id(&self) -> u16 {
        self.session_id
    }

    /// 把远端光标位置直接设为某处。跨屏交接时用，起点就是入口落点。
    pub fn set_position(&mut self, x: i32, y: i32) {
        self.pos_x = x.clamp(0, POSITION_SCALE);
        self.pos_y = y.clamp(0, POSITION_SCALE);
    }

    pub fn position(&self) -> (i32, i32) {
        (self.pos_x, self.pos_y)
    }

    /// 移动远端光标。位移不占事件槽，只更新位置。
    ///
    /// 允许越过屏幕边界 [`EDGE_MARGIN`] 那么多，**不能钳死在边界上**：
    /// 「顶到边缘之后继续朝外推」正是交还焦点所依赖的信号，钳死了这个信号就消失，
    /// 用户再也回不来。接收端注入时会把它钳回屏幕内，所以光标不会真的跑出去。
    pub fn move_by(&mut self, dx: i32, dy: i32) {
        self.pos_x = (self.pos_x + dx).clamp(-EDGE_MARGIN, POSITION_SCALE + EDGE_MARGIN);
        self.pos_y = (self.pos_y + dy).clamp(-EDGE_MARGIN, POSITION_SCALE + EDGE_MARGIN);
    }

    /// 分配序号并记入按键位图与冗余历史；返回可以放进包里的事件。
    pub fn stage(&mut self, kind: EventKind, code: u16, state: u8) -> InputEvent {
        self.serial = self.serial.wrapping_add(1);
        let event = InputEvent {
            kind,
            code,
            state,
            serial: self.serial,
        };
        if matches!(kind, EventKind::Key | EventKind::Modifier) && code < (KEYFRAME_LEN * 8) as u16
        {
            let index = usize::from(code) / 8;
            let bit = 1_u8 << (usize::from(code) % 8);
            if event.is_down() {
                self.keys[index] |= bit;
            } else {
                self.keys[index] &= !bit;
            }
        }
        event
    }

    /// 组装一个包并返回它的字节切片。
    ///
    /// `events` 是本次的新事件；冗余事件与关键帧由本方法自动决定，调用方不需要
    /// 关心自愈策略。
    pub fn build(&mut self, events: &[InputEvent], extra_flags: u8) -> Result<&[u8], WireError> {
        let now = Instant::now();
        // 调用方通过 `extra_flags` 要关键帧时也必须附上位图。只看自己的定时器的话，
        // 标志位置了、位图没带，`encode` 会以 `BadLength` 失败——跨屏切换正是这样
        // 请求关键帧的，于是「距上次关键帧不足 100 ms」的那一半切换全部发不出去。
        let force_keyframe = self.keyframe_due
            || extra_flags & flags::KEYFRAME != 0
            || now.duration_since(self.last_keyframe) >= KEYFRAME_INTERVAL;
        let mut packet_flags = extra_flags;
        if force_keyframe {
            packet_flags |= flags::KEYFRAME;
            self.last_keyframe = now;
            self.keyframe_due = false;
        }

        self.seq = self.seq.wrapping_add(1);
        let header = Header {
            flags: packet_flags,
            session_id: self.session_id,
            seq: self.seq,
            send_micros: self.epoch.elapsed().as_micros() as u32,
            pos_x: self.pos_x,
            pos_y: self.pos_y,
        };

        // 冗余槽位有限：新事件多时优先保证新事件进包。
        let room = MAX_EVENTS.saturating_sub(events.len());
        let redundant_len = self.history_len.min(room);
        let history = self.history;
        let redundant = &history[REDUNDANCY - redundant_len..];

        let keyframe = self.keys;
        let length = encode(
            &mut self.buffer,
            &header,
            redundant,
            events,
            if force_keyframe {
                Some(&keyframe)
            } else {
                None
            },
            &self.key,
        )?;

        self.remember(events);
        Ok(&self.buffer[..length])
    }

    /// 保留最近 [`REDUNDANCY`] 个事件，按时间从旧到新排列。
    fn remember(&mut self, events: &[InputEvent]) {
        for event in events {
            self.history.rotate_left(1);
            self.history[REDUNDANCY - 1] = *event;
            self.history_len = (self.history_len + 1).min(REDUNDANCY);
        }
    }
}

/// 接收端：解码 + 自愈，把包变成可注入的动作。
pub struct Session {
    key: [u8; 32],
    receiver: Receiver,
}

impl Session {
    pub fn new(key: [u8; 32]) -> Self {
        Self {
            key,
            receiver: Receiver::new(),
        }
    }

    /// 处理一个收到的数据报。校验失败返回 `Err`，被抗重放窗口拒绝返回 `Ok(None)`。
    pub fn ingest(
        &mut self,
        bytes: &[u8],
        sink: impl FnMut(Action),
    ) -> Result<Option<Decoded>, WireError> {
        let packet = decode(bytes, &self.key)?;
        if self.receiver.accept(&packet, sink) {
            Ok(Some(packet))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvm::wire::{EventKind, state};

    const KEY: [u8; 32] = [3; 32];

    #[test]
    fn socket_binds_and_round_trips_a_datagram() {
        let listener = InputSocket::bind(0).unwrap();
        let address = listener.local_addr().unwrap();
        let sender = InputSocket::bind(0).unwrap();
        sender
            .send_to(
                b"ping",
                SocketAddr::from((Ipv4Addr::LOCALHOST, address.port())),
            )
            .unwrap();

        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = [0_u8; 16];
        let (length, _) = listener.recv_from(&mut buffer).unwrap();
        assert_eq!(&buffer[..length], b"ping");
    }

    #[test]
    fn sender_and_session_agree_end_to_end() {
        let mut sender = Sender::new(42, KEY);
        let mut session = Session::new(KEY);

        sender.move_by(10_000, 4_000);
        let event = sender.stage(EventKind::Key, 0x04, state::DOWN);
        let bytes = sender.build(&[event], 0).unwrap().to_vec();

        let mut actions = Vec::new();
        let decoded = session
            .ingest(&bytes, |action| actions.push(action))
            .unwrap();
        assert!(decoded.is_some());
        // 首包只记录位置基准，因此这里没有落位动作，只有事件本身。
        assert_eq!(actions, vec![Action::Input(event)]);

        sender.move_by(5_000, 5_000);
        let bytes = sender.build(&[], 0).unwrap().to_vec();
        let mut actions = Vec::new();
        session
            .ingest(&bytes, |action| actions.push(action))
            .unwrap();
        assert_eq!(
            actions,
            vec![Action::MouseTo {
                x: 15_000,
                y: 9_000,
                dx: 5_000,
                dy: 5_000
            }]
        );
    }

    #[test]
    fn dropped_packets_are_repaired_by_redundancy_and_counters() {
        let mut sender = Sender::new(7, KEY);
        let mut session = Session::new(KEY);

        // 第 1 个包正常送达，用于播种累计量。
        let seed = sender.build(&[], 0).unwrap().to_vec();
        session.ingest(&seed, |_| {}).unwrap();

        // 第 2 个包携带按下事件，但在链路上丢失。
        sender.move_by(20_000, 0);
        let press = sender.stage(EventKind::Key, 0x04, state::DOWN);
        let _lost = sender.build(&[press], 0).unwrap().to_vec();

        // 第 3 个包到达：冗余捎带补回丢失的按下，累计量补回全部位移。
        sender.move_by(3_000, 0);
        let release = sender.stage(EventKind::Key, 0x04, 0);
        let arrived = sender.build(&[release], 0).unwrap().to_vec();

        let mut actions = Vec::new();
        session
            .ingest(&arrived, |action| actions.push(action))
            .unwrap();

        assert_eq!(
            actions,
            vec![
                Action::MouseTo {
                    x: 23_000,
                    y: 0,
                    dx: 23_000,
                    dy: 0
                },
                Action::Input(press),
                Action::Input(release),
            ],
            "丢一个包不应丢失任何位移或按键"
        );
    }

    #[test]
    fn keyframe_is_emitted_on_schedule() {
        let mut sender = Sender::new(1, KEY);
        // 第一个包就带关键帧：会话开始时必须先对齐状态。
        let first = sender.build(&[], 0).unwrap().to_vec();
        let decoded = decode(&first, &KEY).unwrap();
        assert!(decoded.header.has(flags::KEYFRAME));

        // 紧接着的包不再重复携带。
        let second = sender.build(&[], 0).unwrap().to_vec();
        let decoded = decode(&second, &KEY).unwrap();
        assert!(!decoded.header.has(flags::KEYFRAME));
    }

    #[test]
    fn a_caller_requested_keyframe_carries_its_bitmap() {
        // 跨屏切换会主动要求关键帧。只看内部定时器的话，标志位置了、位图没带，
        // 编码会直接失败，切换包根本发不出去。
        let mut sender = Sender::new(3, KEY);
        // 先消耗掉会话开始时那次必发的关键帧。
        sender.build(&[], 0).unwrap();

        let bytes = sender.build(&[], flags::KEYFRAME).unwrap().to_vec();
        let decoded = decode(&bytes, &KEY).unwrap();
        assert!(decoded.header.has(flags::KEYFRAME));
        assert!(decoded.keyframe.is_some(), "带了关键帧标志就必须带上位图");
    }

    #[test]
    fn history_never_exceeds_the_redundancy_window() {
        let mut sender = Sender::new(2, KEY);
        for code in 0..10_u16 {
            let event = sender.stage(EventKind::Key, code, state::DOWN);
            let bytes = sender.build(&[event], 0).unwrap().to_vec();
            let decoded = decode(&bytes, &KEY).unwrap();
            assert!(usize::from(decoded.redundant_count) <= REDUNDANCY);
        }
    }
}
