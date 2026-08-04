//! ClipIt KVM 输入线协议（数据面）。
//!
//! 与文件传输的长度前缀 JSON（`transfer.rs`）完全分离：输入热路径每秒最多
//! 1000 个包，必须做到零分配、定长解析、单次系统调用。本模块只负责字节层面的
//! 编解码与「丢包自愈」状态机，不碰套接字，因此可以完整地做单元测试。
//!
//! 设计依据见 `docs/kvm-design.md` §7。核心取舍：**不重传**。
//!
//! - 鼠标位置由包头的**归一化绝对坐标** `pos_x/pos_y` 承载。绝对量天然幂等：
//!   丢包只是让光标少走几帧，落点始终由最新一个包决定，不可能累积偏差。
//! - 按键/按钮事件靠「冗余捎带 + 序号去重」补偿，连丢多个包才可能漏事件。
//! - 关键帧携带完整的 256 bit 按键位图，接收端据此对齐状态，结构上杜绝卡键。

use blake3::Hasher;

pub const MAGIC: [u8; 4] = *b"CKVM";
pub const WIRE_VERSION: u8 = 1;

pub const HEADER_LEN: usize = 28;
pub const EVENT_LEN: usize = 8;
pub const KEYFRAME_LEN: usize = 32;
pub const MAC_LEN: usize = 8;

/// 单包最多携带的事件数（新事件 + 冗余事件）。
pub const MAX_EVENTS: usize = 16;
/// 编码缓冲区必须至少这么大；实际最大包长 196 字节，永不触及以太网 MTU。
pub const MAX_PACKET_LEN: usize = HEADER_LEN + MAX_EVENTS * EVENT_LEN + KEYFRAME_LEN + MAC_LEN;

// 单包必须留在「不分片」预算内。改动任何长度常量时这里会直接编译失败。
const _: () = assert!(MAX_PACKET_LEN <= 200);

/// 抗重放与去重滑动窗口的宽度（位）。
const WINDOW_BITS: u32 = 64;

/// 收下的位置允许偏离量程多远。越界那一段承载「还在朝外推」的信号，
/// 但必须有界，否则来自网络的极端值会让位移计算溢出。
const POSITION_BOUND: i32 = POSITION_SCALE * 2;

fn clamp_position(value: i32) -> i32 {
    value.clamp(-POSITION_BOUND, POSITION_SCALE + POSITION_BOUND)
}

/// 归一化坐标的满量程。位置以 `0..=POSITION_SCALE` 表示屏幕的一整条边，
/// 因此两端分辨率不同也能一一对应。
pub const POSITION_SCALE: i32 = 65_535;

pub mod flags {
    pub const KEYFRAME: u8 = 1 << 0;
    pub const PREWARM: u8 = 1 << 1;
    pub const FOCUS_RELEASE: u8 = 1 << 2;
    /// 预留给 M5 的 ChaCha20 载荷加密；当前版本收到即拒绝。
    pub const ENCRYPTED: u8 = 1 << 3;
    pub const HEARTBEAT: u8 = 1 << 4;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    TooShort,
    BadMagic,
    BadVersion,
    /// 声明的事件数超出 `MAX_EVENTS`，或与实际长度不符。
    BadLength,
    BadEventKind,
    /// MAC 校验失败：不是配对密钥签出的包。
    BadMac,
    /// 用到了本版本尚未实现的标志位。
    UnsupportedFlags,
    /// 缓冲区放不下这个包。
    BufferTooSmall,
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::TooShort => "输入包长度不足",
            Self::BadMagic => "输入包魔数错误",
            Self::BadVersion => "输入包协议版本不支持",
            Self::BadLength => "输入包事件数与长度不符",
            Self::BadEventKind => "输入包事件类型无效",
            Self::BadMac => "输入包校验失败",
            Self::UnsupportedFlags => "输入包使用了未实现的标志位",
            Self::BufferTooSmall => "编码缓冲区过小",
        };
        formatter.write_str(text)
    }
}

impl std::error::Error for WireError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum EventKind {
    Button = 1,
    Wheel = 2,
    Key = 3,
    Modifier = 4,
    /// 焦点交接：告诉对端「控制权归你，光标从你的某条边的某个位置进入」。
    Focus = 5,
}

impl EventKind {
    fn from_byte(value: u8) -> Result<Self, WireError> {
        match value {
            1 => Ok(Self::Button),
            2 => Ok(Self::Wheel),
            3 => Ok(Self::Key),
            4 => Ok(Self::Modifier),
            5 => Ok(Self::Focus),
            _ => Err(WireError::BadEventKind),
        }
    }
}

