//! KVM 会话状态机。
//!
//! 把捕获事件、网络包和注入动作串成一个完整的会话，并处理跨屏切换中那些
//! 「不做就会出人命」的细节（`docs/kvm-design.md` §8）：
//!
//! - **切换前释放本机物理按下的键**。用户按住 Shift 划过屏幕边缘时，抬起事件
//!   会被抑制吞掉，本机的操作系统就永远认为 Shift 还按着。必须在切走的瞬间
//!   由我们自己补上抬起。
//! - **把持键状态带到对端**。同一个 Shift 在对端要保持按下，否则跨屏后大小写
//!   就断了。
//! - **看门狗**。被控端在数据流中断后必须自行放开一切，不能等对端来救。
//! - **强制夺回热键**。任何情况下用户都要能把控制权抢回本机。
//!
//! 时间由调用方以单调微秒传入，而不是内部读时钟——这样整套切换与超时逻辑
//! 都能在测试里被精确驱动。

use anyhow::Result;
use uuid::Uuid;

use super::{
    capture::CaptureEvent,
    inject::{Inject, Injector},
    keymap::usage,
    layout::{Cursor, Decision, Edge, Layout},
    net::{self, Sender},
    wire::{Action, EventKind, KEYFRAME_LEN, MAX_EVENTS, POSITION_SCALE, state},
};

/// 被控端多久收不到包就自行放开一切。
pub const WATCHDOG_TIMEOUT_MICROS: u64 = 500_000;

/// 控制端多久收不到对端回应就把焦点收回本机。
///
/// 比被控端的超时宽松：控制端只在切走之后才开始计时，而对端可能正忙于建立会话。
/// 但绝不能没有上限——对端没启动、崩溃或掉线时，本机输入会被一直抑制着发进虚空，
/// 用户除了记得夺回热键之外没有任何出路。
pub const PEER_SILENCE_TIMEOUT_MICROS: u64 = 1_000_000;

/// 对端多久没吭声就认为它不可达，此时不再把焦点交出去。
///
/// 空闲保活是 200 ms 一次，因此这个窗口足够容忍偶发丢包。
pub const PEER_PRESENCE_TIMEOUT_MICROS: u64 = 1_000_000;

/// 空闲保活间隔。两端无论焦点在哪都持续互发，用来回答一个问题：对端还在吗。
pub const KEEPALIVE_INTERVAL_MICROS: u64 = 200_000;

/// 双击同一个 Ctrl 的最大间隔，超过就不算热键。
pub const HOTKEY_WINDOW_MICROS: u64 = 300_000;

/// 焦点在哪台机器上。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// 输入留在本机。
    Local,
    /// 输入被转发给 `peer`，本机输入被抑制。
    Remote(Uuid),
}

/// 会话需要向外发送数据包的出口。
pub trait Transport {
    fn send(&mut self, bytes: &[u8]) -> Result<()>;
}

/// 会话对外产生的副作用中，唯一不走 `Transport` 与 `Injector` 的那一个：
/// 通知捕获后端是否吞掉本机输入。
pub trait Suppressor {
    fn set_suppress(&mut self, suppress: bool);
}

pub struct Session<T: Transport, B: Inject, S: Suppressor> {
    focus: Focus,
    layout: Layout,
    sender: Sender,
    incoming: net::Session,
    injector: Injector<B>,
    transport: T,
    suppressor: S,
    /// 本机物理按下的键，用于切走时补抬起。
    local_held: [u8; KEYFRAME_LEN],
    /// 最近一次收到对端输入包的时刻；仅用于看门狗判活。
    last_inbound_micros: Option<u64>,
    /// 最近一次收到对端**任何**有效包的时刻。
    ///
    /// 与 `last_inbound_micros` 的区别：那个会被接收端看门狗清空（用来表达
    /// 「已经不算被控了」），这个不会，因此控制端可以拿它判断对端是否还活着。
    last_peer_micros: Option<u64>,
    /// 本机接管对端的时刻，作为对端沉默计时的起点。
    took_over_micros: u64,
    /// 上一次发出空闲保活的时刻；`None` 表示还没发过。
    last_keepalive_micros: Option<u64>,
    /// 像素位移换算成归一化单位时的余数，逐次累加而不是直接丢弃。
    ///
    /// 1920 宽的屏幕上 1 px 约合 34.1 个归一化单位，整数除法每次丢掉 0.1，
    /// 约 0.3% 的系统性偏差——那正是我们要消除的漂移，不能在换算这一步又引进来。
    motion_remainder: (i32, i32),
    /// 是否接受对端的输入。
    ///
    /// 把焦点交还之后必须置否：此时对端已经拿回控制权，而链路上还可能有在途的
    /// 包。继续注入会让两台机器的光标互相打架。要等对端再次发来焦点交接事件，
    /// 才重新开始接受输入。
    accepting_input: bool,
    /// 热键检测：上一次 Ctrl 抬起的时刻。
    last_ctrl_release_micros: Option<u64>,
}

