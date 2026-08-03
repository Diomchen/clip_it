//! 输入捕获：平台后端接口与事件表示。
//!
//! 捕获后端运行在专用 OS 线程上，把系统事件打包成 64 位塞进 [`crate::kvm::ring`]，
//! 由网络线程取出组包。回调里**只做打包和入队**，不做序列化、不做 I/O、不加锁
//! （`docs/kvm-design.md` §5、§6）。

use anyhow::Result;

use super::ring::Producer;

/// 打在自己注入事件上的标记，捕获侧据此放行，避免 A→B 的注入被 B 捕获后再发回
/// A 形成回环风暴。macOS 用 `EVENT_SOURCE_USER_DATA` 承载，Windows 用
/// `SendInput` 的 `dwExtraInfo`（见 [`INJECTED_TAG`]）。
pub const INJECTED_MARKER: i64 = 0x_C1_1B_17_01;

/// [`INJECTED_MARKER`] 的 Windows 形态。
///
/// Raw Input 的 `ulExtraInformation` / `ExtraInformation` 只有 32 位，标记必须
/// 完整装得下，`windows.rs` 里有一条测试守着这个前提。低级钩子那一侧不需要它——
/// 系统自带 `LLMHF_INJECTED` / `LLKHF_INJECTED` 标志，但 Raw Input 不参与钩子链，
/// 拿不到那个标志，因此捕获路径必须靠这个自带标记来过滤回环。
#[cfg(target_os = "windows")]
pub const INJECTED_TAG: u32 = INJECTED_MARKER as u32;

#[cfg(target_os = "macos")]
mod macos;
pub mod platform;
#[cfg(target_os = "windows")]
mod windows;

/// 捕获到的一个原始输入事件。
///
/// 与线协议的 [`crate::kvm::wire::InputEvent`] 区别在于：这里保留鼠标位移，
/// 由发送端累加成 `cum_x/cum_y` 之后才上线（位移不占线上的事件槽）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    /// 相对位移，来自 HID 报文的原始 delta，不含指针加速的二次处理。
    Motion { dx: i16, dy: i16 },
    /// 鼠标按钮。1 = 左，2 = 右，3 = 中，4/5 = 侧键。
    Button { button: u16, down: bool },
    /// 滚轮。120 为一格，支持高分辨率滚轮的细分值。
    Wheel { dx: i16, dy: i16 },
    /// 键盘。`hid` 为 HID Usage ID（见 [`crate::kvm::keymap`]）。
    Key { hid: u16, down: bool, repeat: bool },
}

mod kind {
    pub const MOTION: u8 = 0;
    pub const BUTTON: u8 = 1;
    pub const WHEEL: u8 = 2;
    pub const KEY: u8 = 3;
}

mod bits {
    pub const DOWN: u8 = 1 << 0;
    pub const REPEAT: u8 = 1 << 1;
}

impl CaptureEvent {
    /// 打包成 64 位，使环形队列可以只用 `AtomicU64` 实现。
    ///
    /// 布局：`[kind:8][flags:8][a:16][b:16][保留:16]`
    pub fn pack(self) -> u64 {
        let (kind, flags, a, b) = match self {
            Self::Motion { dx, dy } => (kind::MOTION, 0, dx as u16, dy as u16),
            Self::Button { button, down } => {
                (kind::BUTTON, if down { bits::DOWN } else { 0 }, button, 0)
            }
            Self::Wheel { dx, dy } => (kind::WHEEL, 0, dx as u16, dy as u16),
            Self::Key { hid, down, repeat } => {
                let mut flags = 0;
                if down {
                    flags |= bits::DOWN;
                }
                if repeat {
                    flags |= bits::REPEAT;
                }
                (kind::KEY, flags, hid, 0)
            }
        };
        u64::from(kind) << 56 | u64::from(flags) << 48 | u64::from(a) << 32 | u64::from(b) << 16
    }

    /// 从 64 位还原。未知的 kind 返回 `None`，由调用方丢弃。
    pub fn unpack(value: u64) -> Option<Self> {
        let kind = (value >> 56) as u8;
        let flags = (value >> 48) as u8;
        let a = (value >> 32) as u16;
        let b = (value >> 16) as u16;
        let down = flags & bits::DOWN != 0;
        match kind {
            kind::MOTION => Some(Self::Motion {
                dx: a as i16,
                dy: b as i16,
            }),
            kind::BUTTON => Some(Self::Button { button: a, down }),
            kind::WHEEL => Some(Self::Wheel {
                dx: a as i16,
                dy: b as i16,
            }),
            kind::KEY => Some(Self::Key {
                hid: a,
                down,
                repeat: flags & bits::REPEAT != 0,
            }),
            _ => None,
        }
    }
}

/// 平台捕获后端。
pub trait Capture: Send {
    /// 启动捕获线程，事件投递到 `sink`。
    fn start(&mut self, sink: Producer) -> Result<()>;

    /// 是否吞掉本机输入。焦点在远端时为 `true`。
    ///
    /// 实现必须保证：本方法可以从任意线程调用，且**不会阻塞捕获回调**。
    fn set_suppress(&self, suppress: bool);

    /// 停止捕获并恢复本机输入。实现必须保证即使调用方 panic，
    /// 本机输入也不会被永久锁死（`docs/kvm-design.md` §8.4）。
    fn stop(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(event: CaptureEvent) {
        assert_eq!(
            CaptureEvent::unpack(event.pack()),
            Some(event),
            "{event:?} 打包往返失败"
        );
    }

    #[test]
    fn every_variant_round_trips() {
        round_trip(CaptureEvent::Motion { dx: 12, dy: -34 });
        round_trip(CaptureEvent::Button {
            button: 2,
            down: true,
        });
        round_trip(CaptureEvent::Button {
            button: 5,
            down: false,
        });
        round_trip(CaptureEvent::Wheel { dx: 0, dy: 120 });
        round_trip(CaptureEvent::Key {
            hid: 0x04,
            down: true,
            repeat: false,
        });
        round_trip(CaptureEvent::Key {
            hid: 0xE3,
            down: true,
            repeat: true,
        });
    }

    #[test]
    fn negative_and_extreme_deltas_survive() {
        round_trip(CaptureEvent::Motion {
            dx: i16::MIN,
            dy: i16::MAX,
        });
        round_trip(CaptureEvent::Wheel {
            dx: i16::MAX,
            dy: i16::MIN,
        });
        round_trip(CaptureEvent::Motion { dx: -1, dy: -1 });
    }

    #[test]
    fn key_flags_are_independent() {
        // repeat 位不能污染 down 位，反之亦然。
        let up_repeat = CaptureEvent::Key {
            hid: 0x04,
            down: false,
            repeat: true,
        };
        round_trip(up_repeat);
        let down_once = CaptureEvent::Key {
            hid: 0x04,
            down: true,
            repeat: false,
        };
        round_trip(down_once);
        assert_ne!(up_repeat.pack(), down_once.pack());
    }

    #[test]
    fn unknown_kind_is_rejected() {
        let bogus = 0xFF_u64 << 56;
        assert_eq!(CaptureEvent::unpack(bogus), None);
    }

    #[test]
    fn distinct_events_pack_distinctly() {
        // Motion{0,0} 与 Button{0,up} 必须可区分，否则队列里会张冠李戴。
        assert_ne!(
            CaptureEvent::Motion { dx: 0, dy: 0 }.pack(),
            CaptureEvent::Button {
                button: 0,
                down: false
            }
            .pack()
        );
    }
}