pub mod state {
    /// 按下（键盘按键、鼠标按钮）。抬起则该位为 0。
    pub const DOWN: u8 = 1 << 0;
    /// 系统自动重复产生的按键。
    pub const REPEAT: u8 = 1 << 1;
    /// 仅用于 [`super::EventKind::Wheel`]：置位表示横向滚动，否则为纵向。
    pub const WHEEL_HORIZONTAL: u8 = 1 << 2;
    /// 仅用于 [`super::EventKind::Focus`]：光标进入对端的哪条边。
    pub const EDGE_MASK: u8 = 0b0011_0000;
    pub const EDGE_SHIFT: u32 = 4;
}

/// 一个离散输入事件，定长 8 字节。
///
/// 鼠标移动**不占用事件槽**——它由包头的 `pos_x/pos_y` 承载（见模块文档）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: EventKind,
    /// 键盘为 HID Usage ID（Keyboard/Keypad Page 0x07）；鼠标为按钮序号；
    /// 滚轮把带符号的滚动量按 `i16` 位模式存在这里（120 为一格）。
    pub code: u16,
    pub state: u8,
    /// 事件序号，用于跨包去重。
    pub serial: u32,
}

impl InputEvent {
    pub fn is_down(&self) -> bool {
        self.state & state::DOWN != 0
    }

    /// 滚轮事件的滚动量。对非滚轮事件没有意义。
    pub fn wheel_delta(&self) -> i16 {
        self.code as i16
    }

    /// 滚轮事件是否为横向滚动。
    pub fn wheel_is_horizontal(&self) -> bool {
        self.state & state::WHEEL_HORIZONTAL != 0
    }

    /// 构造一个滚轮事件。
    pub fn wheel(delta: i16, horizontal: bool, serial: u32) -> Self {
        Self {
            kind: EventKind::Wheel,
            code: delta as u16,
            state: if horizontal {
                state::WHEEL_HORIZONTAL
            } else {
                0
            },
            serial,
        }
    }

    /// 构造一个焦点交接事件。
    ///
    /// `edge_index` 是**对端**的进入边，`fraction` 是沿该边的位置比例。
    /// 用比例而非绝对像素，两端分辨率不同也能落在视觉上对应的位置。
    pub fn focus(edge_index: u8, fraction: u16, serial: u32) -> Self {
        Self {
            kind: EventKind::Focus,
            code: fraction,
            state: (edge_index << state::EDGE_SHIFT) & state::EDGE_MASK,
            serial,
        }
    }

    /// 焦点交接事件里的进入边索引（0..=3）。
    pub fn focus_edge_index(&self) -> u8 {
        (self.state & state::EDGE_MASK) >> state::EDGE_SHIFT
    }

    /// 焦点交接事件里沿边位置的比例，映射到 `0.0..=1.0`。
    pub fn focus_fraction(&self) -> f32 {
        f32::from(self.code) / f32::from(u16::MAX)
    }

    fn write(&self, buffer: &mut [u8]) {
        buffer[0] = self.kind as u8;
        buffer[1..3].copy_from_slice(&self.code.to_le_bytes());
        buffer[3] = self.state;
        buffer[4..8].copy_from_slice(&self.serial.to_le_bytes());
    }