impl<T: Transport, B: Inject, S: Suppressor> Session<T, B, S> {
    pub fn new(
        layout: Layout,
        sender: Sender,
        key: [u8; 32],
        injector: Injector<B>,
        transport: T,
        suppressor: S,
    ) -> Self {
        Self {
            focus: Focus::Local,
            layout,
            sender,
            incoming: net::Session::new(key),
            injector,
            transport,
            suppressor,
            local_held: [0; KEYFRAME_LEN],
            last_inbound_micros: None,
            last_peer_micros: None,
            took_over_micros: 0,
            last_keepalive_micros: None,
            motion_remainder: (0, 0),
            accepting_input: true,
            last_ctrl_release_micros: None,
        }
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn cursor(&self) -> Cursor {
        self.layout.cursor()
    }

    /// 当前是否正在被对端控制。
    pub fn is_controlled(&self) -> bool {
        self.accepting_input && self.last_inbound_micros.is_some()
    }

    /// 对端最近是否还在回应。
    ///
    /// 焦点交出去之前必须先问这一句。只看几何位置就切换的话，对端没运行时把
    /// 光标推到边缘（够右侧滚动条、甩向屏幕角落这类日常动作）就会交出焦点，
    /// 本机输入被抑制着发进虚空，只能靠夺回热键救回来——那条热键是容错兜底，
    /// 不该出现在日常路径上。对端不可达时，边缘就该像普通屏幕边缘一样挡住光标。
    pub fn peer_is_present(&self, now_micros: u64) -> bool {
        self.last_peer_micros
            .is_some_and(|last| now_micros.saturating_sub(last) < PEER_PRESENCE_TIMEOUT_MICROS)
    }

    /// 处理一个本机捕获到的事件。
    pub fn on_capture(&mut self, event: CaptureEvent, now_micros: u64) -> Result<()> {
        self.track_local(event);
        if self.check_hotkey(event, now_micros)? {
            return Ok(());
        }

        match self.focus {
            Focus::Local => self.handle_local(event, now_micros),
            Focus::Remote(_) => self.forward(event),
        }
    }

    /// 处理一个收到的输入包。
    pub fn on_packet(&mut self, bytes: &[u8], now_micros: u64) -> Result<()> {
        let mut actions = Vec::new();
        let accepted = self
            .incoming
            .ingest(bytes, |action| actions.push(action))
            .map_err(|error| anyhow::anyhow!("解析输入包失败: {error}"))?;
        let Some(packet) = accepted else {
            // 被抗重放窗口拒绝：重复或过旧的包，不算「对端还活着」的证据。
            return Ok(());
        };
        // 任何通过校验的包都证明对端还在。
        self.last_peer_micros = Some(now_micros);
        if packet.header.has(super::wire::flags::HEARTBEAT) {
            // 空闲保活只回答「对端在不在」，不代表本机正在被控制。混为一谈会让
            // 一台没人操作的机器仅仅因为收到保活就自认被控，并开始回心跳。
            return Ok(());
        }
        self.last_inbound_micros = Some(now_micros);

        for action in actions {
            // 焦点交接不是可注入的输入，必须在到达注入器之前拦下来。
            if let Action::Input(event) = action
                && event.kind == EventKind::Focus
            {
                self.accept_focus(event)?;
                continue;
            }
            // 已经把焦点交还给对端后，在途的包一律丢弃。
            if !self.accepting_input {
                continue;
            }
            if let Action::MouseTo { x, y, dx, dy } = action {
                self.land_cursor(x, y, dx, dy)?;
                continue;
            }
            self.injector.apply(action)?;
        }
        Ok(())
    }

    /// 把归一化的绝对位置换算成本机像素并落位。
    ///
    /// 换算在会话层做而不是注入层：只有这里知道本机屏幕尺寸，而两端分辨率不同
    /// 正是要用归一化坐标的原因。
    fn land_cursor(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        let screen = self.layout.screen();
        let px = scale_to_pixels(x, screen.width);
        let py = scale_to_pixels(y, screen.height);
        let pixel_dx = scale_to_pixels(dx, screen.width);
        let pixel_dy = scale_to_pixels(dy, screen.height);
        self.injector.mouse_to(px, py, pixel_dx, pixel_dy)?;
        // 被控期间也要跟踪光标，否则光标顶到本机边缘时无法把焦点交还，用户就
        // 只能靠热键回去。用**真实**位移而不是落点差值：落点被钳在屏幕内，
        // 顶到边缘后差值恒为 0，「还在朝外推」这个信号就没了。
        self.track_injected_motion(pixel_dx, pixel_dy)
    }

    /// 对端把控制权交给了本机。
    fn accept_focus(&mut self, event: super::wire::InputEvent) -> Result<()> {
        let edge = Edge::from_index(event.focus_edge_index());
        let entry = self
            .layout
            .entry_from_fraction(edge, event.focus_fraction());
        self.layout.place(entry);
        self.accepting_input = true;
        // 焦点回到本机：如果我们之前在控制对方，现在必须停手。
        if matches!(self.focus, Focus::Remote(_)) {
            self.focus = Focus::Local;
            self.suppressor.set_suppress(false);
        }
        self.injector.set_cursor_visible(true)?;
        self.injector.warp(entry.x, entry.y)
    }

    /// 被控期间跟踪注入的光标；顶到通往对端的边就把焦点交还。
    fn track_injected_motion(&mut self, dx: i32, dy: i32) -> Result<()> {
        if !matches!(self.focus, Focus::Local) {
            return Ok(());
        }
        let Decision::Switch { edge, .. } = self.layout.advance(dx, dy) else {
            return Ok(());
        };
        // 光标从本机退了出去：把控制权还给对端，并告诉它从哪条边进入。
        let fraction = self.layout.fraction_along(edge);
        self.accepting_input = false;
        self.last_inbound_micros = None;
        self.injector.release_all()?;
        self.hand_focus_over(edge.opposite(), fraction)
    }

    /// 发出一个焦点交接事件。`peer_edge` 是**对端**的进入边。
    fn hand_focus_over(&mut self, peer_edge: Edge, fraction: f32) -> Result<()> {
        let code = (fraction.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
        let staged = self.sender.stage(
            EventKind::Focus,
            code,
            peer_edge.index() << state::EDGE_SHIFT,
        );
        self.emit(&[staged], 0)
    }

    /// 周期性推进：看门狗与保活。应当以不低于 100 Hz 的频率调用。
    pub fn tick(&mut self, now_micros: u64) -> Result<()> {
        if let Some(last) = self.last_inbound_micros
            && now_micros.saturating_sub(last) >= WATCHDOG_TIMEOUT_MICROS
        {
            // 对端失联：放开一切。宁可多放一次，也不能让键卡住。
            self.last_inbound_micros = None;
            self.injector.release_all()?;
        }

        if matches!(self.focus, Focus::Remote(_)) {
            // 控制端的对称保护：对端一直不吭声就把焦点收回来。没有这一条，
            // 对端未启动或掉线时本机输入会被无限期抑制并发进虚空，用户只能靠
            // 记得夺回热键自救。
            let last_heard = self.last_peer_micros.unwrap_or(self.took_over_micros);
            if now_micros.saturating_sub(last_heard) >= PEER_SILENCE_TIMEOUT_MICROS {
                eprintln!("对端超过 1 秒没有回应，已把控制权收回本机");
                return self.return_to_local();
            }
            self.emit(&[], net::heartbeat_flags())?;
        } else if self.keepalive_due(now_micros) {
            // 被控端回一个心跳，或空闲时主动探活。前者让控制端知道本机还活着——
            // 不回的话上面那条保护永远看不到证据，会在正常使用中误把焦点收回去；
            // 后者回答「对端在不在」，边缘要不要交出焦点就靠它。
            //
            // 两者都必须限速。`tick()` 每 10 ms 跑一次，不限速就是 100 包/秒，
            // 而 200 ms 一次已经足够判活。
            self.last_keepalive_micros = Some(now_micros);
            self.emit(&[], net::heartbeat_flags())?;
        }
        Ok(())
    }

    fn keepalive_due(&self, now_micros: u64) -> bool {
        self.last_keepalive_micros
            .is_none_or(|last| now_micros.saturating_sub(last) >= KEEPALIVE_INTERVAL_MICROS)
    }

    /// 无条件把焦点收回本机。热键、看门狗与用户操作都走这里。
    pub fn return_to_local(&mut self) -> Result<()> {
        if self.focus == Focus::Local {
            return Ok(());
        }
        // 先告诉对端放手，再解除本机抑制：顺序反了会有一小段两边同时响应的窗口。
        self.emit(&[], super::wire::flags::FOCUS_RELEASE)?;
        self.focus = Focus::Local;
        self.suppressor.set_suppress(false);
        self.layout.place(self.layout.cursor());
        self.injector.set_cursor_visible(true)
    }

    fn handle_local(&mut self, event: CaptureEvent, now_micros: u64) -> Result<()> {
        let CaptureEvent::Motion { dx, dy } = event else {
            // 焦点在本机时，除了移动之外的事件由操作系统自己处理，不需要我们做什么。
            return Ok(());
        };

        match self.layout.advance(i32::from(dx), i32::from(dy)) {
            Decision::Stay => Ok(()),
            Decision::Prewarm { .. } => self.emit(&[], super::wire::flags::PREWARM),
            // 对端不可达时不交出焦点：光标停在边缘，跟普通屏幕边缘一样。
            Decision::Switch { .. } if !self.peer_is_present(now_micros) => Ok(()),
            Decision::Switch { peer, edge, .. } => self.switch_to(peer, edge, now_micros),
        }
    }

    /// 切换到对端。这是整个状态机里最容易出错的一步。
    fn switch_to(&mut self, peer: Uuid, edge: Edge, now_micros: u64) -> Result<()> {
        // 1. 把本机物理按下的键在本机放开，否则抬起事件会被抑制吞掉，
        //    本机的操作系统会永远认为它们还按着。
        let held = self.local_held;
        for (index, byte) in held.iter().enumerate() {
            let mut bits = *byte;
            while bits != 0 {
                let bit = bits.trailing_zeros();
                bits &= !(1 << bit);
                let hid = (index * 8 + bit as usize) as u16;
                self.injector.apply(Action::KeyReconcile {
                    code: hid,
                    down: false,
                })?;
            }
        }
        // 这些抬起是我们自己注入的，带回环标记、会被捕获侧过滤掉，`track_local`
        // 永远看不到它们。不在这里清空的话，按住过的键会永久留在模型里，一次次
        // 累积，最终撑爆单包的事件上限。
        self.local_held = [0; KEYFRAME_LEN];

        // 2. 告诉对端光标从它的哪条边、哪个位置进入。用比例而非像素，
        //    两端分辨率不同也能落在视觉上对应的位置。
        let fraction = self.layout.fraction_along(edge);
        let code = (fraction.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
        let mut events = vec![self.sender.stage(
            EventKind::Focus,
            code,
            edge.opposite().index() << state::EDGE_SHIFT,
        )];

        // 3. 把持键状态带到对端：同一个 Shift 在对端要保持按下。
        //    单包装不下时优先保证焦点交接送达——那是切换本身，漏了会让两端状态
        //    分叉；漏掉的按键由 100 ms 一次的关键帧补齐（§7.3）。
        for (index, byte) in held.iter().enumerate() {
            let mut bits = *byte;
            while bits != 0 {
                let bit = bits.trailing_zeros();
                bits &= !(1 << bit);
                if events.len() >= MAX_EVENTS {
                    break;
                }
                let hid = (index * 8 + bit as usize) as u16;
                events.push(self.sender.stage(kind_for(hid), hid, state::DOWN));
            }
        }
        // 4. 交接包发出去之后才真正切换状态。反过来的话，组包或发送一旦失败，
        //    本机输入已经被抑制、对端却什么都没收到，用户会被压住直到看门狗
        //    在一秒后把他捞回来——每次跨屏都来一次，就是「卡住」的手感。
        self.emit(&events, super::wire::flags::KEYFRAME)?;
        self.focus = Focus::Remote(peer);
        self.suppressor.set_suppress(true);
        // 焦点在对端时本机光标该消失：用户正看着对面那一个，两个都亮着会分不清
        // 哪个是活的。失败不致命，不能因此中断切换。
        if let Err(error) = self.injector.set_cursor_visible(false) {
            eprintln!("隐藏本机光标失败: {error:#}");
        }
        // 对端沉默计时从接管这一刻起算。
        self.took_over_micros = now_micros;
        self.last_peer_micros = None;
        Ok(())
    }

    fn forward(&mut self, event: CaptureEvent) -> Result<()> {
        match event {
            CaptureEvent::Motion { dx, dy } => {
                let (nx, ny) = self.normalize_motion(i32::from(dx), i32::from(dy));
                self.sender.move_by(nx, ny);
                self.emit(&[], 0)
            }
            CaptureEvent::Button { button, down } => {
                let staged = self.sender.stage(
                    EventKind::Button,
                    button,
                    if down { state::DOWN } else { 0 },
                );
                self.emit(&[staged], 0)
            }
            CaptureEvent::Wheel { dx, dy } => {
                let mut events = Vec::new();
                if dy != 0 {
                    events.push(self.stage_wheel(dy, false));
                }
                if dx != 0 {
                    events.push(self.stage_wheel(dx, true));
                }
                self.emit(&events, 0)
            }
            CaptureEvent::Key { hid, down, repeat } => {
                let mut flags = if down { state::DOWN } else { 0 };
                if repeat {
                    flags |= state::REPEAT;
                }
                let staged = self.sender.stage(kind_for(hid), hid, flags);
                self.emit(&[staged], 0)
            }
        }
    }

    /// 本机像素位移 → 归一化单位，余数累加不丢弃。
    fn normalize_motion(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let screen = self.layout.screen();
        let (nx, rx) = split_scale(dx, screen.width, self.motion_remainder.0);
        let (ny, ry) = split_scale(dy, screen.height, self.motion_remainder.1);
        self.motion_remainder = (rx, ry);
        (nx, ny)
    }

    fn stage_wheel(&mut self, delta: i16, horizontal: bool) -> super::wire::InputEvent {
        // 滚动量按 i16 位模式存进 code 字段，由 `InputEvent::wheel_delta` 取回。
        self.sender.stage(
            EventKind::Wheel,
            delta as u16,
            if horizontal {
                state::WHEEL_HORIZONTAL
            } else {
                0
            },
        )
    }

    fn emit(&mut self, events: &[super::wire::InputEvent], flags: u8) -> Result<()> {
        let bytes = self
            .sender
            .build(events, flags)
            .map_err(|error| anyhow::anyhow!("组装输入包失败: {error}"))?;
        self.transport.send(bytes)
    }

    /// 记录本机物理按键状态。注意这与 `Injector` 追踪的是两回事：
    /// 那个记的是「我们注入了什么」，这个记的是「用户真的按着什么」。
    fn track_local(&mut self, event: CaptureEvent) {
        let CaptureEvent::Key { hid, down, .. } = event else {
            return;
        };
        if usize::from(hid) >= KEYFRAME_LEN * 8 {
            return;
        }
        let index = usize::from(hid) / 8;
        let bit = 1_u8 << (usize::from(hid) % 8);
        if down {
            self.local_held[index] |= bit;
        } else {
            self.local_held[index] &= !bit;
        }
    }

    /// 双击 Ctrl 强制把焦点收回本机。返回 `true` 表示本次事件已被热键消费。
    fn check_hotkey(&mut self, event: CaptureEvent, now_micros: u64) -> Result<bool> {
        let CaptureEvent::Key {
            hid, down: false, ..
        } = event
        else {
            return Ok(false);
        };
        if hid != usage::LEFT_CONTROL && hid != usage::RIGHT_CONTROL {
            return Ok(false);
        }

        let double_tapped = self
            .last_ctrl_release_micros
            .is_some_and(|last| now_micros.saturating_sub(last) <= HOTKEY_WINDOW_MICROS);
        if double_tapped {
            self.last_ctrl_release_micros = None;
            self.return_to_local()?;
            return Ok(true);
        }
        self.last_ctrl_release_micros = Some(now_micros);
        Ok(false)
    }
}

/// 像素位移 → 归一化单位，返回（整数部分，留到下次的余数）。
fn split_scale(delta: i32, span: i32, remainder: i32) -> (i32, i32) {
    let span = (span - 1).max(1);
    let total = i64::from(delta) * i64::from(POSITION_SCALE) + i64::from(remainder);
    let quotient = total / i64::from(span);
    let rest = total % i64::from(span);
    (quotient as i32, rest as i32)
}

/// 归一化坐标 → 本机像素。
fn scale_to_pixels(value: i32, span: i32) -> i32 {
    let span = i64::from((span - 1).max(1));
    ((i64::from(value) * span) / i64::from(POSITION_SCALE)) as i32
}

/// 修饰键与普通键在线上用不同的 kind，便于接收端区分处理。
fn kind_for(hid: u16) -> EventKind {
    if (usage::LEFT_CONTROL..=usage::RIGHT_GUI).contains(&hid) {
        EventKind::Modifier
    } else {
        EventKind::Key
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::kvm::{
        layout::{Edge, Link, Screen},
        wire::{Header, MAX_PACKET_LEN, decode, encode, flags},
    };

    const KEY: [u8; 32] = [5; 32];

    #[derive(Default)]
    struct RecordingTransport {
        packets: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl Transport for RecordingTransport {
        fn send(&mut self, bytes: &[u8]) -> Result<()> {
            self.packets.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingInject {
        keys: Arc<Mutex<Vec<(u16, bool)>>>,
        warps: Arc<Mutex<Vec<(i32, i32)>>>,
        landings: Arc<Mutex<Vec<(i32, i32)>>>,
        cursor_visible: Arc<Mutex<Vec<bool>>>,
    }

    impl Inject for RecordingInject {
        fn mouse_to(&mut self, x: i32, y: i32, _dx: i32, _dy: i32) -> Result<()> {
            self.landings.lock().unwrap().push((x, y));
            Ok(())
        }
        fn button(&mut self, _button: u16, _down: bool) -> Result<()> {
            Ok(())
        }
        fn wheel(&mut self, _delta: i16, _horizontal: bool) -> Result<()> {
            Ok(())
        }
        fn key(&mut self, hid: u16, down: bool) -> Result<()> {
            self.keys.lock().unwrap().push((hid, down));
            Ok(())
        }
        fn warp(&mut self, x: i32, y: i32) -> Result<()> {
            self.warps.lock().unwrap().push((x, y));
            Ok(())
        }
        fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
            self.cursor_visible.lock().unwrap().push(visible);
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingSuppressor {
        states: Arc<Mutex<Vec<bool>>>,
    }

    impl Suppressor for RecordingSuppressor {
        fn set_suppress(&mut self, suppress: bool) {
            self.states.lock().unwrap().push(suppress);
        }
    }

    struct Harness {
        session: Session<RecordingTransport, RecordingInject, RecordingSuppressor>,
        packets: Arc<Mutex<Vec<Vec<u8>>>>,
        injected_keys: Arc<Mutex<Vec<(u16, bool)>>>,
        warps: Arc<Mutex<Vec<(i32, i32)>>>,
        landings: Arc<Mutex<Vec<(i32, i32)>>>,
        cursor_visible: Arc<Mutex<Vec<bool>>>,
        suppress_states: Arc<Mutex<Vec<bool>>>,
        peer: Uuid,
        /// 模拟一个持续存在的对端。每次新建会让 seq 从头开始，
        /// 那样的包会被抗重放窗口正确拒绝。
        peer_link: Sender,
    }

    fn harness() -> Harness {
        let peer = Uuid::from_u128(7);
        let layout = Layout::new(
            Screen {
                width: 1920,
                height: 1080,
            },
            vec![Link {
                edge: Edge::Right,
                peer,
                offset: 0,
            }],
            24,
        );
        let packets = Arc::new(Mutex::new(Vec::new()));
        let injected_keys = Arc::new(Mutex::new(Vec::new()));
        let warps = Arc::new(Mutex::new(Vec::new()));
        let landings = Arc::new(Mutex::new(Vec::new()));
        let cursor_visible = Arc::new(Mutex::new(Vec::new()));
        let suppress_states = Arc::new(Mutex::new(Vec::new()));
        let session = Session::new(
            layout,
            Sender::new(1, KEY),
            KEY,
            Injector::new(RecordingInject {
                keys: Arc::clone(&injected_keys),
                warps: Arc::clone(&warps),
                landings: Arc::clone(&landings),
                cursor_visible: Arc::clone(&cursor_visible),
            }),
            RecordingTransport {
                packets: Arc::clone(&packets),
            },
            RecordingSuppressor {
                states: Arc::clone(&suppress_states),
            },
        );
        Harness {
            session,
            packets,
            injected_keys,
            warps,
            landings,
            cursor_visible,
            suppress_states,
            peer,
            peer_link: Sender::new(999, KEY),
        }
    }

    fn key_event(hid: u16, down: bool) -> CaptureEvent {
        CaptureEvent::Key {
            hid,
            down,
            repeat: false,
        }
    }

    /// 把光标推到右边缘并越过阈值。
    /// 让会话认为对端在线。
    ///
    /// 跨屏切换以此为前提：对端不可达时边缘不再交出焦点，因此凡是要测切换的
    /// 用例都得先走这一步。
    /// 对端把焦点交给本机，光标从 `edge` 的 `fraction` 处进入。
    ///
    /// 绝对定位下这一步不能省：被控端的光标位置由控制端独家决定，不先交接的话
    /// 两端对「光标在哪」的认知没有共同起点。
    fn peer_takes_over(harness: &mut Harness, edge: Edge, fraction: f32) {
        let code = (fraction.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
        let handoff =
            harness
                .peer_link
                .stage(EventKind::Focus, code, edge.index() << state::EDGE_SHIFT);
        let bytes = harness.peer_link.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        // 控制端的位置模型也要落在同一个入口点上。
        let screen = harness.session.layout.screen();
        let cursor = harness.session.layout.cursor();
        harness.peer_link.set_position(
            i32::try_from(i64::from(cursor.x) * 65_535 / i64::from((screen.width - 1).max(1)))
                .unwrap_or(0),
            i32::try_from(i64::from(cursor.y) * 65_535 / i64::from((screen.height - 1).max(1)))
                .unwrap_or(0),
        );
    }

    /// 对端把光标往右推 `steps` 次，每次约 20 px。
    fn peer_pushes_right(harness: &mut Harness, steps: usize) {
        let screen = harness.session.layout.screen();
        let step = 20 * 65_535 / (screen.width - 1).max(1);
        for _ in 0..steps {
            harness.peer_link.move_by(step, 0);
            let bytes = harness.peer_link.build(&[], 0).unwrap().to_vec();
            harness.session.on_packet(&bytes, 0).unwrap();
        }
    }

    fn announce_peer(harness: &mut Harness, now: u64) {
        let bytes = harness
            .peer_link
            .build(&[], crate::kvm::wire::flags::HEARTBEAT)
            .unwrap()
            .to_vec();
        harness.session.on_packet(&bytes, now).unwrap();
    }

    fn push_across(harness: &mut Harness) {
        announce_peer(harness, 0);
        harness.session.layout.place(Cursor { x: 1919, y: 500 });
        for _ in 0..3 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 10, dy: 0 }, 0)
                .unwrap();
        }
    }

    #[test]
    fn focus_starts_local_and_motion_is_not_forwarded() {
        let mut harness = harness();
        harness.session.layout.place(Cursor { x: 500, y: 500 });
        harness
            .session
            .on_capture(CaptureEvent::Motion { dx: 5, dy: 5 }, 0)
            .unwrap();
        assert_eq!(harness.session.focus(), Focus::Local);
        assert!(
            harness.packets.lock().unwrap().is_empty(),
            "焦点在本机时不应向对端发包"
        );
    }

    #[test]
    fn crossing_the_edge_takes_over_the_peer() {
        let mut harness = harness();
        push_across(&mut harness);
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));
        assert_eq!(
            *harness.suppress_states.lock().unwrap(),
            vec![true],
            "切换后必须开始抑制本机输入"
        );
    }

    #[test]
    fn keys_held_across_the_edge_are_released_locally() {
        // 这是最关键的一条：抬起事件会被抑制吞掉，不补就会卡键。
        let mut harness = harness();
        harness
            .session
            .on_capture(key_event(0xE1, true), 0)
            .unwrap();
        harness.injected_keys.lock().unwrap().clear();

        push_across(&mut harness);

        assert_eq!(
            *harness.injected_keys.lock().unwrap(),
            vec![(0xE1, false)],
            "跨屏时必须在本机补上抬起"
        );
    }

    #[test]
    fn held_modifiers_are_carried_to_the_peer() {
        let mut harness = harness();
        harness
            .session
            .on_capture(key_event(0xE1, true), 0)
            .unwrap();
        push_across(&mut harness);

        let packets = harness.packets.lock().unwrap();
        let last = packets.last().expect("切换时必须发包");
        let decoded = decode(last, &KEY).unwrap();
        assert!(decoded.header.has(flags::KEYFRAME), "切换包必须带关键帧");
        assert!(
            decoded
                .events()
                .iter()
                .any(|event| event.code == 0xE1 && event.is_down()),
            "对端必须知道 Shift 仍然按着"
        );
    }

    #[test]
    fn input_is_forwarded_once_focus_is_remote() {
        let mut harness = harness();
        push_across(&mut harness);
        harness.packets.lock().unwrap().clear();

        harness
            .session
            .on_capture(key_event(0x04, true), 0)
            .unwrap();
        let packets = harness.packets.lock().unwrap();
        assert_eq!(packets.len(), 1);
        let decoded = decode(&packets[0], &KEY).unwrap();
        assert!(
            decoded
                .events()
                .iter()
                .any(|event| event.code == 0x04 && event.is_down())
        );
    }

    #[test]
    fn approaching_the_edge_sends_a_prewarm_packet() {
        let mut harness = harness();
        harness.session.layout.place(Cursor { x: 1850, y: 500 });
        harness
            .session
            .on_capture(CaptureEvent::Motion { dx: 5, dy: 0 }, 0)
            .unwrap();

        let packets = harness.packets.lock().unwrap();
        assert_eq!(packets.len(), 1);
        let decoded = decode(&packets[0], &KEY).unwrap();
        assert!(decoded.header.has(flags::PREWARM));
        assert_eq!(harness.session.focus(), Focus::Local, "预热不改变焦点");
    }

    #[test]
    fn double_tapping_ctrl_forces_focus_home() {
        let mut harness = harness();
        push_across(&mut harness);
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));

        harness
            .session
            .on_capture(key_event(usage::LEFT_CONTROL, false), 1_000)
            .unwrap();
        harness
            .session
            .on_capture(key_event(usage::LEFT_CONTROL, false), 100_000)
            .unwrap();

        assert_eq!(harness.session.focus(), Focus::Local);
        assert_eq!(
            harness.suppress_states.lock().unwrap().last(),
            Some(&false),
            "夺回焦点后必须解除抑制"
        );
    }

    #[test]
    fn slow_ctrl_taps_are_not_a_hotkey() {
        let mut harness = harness();
        push_across(&mut harness);

        harness
            .session
            .on_capture(key_event(usage::LEFT_CONTROL, false), 0)
            .unwrap();
        // 间隔超过窗口：正常使用 Ctrl，不能被误判成夺回热键。
        harness
            .session
            .on_capture(
                key_event(usage::LEFT_CONTROL, false),
                HOTKEY_WINDOW_MICROS + 1,
            )
            .unwrap();
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));
    }

    #[test]
    fn returning_home_tells_the_peer_to_let_go() {
        let mut harness = harness();
        push_across(&mut harness);
        harness.packets.lock().unwrap().clear();

        harness.session.return_to_local().unwrap();
        let packets = harness.packets.lock().unwrap();
        let decoded = decode(packets.last().unwrap(), &KEY).unwrap();
        assert!(decoded.header.has(flags::FOCUS_RELEASE));
    }

    #[test]
    fn watchdog_releases_everything_when_the_stream_dies() {
        let mut harness = harness();
        // 收到一个带按下的包，随后对端失联。
        let mut sender = Sender::new(99, KEY);
        let pressed = sender.stage(EventKind::Key, 0x04, state::DOWN);
        let bytes = sender.build(&[pressed], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 1_000).unwrap();
        assert!(harness.session.is_controlled());
        assert_eq!(*harness.injected_keys.lock().unwrap(), vec![(0x04, true)]);

        harness.injected_keys.lock().unwrap().clear();
        harness
            .session
            .tick(1_000 + WATCHDOG_TIMEOUT_MICROS)
            .unwrap();

        assert!(!harness.session.is_controlled());
        assert_eq!(
            *harness.injected_keys.lock().unwrap(),
            vec![(0x04, false)],
            "看门狗超时必须放开被按住的键"
        );
    }