    fn read(buffer: &[u8]) -> Result<Self, WireError> {
        Ok(Self {
            kind: EventKind::from_byte(buffer[0])?,
            code: u16::from_le_bytes([buffer[1], buffer[2]]),
            state: buffer[3],
            serial: u32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Header {
    pub flags: u8,
    pub session_id: u16,
    pub seq: u32,
    /// 发送端单调时钟的低 32 位（微秒），用于单向延迟估计。
    pub send_micros: u32,
    /// 会话内累计鼠标位移，允许回绕。
    /// 光标在**对端屏幕**上的归一化位置，`0..=`[`POSITION_SCALE`]。
    ///
    /// 传绝对位置而不是相对位移，是因为目标系统会在相对注入上叠加自己的指针
    /// 加速曲线：源机走 100 px，目标机可能走 150 px 且非线性，两端对光标在哪的
    /// 认知越走越远。绝对位置由控制端独家决定，接收端照单落位，构造上不可能漂。
    pub pos_x: i32,
    pub pos_y: i32,
}

impl Header {
    pub fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

/// 解码后的包。事件数组按时间顺序排列：先 `redundant_count` 个历史事件，
/// 再 `event_count` 个新事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub header: Header,
    pub redundant_count: u8,
    pub event_count: u8,
    events: [InputEvent; MAX_EVENTS],
    pub keyframe: Option<[u8; KEYFRAME_LEN]>,
}

impl Decoded {
    /// 全部事件，按时间从旧到新。
    pub fn events(&self) -> &[InputEvent] {
        &self.events[..usize::from(self.redundant_count) + usize::from(self.event_count)]
    }
}

/// 把一个包编码进 `buffer`，返回写入的字节数。
///
/// `redundant` 是捎带的历史事件（较旧），`events` 是本包的新事件；两者合计不得
/// 超过 [`MAX_EVENTS`]。
pub fn encode(
    buffer: &mut [u8],
    header: &Header,
    redundant: &[InputEvent],
    events: &[InputEvent],
    keyframe: Option<&[u8; KEYFRAME_LEN]>,
    key: &[u8; 32],
) -> Result<usize, WireError> {
    let total = redundant.len() + events.len();
    if total > MAX_EVENTS || redundant.len() > u8::MAX as usize || events.len() > u8::MAX as usize {
        return Err(WireError::BadLength);
    }
    // 加密留到 M5；在此之前禁止发出带该标志的包，避免出现只有一端能解的流量。
    if header.has(flags::ENCRYPTED) {
        return Err(WireError::UnsupportedFlags);
    }
    let keyframe = if header.has(flags::KEYFRAME) {
        Some(keyframe.ok_or(WireError::BadLength)?)
    } else {
        None
    };
    let length = HEADER_LEN + total * EVENT_LEN + keyframe.map_or(0, |_| KEYFRAME_LEN) + MAC_LEN;
    if buffer.len() < length {
        return Err(WireError::BufferTooSmall);
    }

    buffer[0..4].copy_from_slice(&MAGIC);
    buffer[4] = WIRE_VERSION;
    buffer[5] = header.flags;
    buffer[6..8].copy_from_slice(&header.session_id.to_le_bytes());
    buffer[8..12].copy_from_slice(&header.seq.to_le_bytes());
    buffer[12..16].copy_from_slice(&header.send_micros.to_le_bytes());
    buffer[16..20].copy_from_slice(&header.pos_x.to_le_bytes());
    buffer[20..24].copy_from_slice(&header.pos_y.to_le_bytes());
    buffer[24] = events.len() as u8;
    buffer[25] = redundant.len() as u8;
    buffer[26..28].copy_from_slice(&[0, 0]);

    let mut offset = HEADER_LEN;
    for event in redundant.iter().chain(events) {
        event.write(&mut buffer[offset..offset + EVENT_LEN]);
        offset += EVENT_LEN;
    }
    if let Some(bitmap) = keyframe {
        buffer[offset..offset + KEYFRAME_LEN].copy_from_slice(bitmap);
        offset += KEYFRAME_LEN;
    }

    let mac = mac(&buffer[..offset], key);
    buffer[offset..offset + MAC_LEN].copy_from_slice(&mac);
    Ok(length)
}

/// 校验并解析一个包。任何校验失败都不会产生副作用。
pub fn decode(bytes: &[u8], key: &[u8; 32]) -> Result<Decoded, WireError> {
    if bytes.len() < HEADER_LEN + MAC_LEN {
        return Err(WireError::TooShort);
    }
    if bytes[0..4] != MAGIC {
        return Err(WireError::BadMagic);
    }
    if bytes[4] != WIRE_VERSION {
        return Err(WireError::BadVersion);
    }
    let packet_flags = bytes[5];
    if packet_flags & flags::ENCRYPTED != 0 {
        return Err(WireError::UnsupportedFlags);
    }

    let event_count = bytes[24];
    let redundant_count = bytes[25];
    let total = usize::from(event_count) + usize::from(redundant_count);
    if total > MAX_EVENTS {
        return Err(WireError::BadLength);
    }
    let has_keyframe = packet_flags & flags::KEYFRAME != 0;
    let expected =
        HEADER_LEN + total * EVENT_LEN + if has_keyframe { KEYFRAME_LEN } else { 0 } + MAC_LEN;
    if bytes.len() != expected {
        return Err(WireError::BadLength);
    }

    // 先验 MAC，再解释任何内容：不给伪造包任何解析路径。
    let body = &bytes[..expected - MAC_LEN];
    if !constant_time_eq(&mac(body, key), &bytes[expected - MAC_LEN..]) {
        return Err(WireError::BadMac);
    }

    let mut events = [InputEvent {
        kind: EventKind::Key,
        code: 0,
        state: 0,
        serial: 0,
    }; MAX_EVENTS];
    for (index, slot) in events.iter_mut().enumerate().take(total) {
        let offset = HEADER_LEN + index * EVENT_LEN;
        *slot = InputEvent::read(&bytes[offset..offset + EVENT_LEN])?;
    }

    let keyframe = if has_keyframe {
        let offset = HEADER_LEN + total * EVENT_LEN;
        let mut bitmap = [0_u8; KEYFRAME_LEN];
        bitmap.copy_from_slice(&bytes[offset..offset + KEYFRAME_LEN]);
        Some(bitmap)
    } else {
        None
    };

    Ok(Decoded {
        header: Header {
            flags: packet_flags,
            session_id: u16::from_le_bytes([bytes[6], bytes[7]]),
            seq: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            send_micros: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            pos_x: i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            pos_y: i32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]),
        },
        redundant_count,
        event_count,
        events,
        keyframe,
    })
}

fn mac(body: &[u8], key: &[u8; 32]) -> [u8; MAC_LEN] {
    let mut hasher = Hasher::new_keyed(key);
    hasher.update(body);
    let digest = hasher.finalize();
    let mut truncated = [0_u8; MAC_LEN];
    truncated.copy_from_slice(&digest.as_bytes()[..MAC_LEN]);
    truncated
}

/// MAC 比较必须是定时的，避免通过比较耗时逐字节爆破。
fn constant_time_eq(left: &[u8; MAC_LEN], right: &[u8]) -> bool {
    if right.len() != MAC_LEN {
        return false;
    }
    let mut difference = 0_u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

/// 接收端要执行的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// 把光标放到归一化绝对位置。`dx`/`dy` 是相对上一次的归一化位移，
    /// 供读原始位移的应用（游戏、3D 软件）使用。
    MouseTo { x: i32, y: i32, dx: i32, dy: i32 },
    /// 一个去重后的新事件。
    Input(InputEvent),
    /// 关键帧比对发现的状态偏差，用于纠正卡键/漏键。
    KeyReconcile { code: u16, down: bool },
    /// 发送端要求释放全部按键（切换焦点或看门狗触发）。
    ReleaseAll,
}

/// 接收端自愈状态机。
///
/// 它把「可能丢包、可能乱序、可能重放」的包流，变成一串可以直接注入的动作。
#[derive(Clone, Debug, Default)]
pub struct Receiver {
    session_id: Option<u16>,
    highest_seq: u32,
    seq_window: u64,
    highest_serial: u32,
    serial_window: u64,
    serial_primed: bool,
    pos_x: i32,
    pos_y: i32,
    position_known: bool,
    keys: [u8; KEYFRAME_LEN],
}

impl Receiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前认为处于按下状态的按键位图，供测试与诊断使用。
    pub fn key_bitmap(&self) -> &[u8; KEYFRAME_LEN] {
        &self.keys
    }

    /// 消费一个已解码的包，把要执行的动作交给 `sink`。
    ///
    /// 返回 `false` 表示该包被抗重放窗口拒绝（重复或过旧），调用方应直接丢弃。
    pub fn accept(&mut self, packet: &Decoded, mut sink: impl FnMut(Action)) -> bool {
        // 会话切换（对端重启）时整体复位，避免用旧累计量算出巨大的位移跳变。
        if self.session_id != Some(packet.header.session_id) {
            let had_session = self.session_id.is_some();
            self.reset(packet.header.session_id);
            if had_session {
                sink(Action::ReleaseAll);
            }
        }

        if !self.admit_seq(packet.header.seq) {
            return false;
        }

        if packet.header.has(flags::FOCUS_RELEASE) {
            self.release_all(&mut sink);
        }

        self.apply_motion(packet, &mut sink);
        for event in packet.events() {
            if self.admit_serial(event.serial) {
                self.track_key(event);
                sink(Action::Input(*event));
            }
        }
        if let Some(bitmap) = packet.keyframe {
            self.reconcile(&bitmap, &mut sink);
        }
        true
    }

    fn reset(&mut self, session_id: u16) {
        *self = Self {
            session_id: Some(session_id),
            ..Self::default()
        };
    }

    /// 64 位滑动窗口抗重放。`seq` 用回绕比较，会话可以跑满 u32 而不出错。
    fn admit_seq(&mut self, seq: u32) -> bool {
        let ahead = seq.wrapping_sub(self.highest_seq);
        if ahead == 0 && self.seq_window & 1 != 0 {
            return false;
        }
        if ahead < u32::MAX / 2 {
            // 新包：把窗口前移。
            if ahead > 0 {
                self.seq_window = if ahead >= WINDOW_BITS {
                    0
                } else {
                    self.seq_window << ahead
                };
                self.highest_seq = seq;
            }
            self.seq_window |= 1;
            true
        } else {
            // 旧包：可能是乱序到达的合法包，也可能是重放。
            let behind = self.highest_seq.wrapping_sub(seq);
            if behind >= WINDOW_BITS {
                return false;
            }
            let bit = 1_u64 << behind;
            if self.seq_window & bit != 0 {
                return false;
            }
            self.seq_window |= bit;
            true
        }
    }

    /// 事件序号去重：冗余捎带会让同一个事件在多个包里重复出现。
    fn admit_serial(&mut self, serial: u32) -> bool {
        if !self.serial_primed {
            self.serial_primed = true;
            self.highest_serial = serial;
            self.serial_window = 1;
            return true;
        }
        let ahead = serial.wrapping_sub(self.highest_serial);
        if ahead == 0 {
            return false;
        }
        if ahead < u32::MAX / 2 {
            self.serial_window = if ahead >= WINDOW_BITS {
                0
            } else {
                self.serial_window << ahead
            };
            self.highest_serial = serial;
            self.serial_window |= 1;
            true
        } else {
            let behind = self.highest_serial.wrapping_sub(serial);
            if behind >= WINDOW_BITS {
                return false;
            }
            let bit = 1_u64 << behind;
            if self.serial_window & bit != 0 {
                return false;
            }
            self.serial_window |= bit;
            true
        }
    }

    /// 累计计数器差分：这是「不重传也不丢位移」的关键。
    /// 绝对位置直接落位。
    ///
    /// 不需要「先播种再差分」那一套：绝对量本身就是幂等的，丢多少包都只是少走
    /// 几帧，落点由最新一个包唯一决定。这也是它不会漂的根本原因。
    fn apply_motion(&mut self, packet: &Decoded, sink: &mut impl FnMut(Action)) {
        // 位置本身可能越过边界一小段：控制端靠「继续朝外推」来表达要交还焦点。
        // 位移取未钳到屏幕内的差值以保留这个信号，落点才钳制。
        //
        // 但必须先收进一个有界区间：包来自网络，损坏或伪造的极端值会让下面的
        // 减法溢出——debug 下 panic、release 下回绕，两种都不可接受。
        let x = clamp_position(packet.header.pos_x);
        let y = clamp_position(packet.header.pos_y);
        if !self.position_known {
            // 会话的第一个包只记录基准，不动光标。跨屏进入时的落点由焦点交接
            // 事件显式指定（§8.4），不该被一个恰好为 0 的初始位置带到角落去。
            self.position_known = true;
            self.pos_x = x;
            self.pos_y = y;
            return;
        }
        let dx = x.saturating_sub(self.pos_x);
        let dy = y.saturating_sub(self.pos_y);
        if dx == 0 && dy == 0 {
            return;
        }
        self.pos_x = x;
        self.pos_y = y;
        sink(Action::MouseTo {
            x: x.clamp(0, POSITION_SCALE),
            y: y.clamp(0, POSITION_SCALE),
            dx,
            dy,
        });
    }

    fn track_key(&mut self, event: &InputEvent) {
        if event.kind != EventKind::Key && event.kind != EventKind::Modifier {
            return;
        }
        if event.code >= (KEYFRAME_LEN * 8) as u16 {
            return;
        }
        set_bit(&mut self.keys, event.code, event.is_down());
    }

    /// 关键帧对齐：位图与本地状态的任何差异都被纠正，卡键在此被兜住。
    fn reconcile(&mut self, bitmap: &[u8; KEYFRAME_LEN], sink: &mut impl FnMut(Action)) {
        for (index, (remote, local)) in bitmap.iter().zip(self.keys.iter()).enumerate() {
            let difference = remote ^ local;
            if difference == 0 {
                continue;
            }
            for bit in 0..8 {
                if difference & (1 << bit) == 0 {
                    continue;
                }
                let code = (index * 8 + bit) as u16;
                let down = remote & (1 << bit) != 0;
                sink(Action::KeyReconcile { code, down });
            }
        }
        self.keys = *bitmap;
    }

    fn release_all(&mut self, sink: &mut impl FnMut(Action)) {
        self.keys = [0; KEYFRAME_LEN];
        sink(Action::ReleaseAll);
    }
}

fn set_bit(bitmap: &mut [u8; KEYFRAME_LEN], code: u16, value: bool) {
    let index = usize::from(code) / 8;
    let bit = 1_u8 << (usize::from(code) % 8);
    if value {
        bitmap[index] |= bit;
    } else {
        bitmap[index] &= !bit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn key_event(code: u16, down: bool, serial: u32) -> InputEvent {
        InputEvent {
            kind: EventKind::Key,
            code,
            state: if down { state::DOWN } else { 0 },
            serial,
        }
    }

    fn build(header: Header, redundant: &[InputEvent], events: &[InputEvent]) -> Vec<u8> {
        let mut buffer = [0_u8; MAX_PACKET_LEN];
        let length = encode(&mut buffer, &header, redundant, events, None, &KEY).unwrap();
        buffer[..length].to_vec()
    }

    fn collect(receiver: &mut Receiver, bytes: &[u8]) -> Vec<Action> {
        let packet = decode(bytes, &KEY).unwrap();
        let mut actions = Vec::new();
        receiver.accept(&packet, |action| actions.push(action));
        actions
    }

    #[test]
    fn round_trip_preserves_header_and_events() {
        let header = Header {
            flags: flags::PREWARM,
            session_id: 0xBEEF,
            seq: 12345,
            send_micros: 999_999,
            pos_x: -4200,
            pos_y: 77,
        };
        let events = [key_event(0x04, true, 1), key_event(0x04, false, 2)];
        let bytes = build(header, &[], &events);
        let decoded = decode(&bytes, &KEY).unwrap();

        assert_eq!(decoded.header, header);
        assert_eq!(decoded.event_count, 2);
        assert_eq!(decoded.redundant_count, 0);
        assert_eq!(decoded.events(), &events);
    }

    #[test]
    fn wheel_encoding_survives_negative_deltas() {
        // 向上滚是负值；用 i16 位模式塞进 u16 的 code 字段，取回时必须还原符号。
        let up = InputEvent::wheel(-120, false, 9);
        assert_eq!(up.wheel_delta(), -120);
        assert!(!up.wheel_is_horizontal());
        assert_eq!(up.kind, EventKind::Wheel);

        let left = InputEvent::wheel(i16::MIN, true, 10);
        assert_eq!(left.wheel_delta(), i16::MIN);
        assert!(left.wheel_is_horizontal());

        // 经过完整的编解码往返后仍然正确。
        let bytes = build(Header::default(), &[], &[up, left]);
        let decoded = decode(&bytes, &KEY).unwrap();
        assert_eq!(decoded.events()[0].wheel_delta(), -120);
        assert_eq!(decoded.events()[1].wheel_delta(), i16::MIN);
        assert!(decoded.events()[1].wheel_is_horizontal());
    }

    #[test]
    fn focus_events_carry_edge_and_fraction() {
        for edge_index in 0..4_u8 {
            let event = InputEvent::focus(edge_index, u16::MAX / 4, 3);
            assert_eq!(event.kind, EventKind::Focus);
            assert_eq!(event.focus_edge_index(), edge_index);
            assert!((event.focus_fraction() - 0.25).abs() < 0.001);

            // 编解码往返后仍然正确。
            let bytes = build(Header::default(), &[], &[event]);
            let decoded = decode(&bytes, &KEY).unwrap();
            assert_eq!(decoded.events()[0].focus_edge_index(), edge_index);
        }
    }

    #[test]
    fn focus_edge_bits_do_not_collide_with_other_state_bits() {
        // 边索引占 bit4-5，不能污染 DOWN / REPEAT / 滚轮方向位。
        let event = InputEvent::focus(3, 0, 0);
        assert_eq!(event.state & state::DOWN, 0);
        assert_eq!(event.state & state::REPEAT, 0);
        assert_eq!(event.state & state::WHEEL_HORIZONTAL, 0);
    }

    #[test]
    fn fraction_endpoints_map_to_zero_and_one() {
        assert_eq!(InputEvent::focus(0, 0, 0).focus_fraction(), 0.0);
        assert_eq!(InputEvent::focus(0, u16::MAX, 0).focus_fraction(), 1.0);
    }

    #[test]
    fn encoding_an_encrypted_packet_is_refused_until_m5() {
        let mut buffer = [0_u8; MAX_PACKET_LEN];
        let header = Header {
            flags: flags::ENCRYPTED,
            ..Header::default()
        };
        assert_eq!(
            encode(&mut buffer, &header, &[], &[], None, &KEY),
            Err(WireError::UnsupportedFlags)
        );
    }

    #[test]
    fn tampered_packet_is_rejected() {
        let mut bytes = build(Header::default(), &[], &[key_event(0x04, true, 1)]);
        bytes[HEADER_LEN + 1] ^= 0xFF;
        assert_eq!(decode(&bytes, &KEY), Err(WireError::BadMac));
    }

    #[test]
    fn wrong_key_is_rejected() {
        let bytes = build(Header::default(), &[], &[key_event(0x04, true, 1)]);
        assert_eq!(decode(&bytes, &[9; 32]), Err(WireError::BadMac));
    }

    #[test]
    fn truncated_and_malformed_packets_are_rejected() {
        let bytes = build(Header::default(), &[], &[key_event(0x04, true, 1)]);
        assert_eq!(decode(&bytes[..10], &KEY), Err(WireError::TooShort));

        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert_eq!(decode(&bad_magic, &KEY), Err(WireError::BadMagic));

        let mut bad_version = bytes.clone();
        bad_version[4] = 99;
        assert_eq!(decode(&bad_version, &KEY), Err(WireError::BadVersion));

        let mut bad_count = bytes.clone();
        bad_count[24] = 100;
        assert_eq!(decode(&bad_count, &KEY), Err(WireError::BadLength));

        let mut encrypted = bytes;
        encrypted[5] |= flags::ENCRYPTED;
        assert_eq!(decode(&encrypted, &KEY), Err(WireError::UnsupportedFlags));
    }

    #[test]
    fn lost_packets_do_not_lose_cursor_position() {
        // 关键性质：绝对位置天然幂等，丢包只是少走几帧，落点由最新一个包决定。
        let mut receiver = Receiver::new();
        let seed = build(
            Header {
                session_id: 1,
                seq: 1,
                pos_x: 0,
                pos_y: 0,
                ..Header::default()
            },
            &[],
            &[],
        );
        collect(&mut receiver, &seed);

        // seq 2、3 在路上丢了，只有 seq 4 到达。
        let survivor = build(
            Header {
                session_id: 1,
                seq: 4,
                pos_x: 30_000,
                pos_y: 12_000,
                ..Header::default()
            },
            &[],
            &[],
        );
        let actions = collect(&mut receiver, &survivor);
        assert_eq!(
            actions,
            vec![Action::MouseTo {
                x: 30_000,
                y: 12_000,
                dx: 30_000,
                dy: 12_000
            }],
            "丢包只是少走几帧，落点由最新一个包唯一决定"
        );
    }

    #[test]
    fn redundant_events_survive_a_lost_packet() {
        let mut receiver = Receiver::new();
        let first = key_event(0x04, true, 10);
        let second = key_event(0x05, true, 11);

        // 携带事件 10 的包丢失；下一个包把它作为冗余捎带过来。
        let recovery = build(
            Header {
                session_id: 2,
                seq: 2,
                ..Header::default()
            },
            &[first],
            &[second],
        );
        let actions = collect(&mut receiver, &recovery);
        assert_eq!(
            actions,
            vec![Action::Input(first), Action::Input(second)],
            "丢失的事件应由冗余捎带补回，且保持时间顺序"
        );
    }

    #[test]
    fn duplicate_events_are_applied_once() {
        let mut receiver = Receiver::new();
        let event = key_event(0x04, true, 10);
        let first = build(
            Header {
                session_id: 3,
                seq: 1,
                ..Header::default()
            },
            &[],
            &[event],
        );
        let second = build(
            Header {
                session_id: 3,
                seq: 2,
                ..Header::default()
            },
            &[event],
            &[],
        );

        assert_eq!(collect(&mut receiver, &first), vec![Action::Input(event)]);
        assert!(
            collect(&mut receiver, &second).is_empty(),
            "同一个序号的事件不能注入两次"
        );
    }

    #[test]
    fn replayed_packet_is_rejected() {
        let mut receiver = Receiver::new();
        let bytes = build(
            Header {
                session_id: 4,
                seq: 7,
                ..Header::default()
            },
            &[],
            &[key_event(0x04, true, 1)],
        );
        let packet = decode(&bytes, &KEY).unwrap();

        assert!(receiver.accept(&packet, |_| {}));
        assert!(
            !receiver.accept(&packet, |_| {}),
            "重放同一个包必须被窗口拒绝"
        );
    }

    #[test]
    fn stale_packet_outside_the_window_is_rejected() {
        let mut receiver = Receiver::new();
        let recent = build(
            Header {
                session_id: 5,
                seq: 1000,
                ..Header::default()
            },
            &[],
            &[],
        );
        collect(&mut receiver, &recent);

        let ancient = decode(
            &build(
                Header {
                    session_id: 5,
                    seq: 100,
                    ..Header::default()
                },
                &[],
                &[],
            ),
            &KEY,
        )
        .unwrap();
        assert!(!receiver.accept(&ancient, |_| {}));
    }

    #[test]
    fn reordered_packet_inside_the_window_is_accepted_once() {
        let mut receiver = Receiver::new();
        for seq in [10_u32, 12] {
            collect(
                &mut receiver,
                &build(
                    Header {
                        session_id: 6,
                        seq,
                        ..Header::default()
                    },
                    &[],
                    &[],
                ),
            );
        }

        let late = decode(
            &build(
                Header {
                    session_id: 6,
                    seq: 11,
                    ..Header::default()
                },
                &[],
                &[],
            ),
            &KEY,
        )
        .unwrap();
        assert!(receiver.accept(&late, |_| {}), "窗口内的乱序包应当被接受");
        assert!(!receiver.accept(&late, |_| {}), "但只接受一次");
    }

    #[test]
    fn keyframe_reconciles_a_missed_key_release() {
        let mut receiver = Receiver::new();
        let press = key_event(0x04, true, 1);
        collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 7,
                    seq: 1,
                    ..Header::default()
                },
                &[],
                &[press],
            ),
        );
        assert_eq!(receiver.key_bitmap()[0], 1 << 4, "0x04 位应为按下");