    #[test]
    fn watchdog_does_not_fire_while_packets_keep_arriving() {
        let mut harness = harness();
        let mut sender = Sender::new(98, KEY);
        let pressed = sender.stage(EventKind::Key, 0x04, state::DOWN);
        let bytes = sender.build(&[pressed], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        harness.injected_keys.lock().unwrap().clear();

        for step in 1..10_u64 {
            let now = step * (WATCHDOG_TIMEOUT_MICROS / 2);
            let bytes = sender.build(&[], 0).unwrap().to_vec();
            harness.session.on_packet(&bytes, now).unwrap();
            harness.session.tick(now).unwrap();
        }
        assert!(harness.session.is_controlled());
        assert!(
            harness.injected_keys.lock().unwrap().is_empty(),
            "数据流正常时不应放开任何键"
        );
    }

    #[test]
    fn replayed_packets_do_not_keep_the_watchdog_alive() {
        // 重放的包被抗重放窗口拒绝，不能被当成「对端还活着」的证据。
        let mut harness = harness();
        let mut sender = Sender::new(97, KEY);
        let bytes = sender.build(&[], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();

        harness.session.on_packet(&bytes, 400_000).unwrap();
        harness.session.tick(WATCHDOG_TIMEOUT_MICROS).unwrap();
        assert!(!harness.session.is_controlled(), "重放不应刷新看门狗计时");
    }

    #[test]
    fn malformed_packets_are_reported_not_applied() {
        let mut harness = harness();
        let mut buffer = [0_u8; MAX_PACKET_LEN];
        let length = encode(
            &mut buffer,
            &Header::default(),
            &[],
            &[],
            None,
            &[0xAA; 32], // 错误的密钥
        )
        .unwrap();

        assert!(harness.session.on_packet(&buffer[..length], 0).is_err());
        assert!(!harness.session.is_controlled());
        assert!(harness.injected_keys.lock().unwrap().is_empty());
    }

    #[test]
    fn wheel_events_carry_signed_deltas_to_the_peer() {
        let mut harness = harness();
        push_across(&mut harness);
        harness.packets.lock().unwrap().clear();

        harness
            .session
            .on_capture(CaptureEvent::Wheel { dx: 0, dy: -120 }, 0)
            .unwrap();
        let packets = harness.packets.lock().unwrap();
        let decoded = decode(packets.last().unwrap(), &KEY).unwrap();
        let wheel = decoded
            .events()
            .iter()
            .find(|event| event.kind == EventKind::Wheel)
            .expect("应当有一个滚轮事件");
        assert_eq!(wheel.wheel_delta(), -120);
        assert!(!wheel.wheel_is_horizontal());
    }

    #[test]
    fn modifiers_are_tagged_as_modifier_kind() {
        assert_eq!(kind_for(usage::LEFT_CONTROL), EventKind::Modifier);
        assert_eq!(kind_for(usage::RIGHT_GUI), EventKind::Modifier);
        assert_eq!(kind_for(0x04), EventKind::Key);
    }

    #[test]
    fn returning_home_when_already_home_is_a_no_op() {
        let mut harness = harness();
        harness.session.return_to_local().unwrap();
        assert!(harness.packets.lock().unwrap().is_empty());
        assert!(harness.suppress_states.lock().unwrap().is_empty());
    }

    #[test]
    fn crossing_tells_the_peer_where_the_cursor_enters() {
        let mut harness = harness();
        announce_peer(&mut harness, 0);
        // 从右边缘中间偏上（y=270，即 1/4 高度）越界。
        harness.session.layout.place(Cursor { x: 1919, y: 270 });
        for _ in 0..3 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 10, dy: 0 }, 0)
                .unwrap();
        }