        // 抬起事件连同它的所有冗余副本全部丢失；关键帧兜底。
        let mut buffer = [0_u8; MAX_PACKET_LEN];
        let bitmap = [0_u8; KEYFRAME_LEN];
        let length = encode(
            &mut buffer,
            &Header {
                flags: flags::KEYFRAME,
                session_id: 7,
                seq: 20,
                ..Header::default()
            },
            &[],
            &[],
            Some(&bitmap),
            &KEY,
        )
        .unwrap();
        let actions = collect(&mut receiver, &buffer[..length]);

        assert_eq!(
            actions,
            vec![Action::KeyReconcile {
                code: 0x04,
                down: false
            }],
            "关键帧必须把漏掉的抬起补出来，否则就是卡键"
        );
        assert_eq!(receiver.key_bitmap()[0], 0);
    }

    #[test]
    fn session_change_releases_everything() {
        let mut receiver = Receiver::new();
        collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 8,
                    seq: 5,
                    pos_x: 500,
                    ..Header::default()
                },
                &[],
                &[key_event(0x04, true, 1)],
            ),
        );

        // 对端重启：新会话号，累计量归零。绝不能把 0-500 当成一次巨大位移。
        let actions = collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 9,
                    seq: 1,
                    pos_x: 0,
                    ..Header::default()
                },
                &[],
                &[],
            ),
        );
        assert_eq!(actions, vec![Action::ReleaseAll]);
        assert_eq!(receiver.key_bitmap()[0], 0);
    }

    #[test]
    fn focus_release_flag_drops_held_keys() {
        let mut receiver = Receiver::new();
        collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 10,
                    seq: 1,
                    ..Header::default()
                },
                &[],
                &[key_event(0x04, true, 1)],
            ),
        );

        let actions = collect(
            &mut receiver,
            &build(
                Header {
                    flags: flags::FOCUS_RELEASE,
                    session_id: 10,
                    seq: 2,
                    ..Header::default()
                },
                &[],
                &[],
            ),
        );
        assert_eq!(actions, vec![Action::ReleaseAll]);
        assert_eq!(receiver.key_bitmap()[0], 0);
    }

    #[test]
    fn hostile_positions_neither_panic_nor_escape_the_screen() {
        let mut receiver = Receiver::new();
        collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 11,
                    seq: 1,
                    pos_x: i32::MAX - 1,
                    ..Header::default()
                },
                &[],
                &[],
            ),
        );
        let actions = collect(
            &mut receiver,
            &build(
                Header {
                    session_id: 11,
                    seq: 2,
                    pos_x: i32::MIN + 1,
                    ..Header::default()
                },
                &[],
                &[],
            ),
        );
        // 极端值来自网络，既不能让接收端 panic，也不能把光标甩出屏幕。
        assert_eq!(actions.len(), 1);
        let Action::MouseTo { x, y, .. } = actions[0] else {
            panic!("应当是一次落位");
        };
        assert_eq!((x, y), (0, 0), "落点必须钳在量程内");
    }
}