        let packets = harness.packets.lock().unwrap();
        let decoded = decode(packets.last().unwrap(), &KEY).unwrap();
        let focus = decoded
            .events()
            .iter()
            .find(|event| event.kind == EventKind::Focus)
            .expect("切换包必须携带焦点交接事件");
        // 对端应当从它的左边进入（本机是右边出去）。
        assert_eq!(Edge::from_index(focus.focus_edge_index()), Edge::Left);
        assert!(
            (focus.focus_fraction() - 0.25).abs() < 0.01,
            "沿边比例应当保持，实际 {}",
            focus.focus_fraction()
        );
    }

    #[test]
    fn receiving_focus_warps_the_cursor_to_the_entry_point() {
        let mut harness = harness();
        let mut peer_sender = Sender::new(50, KEY);
        // 对端说：光标从你的左边、半高处进入。
        let handoff = peer_sender.stage(
            EventKind::Focus,
            u16::MAX / 2,
            Edge::Left.index() << state::EDGE_SHIFT,
        );
        let bytes = peer_sender.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();

        let warps = harness.warps.lock().unwrap();
        assert_eq!(warps.len(), 1);
        assert_eq!(warps[0].0, 0, "从左边进入应当贴着左边缘");
        assert!((warps[0].1 - 540).abs() <= 1, "半高应当落在 540 附近");
        assert_eq!(harness.session.cursor().x, 0);
    }

    #[test]
    fn focus_events_are_never_injected_as_keys() {
        // 焦点交接不是可注入的输入；漏到注入器会变成一次乱按键。
        let mut harness = harness();
        let mut peer_sender = Sender::new(51, KEY);
        let handoff = peer_sender.stage(EventKind::Focus, 1234, 0);
        let bytes = peer_sender.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert!(harness.injected_keys.lock().unwrap().is_empty());
    }

    #[test]
    fn being_controlled_hands_focus_back_at_the_edge() {
        // 这条路径之前完全不存在：跨屏过去之后只能靠热键回来。
        let mut harness = harness();
        // 对端先交接焦点（光标从本机左边进入），再持续往右推直到越过右边缘。
        peer_takes_over(&mut harness, Edge::Left, 0.5);
        peer_pushes_right(&mut harness, 120);

        let packets = harness.packets.lock().unwrap();
        let handoff = packets
            .iter()
            .filter_map(|bytes| decode(bytes, &KEY).ok())
            .flat_map(|decoded| decoded.events().to_vec())
            .find(|event| event.kind == EventKind::Focus);
        assert!(
            handoff.is_some(),
            "光标顶出本机边缘时必须把焦点交还，否则用户回不去"
        );
        assert_eq!(
            Edge::from_index(handoff.unwrap().focus_edge_index()),
            Edge::Left,
            "对端应当从它的左边接回光标"
        );
        assert!(
            !harness.session.is_controlled(),
            "交还之后不应再认为自己被控"
        );
    }

    #[test]
    fn handing_focus_back_releases_keys_first() {
        let mut harness = harness();
        harness.session.layout.place(Cursor { x: 1900, y: 500 });

        peer_takes_over(&mut harness, Edge::Left, 0.5);
        let pressed = harness.peer_link.stage(EventKind::Key, 0x04, state::DOWN);
        let bytes = harness.peer_link.build(&[pressed], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        harness.injected_keys.lock().unwrap().clear();

        peer_pushes_right(&mut harness, 120);

        assert_eq!(
            *harness.injected_keys.lock().unwrap(),
            vec![(0x04, false)],
            "交还焦点前必须放开被注入按住的键"
        );
    }

    #[test]
    fn in_flight_packets_after_a_handback_are_ignored() {
        // 交还焦点后链路上还有在途的包；继续注入会让两台机器的光标互相打架。
        let mut harness = harness();
        peer_takes_over(&mut harness, Edge::Left, 0.5);
        peer_pushes_right(&mut harness, 120);
        assert!(!harness.session.is_controlled());
        harness.injected_keys.lock().unwrap().clear();

        // 在途的按键包必须被丢弃。
        let stray = harness.peer_link.stage(EventKind::Key, 0x04, state::DOWN);
        let bytes = harness.peer_link.build(&[stray], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert!(
            harness.injected_keys.lock().unwrap().is_empty(),
            "交还焦点后不应再注入任何输入"
        );

        // 直到对端再次交接焦点，才恢复接受输入。
        let handoff =
            harness
                .peer_link
                .stage(EventKind::Focus, 0, Edge::Left.index() << state::EDGE_SHIFT);
        let bytes = harness.peer_link.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        let resumed = harness.peer_link.stage(EventKind::Key, 0x05, state::DOWN);
        let bytes = harness.peer_link.build(&[resumed], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert_eq!(*harness.injected_keys.lock().unwrap(), vec![(0x05, true)]);
    }

    #[test]
    fn a_silent_peer_gets_the_focus_taken_back() {
        // 对端没启动时最容易撞上：切过去之后本机输入被抑制着发进虚空，
        // 没有这条保护，用户只能靠记得夺回热键自救。
        let mut harness = harness();
        push_across(&mut harness);
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));

        harness
            .session
            .tick(PEER_SILENCE_TIMEOUT_MICROS - 1)
            .unwrap();
        assert_eq!(
            harness.session.focus(),
            Focus::Remote(harness.peer),
            "还没到超时就收回焦点会让正常使用被打断"
        );

        harness.session.tick(PEER_SILENCE_TIMEOUT_MICROS).unwrap();
        assert_eq!(harness.session.focus(), Focus::Local);
        assert_eq!(
            harness.suppress_states.lock().unwrap().last(),
            Some(&false),
            "收回焦点必须同时解除本机输入抑制"
        );
    }

    #[test]
    fn a_replying_peer_keeps_the_focus() {
        let mut harness = harness();
        push_across(&mut harness);

        // 对端持续回心跳：焦点必须一直留在对端，否则正常使用会被莫名打断。
        let mut peer_sender = Sender::new(60, KEY);
        for step in 1..8_u64 {
            let now = step * (PEER_SILENCE_TIMEOUT_MICROS / 2);
            let bytes = peer_sender.build(&[], 0).unwrap().to_vec();
            harness.session.on_packet(&bytes, now).unwrap();
            harness.session.tick(now).unwrap();
        }
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));
    }

    #[test]
    fn a_controlled_session_answers_with_heartbeats() {
        // 被控端不回心跳的话，控制端那条保护永远看不到证据，
        // 会在正常使用中把焦点误收回去。
        let mut harness = harness();
        let mut peer_sender = Sender::new(61, KEY);
        let bytes = peer_sender.build(&[], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert!(harness.session.is_controlled());

        harness.packets.lock().unwrap().clear();
        harness.session.tick(1_000).unwrap();
        assert_eq!(
            harness.packets.lock().unwrap().len(),
            1,
            "被控期间每次 tick 都要回一个心跳"
        );
    }

    #[test]
    fn an_idle_local_session_stays_quiet() {
        // 空闲时靠保活回答「对端在不在」。没有它，程序对对端一无所知，只能等把
        // 焦点交出去之后靠超时才发现对方没运行——而那段时间用户输入是死的。
        let mut harness = harness();
        harness.session.tick(1_000).unwrap();
        assert_eq!(
            harness.packets.lock().unwrap().len(),
            1,
            "会话建立后应当立刻发一次保活，尽快知道对端在不在"
        );

        harness.packets.lock().unwrap().clear();
        harness
            .session
            .tick(1_000 + KEEPALIVE_INTERVAL_MICROS / 2)
            .unwrap();
        assert!(
            harness.packets.lock().unwrap().is_empty(),
            "保活要按间隔发，不能每次 tick 都发"
        );

        harness
            .session
            .tick(1_000 + KEEPALIVE_INTERVAL_MICROS)
            .unwrap();
        assert_eq!(harness.packets.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_unreachable_peer_never_takes_the_focus() {
        // 这是日常使用里最伤的一条：对端没运行时，把光标推到边缘（够右侧滚动条、
        // 甩向屏幕角落）会交出焦点，本机输入被抑制着发进虚空，只能靠夺回热键
        // 救回来。热键是容错兜底，不该出现在日常路径上。
        let mut harness = harness();
        harness.session.layout.place(Cursor { x: 1919, y: 500 });
        for _ in 0..10 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 20, dy: 0 }, 0)
                .unwrap();
        }
        assert_eq!(
            harness.session.focus(),
            Focus::Local,
            "对端不可达时边缘就该像普通屏幕边缘一样挡住光标"
        );
        assert!(
            harness.suppress_states.lock().unwrap().is_empty(),
            "从未抑制过本机输入"
        );
    }

    #[test]
    fn a_peer_that_went_away_stops_accepting_crossings() {
        // 对端曾经在线但已经掉线：保活过期之后就不该再交出焦点。
        let mut harness = harness();
        announce_peer(&mut harness, 0);
        harness.session.layout.place(Cursor { x: 1919, y: 500 });

        let stale = PEER_PRESENCE_TIMEOUT_MICROS;
        for _ in 0..5 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 20, dy: 0 }, stale)
                .unwrap();
        }
        assert_eq!(harness.session.focus(), Focus::Local);
    }

    #[test]
    fn a_keepalive_does_not_make_a_session_think_it_is_controlled() {
        // 保活只回答「对端在不在」。把它当成输入的话，一台没人操作的机器会仅仅
        // 因为收到保活就自认被控。
        let mut harness = harness();
        announce_peer(&mut harness, 0);
        assert!(harness.session.peer_is_present(0));
        assert!(!harness.session.is_controlled());
    }

    #[test]
    fn taking_over_restarts_the_silence_timer() {
        // 计时起点必须是「接管那一刻」而不是会话开始，否则切过去就立刻超时。
        let mut harness = harness();
        harness.session.layout.place(Cursor { x: 1919, y: 500 });
        let late = PEER_SILENCE_TIMEOUT_MICROS * 5;
        announce_peer(&mut harness, late);
        for _ in 0..3 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 10, dy: 0 }, late)
                .unwrap();
        }
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));

        harness.session.tick(late + 1).unwrap();
        assert_eq!(
            harness.session.focus(),
            Focus::Remote(harness.peer),
            "刚接管就被判沉默超时说明计时起点用错了"
        );
    }

    #[test]
    fn crossing_with_many_keys_held_still_builds_a_packet() {
        // 单包最多装 16 个事件。切换包 = 1 个焦点交接 + 每个按住的键一个，
        // 因此按住的键一多就会组装失败——而 `switch_to` 在发包之前就已经把焦点
        // 切走、抑制打开了，于是本机输入被压着、对端什么都没收到，只能等 1 秒后
        // 看门狗把用户捞回来。每次跨屏都来一次，就是「卡住」的手感。
        let mut harness = harness();
        for code in 0x04_u16..0x20 {
            harness
                .session
                .on_capture(key_event(code, true), 0)
                .unwrap();
        }
        push_across(&mut harness);

        assert_eq!(
            harness.session.focus(),
            Focus::Remote(harness.peer),
            "切换必须真的完成"
        );
        let packets = harness.packets.lock().unwrap();
        let last = packets.last().expect("切换必须发出包");
        assert!(decode(last, &KEY).is_ok());
    }

    #[test]
    fn keys_released_on_crossing_are_forgotten() {
        // 跨屏时本机的抬起是我们自己注入的，带回环标记，捕获侧会过滤掉，
        // 因此 `track_local` 永远看不到它。不主动清空的话这些键会永久留在模型里，
        // 一次次累积，最终撑爆单包上限。
        let mut harness = harness();
        harness
            .session
            .on_capture(key_event(0xE1, true), 0)
            .unwrap();
        push_across(&mut harness);
        harness.session.return_to_local().unwrap();

        harness.packets.lock().unwrap().clear();
        announce_peer(&mut harness, 0);
        harness.session.layout.place(Cursor { x: 1919, y: 500 });
        for _ in 0..3 {
            harness
                .session
                .on_capture(CaptureEvent::Motion { dx: 10, dy: 0 }, 0)
                .unwrap();
        }

        let packets = harness.packets.lock().unwrap();
        let decoded = decode(packets.last().unwrap(), &KEY).unwrap();
        // 只看新事件：冗余捎带会重发最近的事件，那是自愈机制的正常行为，
        // 接收端按序号去重。
        let fresh = &decoded.events()[usize::from(decoded.redundant_count)..];
        assert!(
            !fresh
                .iter()
                .any(|event| event.code == 0xE1 && event.kind != EventKind::Focus),
            "上次跨屏已经放开的键不该在下次跨屏时又被当成按着"
        );
    }

    #[test]
    fn the_local_cursor_hides_while_the_peer_has_focus() {
        // 焦点在对端时两个屏幕上都亮着光标的话，用户分不清哪个是活的。
        let mut harness = harness();
        push_across(&mut harness);
        assert_eq!(
            *harness.cursor_visible.lock().unwrap(),
            vec![false],
            "切走时必须隐藏本机光标"
        );

        harness.session.return_to_local().unwrap();
        assert_eq!(
            harness.cursor_visible.lock().unwrap().last(),
            Some(&true),
            "焦点回来必须恢复光标"
        );
    }

    #[test]
    fn a_peer_handoff_also_restores_the_cursor() {
        // 对端主动把焦点交回来时同样要恢复，不能只在热键那条路上恢复。
        let mut harness = harness();
        push_across(&mut harness);
        harness.cursor_visible.lock().unwrap().clear();

        let handoff = harness.peer_link.stage(
            EventKind::Focus,
            0,
            Edge::Right.index() << state::EDGE_SHIFT,
        );
        let bytes = harness.peer_link.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert_eq!(*harness.cursor_visible.lock().unwrap(), vec![true]);
    }

    #[test]
    fn a_controlled_session_rate_limits_its_heartbeats() {
        // tick() 每 10 ms 跑一次，不限速就是 100 包/秒。
        let mut harness = harness();
        let bytes = harness.peer_link.build(&[], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();
        assert!(harness.session.is_controlled());

        harness.packets.lock().unwrap().clear();
        for step in 0..10_u64 {
            harness.session.tick(step * 10_000).unwrap();
        }
        assert_eq!(
            harness.packets.lock().unwrap().len(),
            1,
            "100 ms 内只该发一个心跳"
        );
    }

    #[test]
    fn receiving_focus_while_controlling_stops_controlling() {
        // 双方几乎同时判定要交接时，收到对方的交接必须让本机停手，
        // 否则会出现两台机器互相控制的死锁。
        let mut harness = harness();
        push_across(&mut harness);
        assert_eq!(harness.session.focus(), Focus::Remote(harness.peer));

        let mut peer_sender = Sender::new(54, KEY);
        let handoff = peer_sender.stage(
            EventKind::Focus,
            0,
            Edge::Right.index() << state::EDGE_SHIFT,
        );
        let bytes = peer_sender.build(&[handoff], 0).unwrap().to_vec();
        harness.session.on_packet(&bytes, 0).unwrap();

        assert_eq!(harness.session.focus(), Focus::Local);
        assert_eq!(harness.suppress_states.lock().unwrap().last(), Some(&false));
    }
}
