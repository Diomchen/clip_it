//! 输入注入：平台后端接口与动作分发。
//!
//! [`Injector`] 是平台无关的那一半：它把接收端自愈状态机产出的
//! [`Action`] 翻译成后端调用，并**追踪当前按下的键与按钮**。
//!
//! 追踪不是可选的。跨屏切换、看门狗超时、对端崩溃都会要求「立刻放开一切」，
//! 而此时唯一知道有哪些键还按着的就是这份记录。漏掉一个修饰键，用户就会遇到
//! 「Ctrl 卡住了」——这是同类软件最常见也最恼人的故障
//! （`docs/kvm-design.md` §8.2、§8.4）。

use anyhow::Result;

use super::wire::{Action, EventKind, KEYFRAME_LEN};

pub mod platform;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// 平台注入后端。每个方法都对应一次系统调用级别的注入。
pub trait Inject: Send {
    /// 把光标放到绝对像素位置。`dx`/`dy` 是相对上一次的像素位移，供读原始位移
    /// 的应用使用；平台若无法同时表达绝对位置与位移，以绝对位置为准。
    ///
    /// 用绝对位置而非相对注入，是因为目标系统会在相对位移上叠加自己的指针加速
    /// 曲线，源机与目标机对光标在哪的认知会越走越远（`docs/kvm-design.md` §16.2）。
    fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()>;
    /// 鼠标按钮。1 = 左，2 = 右，3 = 中，4/5 = 侧键。
    fn button(&mut self, button: u16, down: bool) -> Result<()>;
    /// 滚轮，120 为一格。
    fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()>;
    /// 按键，`hid` 为 HID Usage ID。
    fn key(&mut self, hid: u16, down: bool) -> Result<()>;
    /// 把光标直接放到指定绝对位置。焦点交接进入本机时调用。
    fn warp(&mut self, x: i32, y: i32) -> Result<()>;

    /// 显示或隐藏本机光标。
    ///
    /// 焦点在对端时本机光标该消失——用户正看着对面那一个，两个都亮着会分不清
    /// 哪个是活的。实现必须保证任何退出路径都恢复可见，和「绝不让键鼠被永久
    /// 锁死」同等对待（`docs/kvm-design.md` §16.4）。
    fn set_cursor_visible(&mut self, visible: bool) -> Result<()>;
}

/// 让装箱后的后端也能直接用作 [`Injector`] 的后端。
impl Inject for Box<dyn Inject> {
    fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        (**self).mouse_to(x, y, dx, dy)
    }

    fn button(&mut self, button: u16, down: bool) -> Result<()> {
        (**self).button(button, down)
    }

    fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()> {
        (**self).wheel(delta, horizontal)
    }

    fn key(&mut self, hid: u16, down: bool) -> Result<()> {
        (**self).key(hid, down)
    }

    fn warp(&mut self, x: i32, y: i32) -> Result<()> {
        (**self).warp(x, y)
    }

    fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
        (**self).set_cursor_visible(visible)
    }
}

/// 支持的鼠标按钮数量（1..=5）。
const MAX_BUTTON: u16 = 5;

/// 平台无关的注入调度器。
pub struct Injector<B: Inject> {
    backend: B,
    /// 已按下的按键位图，索引为 HID Usage。
    held_keys: [u8; KEYFRAME_LEN],
    /// 已按下的鼠标按钮位掩码，第 n 位对应按钮 n。
    held_buttons: u32,
}

impl<B: Inject> Injector<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            held_keys: [0; KEYFRAME_LEN],
            held_buttons: 0,
        }
    }

    /// 当前按下的按键数量，供诊断与测试使用。
    pub fn held_key_count(&self) -> u32 {
        self.held_keys.iter().map(|byte| byte.count_ones()).sum()
    }

    pub fn held_button_count(&self) -> u32 {
        self.held_buttons.count_ones()
    }

    pub fn apply(&mut self, action: Action) -> Result<()> {
        match action {
            // 位移由会话推进模型后直接调 `mouse_to` 绝对落位，不走这里。
            Action::MouseMove { .. } => Ok(()),
            Action::Input(event) => match event.kind {
                EventKind::Button => self.button(event.code, event.is_down()),
                EventKind::Wheel => self
                    .backend
                    .wheel(event.wheel_delta(), event.wheel_is_horizontal()),
                EventKind::Key | EventKind::Modifier => self.key(event.code, event.is_down()),
                // 焦点交接由会话状态机处理，不是可注入的输入。
                EventKind::Focus => Ok(()),
            },
            Action::KeyReconcile { code, down } => self.key(code, down),
            Action::ReleaseAll => self.release_all(),
        }
    }

    /// 把光标放到绝对位置。
    pub fn warp(&mut self, x: i32, y: i32) -> Result<()> {
        self.backend.warp(x, y)
    }

    /// 绝对落位，带上供原始位移消费者使用的增量。
    pub fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.backend.mouse_to(x, y, dx, dy)
    }

    pub fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
        self.backend.set_cursor_visible(visible)
    }

    fn key(&mut self, hid: u16, down: bool) -> Result<()> {
        self.backend.key(hid, down)?;
        // 注入成功后才记账：失败的注入不会真的按下键，记上反而会在
        // release_all 时发出一个凭空的抬起。
        if usize::from(hid) < KEYFRAME_LEN * 8 {
            let index = usize::from(hid) / 8;
            let bit = 1_u8 << (usize::from(hid) % 8);
            if down {
                self.held_keys[index] |= bit;
            } else {
                self.held_keys[index] &= !bit;
            }
        }
        Ok(())
    }

    fn button(&mut self, button: u16, down: bool) -> Result<()> {
        if button == 0 || button > MAX_BUTTON {
            // 未知按钮直接忽略：注入一个不存在的按钮没有意义，
            // 而记进 held_buttons 会让 release_all 发出无效抬起。
            return Ok(());
        }
        self.backend.button(button, down)?;
        let bit = 1_u32 << button;
        if down {
            self.held_buttons |= bit;
        } else {
            self.held_buttons &= !bit;
        }
        Ok(())
    }

    /// 放开所有按下的键与按钮。
    ///
    /// 即使某一次抬起注入失败，也会继续尝试其余的，并在最后返回第一个错误——
    /// 半途退出会留下卡住的键。
    pub fn release_all(&mut self) -> Result<()> {
        let mut first_error = None;

        for index in 0..KEYFRAME_LEN {
            let mut byte = self.held_keys[index];
            while byte != 0 {
                let bit = byte.trailing_zeros();
                byte &= !(1 << bit);
                let hid = (index * 8 + bit as usize) as u16;
                if let Err(error) = self.backend.key(hid, false)
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
        }
        self.held_keys = [0; KEYFRAME_LEN];

        for button in 1..=MAX_BUTTON {
            if self.held_buttons & (1 << button) != 0
                && let Err(error) = self.backend.button(button, false)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        self.held_buttons = 0;

        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvm::wire::{InputEvent, state};

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        MoveTo(i32, i32, i32, i32),
        Button(u16, bool),
        Wheel(i16, bool),
        Key(u16, bool),
        Warp(i32, i32),
        Cursor(bool),
    }

    #[derive(Default)]
    struct MockBackend {
        calls: Vec<Call>,
        fail_on_key: Option<u16>,
    }

    impl Inject for MockBackend {
        fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
            self.calls.push(Call::MoveTo(x, y, dx, dy));
            Ok(())
        }

        fn button(&mut self, button: u16, down: bool) -> Result<()> {
            self.calls.push(Call::Button(button, down));
            Ok(())
        }

        fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()> {
            self.calls.push(Call::Wheel(delta, horizontal));
            Ok(())
        }

        fn key(&mut self, hid: u16, down: bool) -> Result<()> {
            self.calls.push(Call::Key(hid, down));
            if self.fail_on_key == Some(hid) {
                anyhow::bail!("模拟注入失败");
            }
            Ok(())
        }

        fn warp(&mut self, x: i32, y: i32) -> Result<()> {
            self.calls.push(Call::Warp(x, y));
            Ok(())
        }

        fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
            self.calls.push(Call::Cursor(visible));
            Ok(())
        }
    }

    fn key_event(code: u16, down: bool) -> InputEvent {
        InputEvent {
            kind: EventKind::Key,
            code,
            state: if down { state::DOWN } else { 0 },
            serial: 0,
        }
    }

    #[test]
    fn actions_dispatch_to_the_backend() {
        let mut injector = Injector::new(MockBackend::default());
        injector.mouse_to(100, 200, 3, -4).unwrap();
        injector
            .apply(Action::Input(key_event(0x04, true)))
            .unwrap();
        injector
            .apply(Action::Input(InputEvent::wheel(-120, false, 1)))
            .unwrap();
        injector
            .apply(Action::Input(InputEvent {
                kind: EventKind::Button,
                code: 2,
                state: state::DOWN,
                serial: 2,
            }))
            .unwrap();

        assert_eq!(
            injector.backend.calls,
            vec![
                Call::MoveTo(100, 200, 3, -4),
                Call::Key(0x04, true),
                Call::Wheel(-120, false),
                Call::Button(2, true),
            ]
        );
    }

    #[test]
    fn release_all_lifts_every_held_key_and_button() {
        let mut injector = Injector::new(MockBackend::default());
        for code in [0x04_u16, 0xE0, 0xE1] {
            injector
                .apply(Action::Input(key_event(code, true)))
                .unwrap();
        }
        injector
            .apply(Action::Input(InputEvent {
                kind: EventKind::Button,
                code: 1,
                state: state::DOWN,
                serial: 0,
            }))
            .unwrap();
        assert_eq!(injector.held_key_count(), 3);
        assert_eq!(injector.held_button_count(), 1);

        injector.backend.calls.clear();
        injector.release_all().unwrap();

        // 顺序按 HID 升序，内容必须正好是那三个键加一个按钮的抬起。
        assert_eq!(
            injector.backend.calls,
            vec![
                Call::Key(0x04, false),
                Call::Key(0xE0, false),
                Call::Key(0xE1, false),
                Call::Button(1, false),
            ]
        );
        assert_eq!(injector.held_key_count(), 0);
        assert_eq!(injector.held_button_count(), 0);
    }

    #[test]
    fn released_keys_are_not_released_twice() {
        let mut injector = Injector::new(MockBackend::default());
        injector
            .apply(Action::Input(key_event(0x04, true)))
            .unwrap();
        injector
            .apply(Action::Input(key_event(0x04, false)))
            .unwrap();
        assert_eq!(injector.held_key_count(), 0);

        injector.backend.calls.clear();
        injector.release_all().unwrap();
        assert!(
            injector.backend.calls.is_empty(),
            "已经抬起的键不应再发一次抬起"
        );
    }

    #[test]
    fn release_all_continues_after_a_failure() {
        // 一个键抬起失败不能让其余的键卡住——这正是卡键故障的成因。
        let mut injector = Injector::new(MockBackend::default());
        for code in [0x04_u16, 0x05, 0x06] {
            injector
                .apply(Action::Input(key_event(code, true)))
                .unwrap();
        }
        injector.backend.fail_on_key = Some(0x05);
        injector.backend.calls.clear();

        let result = injector.release_all();
        assert!(result.is_err(), "应当把第一个错误报上来");
        assert_eq!(
            injector.backend.calls,
            vec![
                Call::Key(0x04, false),
                Call::Key(0x05, false),
                Call::Key(0x06, false),
            ],
            "失败之后仍要继续抬起剩下的键"
        );
        assert_eq!(injector.held_key_count(), 0);
    }

    #[test]
    fn failed_key_injection_is_not_recorded_as_held() {
        let mut injector = Injector::new(MockBackend {
            fail_on_key: Some(0x04),
            ..MockBackend::default()
        });
        assert!(
            injector
                .apply(Action::Input(key_event(0x04, true)))
                .is_err()
        );
        assert_eq!(
            injector.held_key_count(),
            0,
            "注入失败的键不能记为按下，否则会凭空发出抬起"
        );
    }

    #[test]
    fn release_all_action_is_handled() {
        let mut injector = Injector::new(MockBackend::default());
        injector
            .apply(Action::Input(key_event(0xE3, true)))
            .unwrap();
        injector.backend.calls.clear();
        injector.apply(Action::ReleaseAll).unwrap();
        assert_eq!(injector.backend.calls, vec![Call::Key(0xE3, false)]);
    }

    #[test]
    fn key_reconcile_updates_tracking() {
        let mut injector = Injector::new(MockBackend::default());
        // 关键帧补出来的按下同样要记账，否则切换时不会被释放。
        injector
            .apply(Action::KeyReconcile {
                code: 0xE0,
                down: true,
            })
            .unwrap();
        assert_eq!(injector.held_key_count(), 1);
        injector.backend.calls.clear();
        injector.release_all().unwrap();
        assert_eq!(injector.backend.calls, vec![Call::Key(0xE0, false)]);
    }

    #[test]
    fn out_of_range_buttons_are_ignored() {
        let mut injector = Injector::new(MockBackend::default());
        injector
            .apply(Action::Input(InputEvent {
                kind: EventKind::Button,
                code: 99,
                state: state::DOWN,
                serial: 0,
            }))
            .unwrap();
        assert!(injector.backend.calls.is_empty());
        assert_eq!(injector.held_button_count(), 0);
    }

    #[test]
    fn keys_beyond_the_bitmap_do_not_panic() {
        let mut injector = Injector::new(MockBackend::default());
        // HID 位图只覆盖 0x00–0xFF，越界的键码必须安全忽略而不是越界写。
        injector
            .apply(Action::Input(key_event(0x1FF, true)))
            .unwrap();
        assert_eq!(injector.held_key_count(), 0);
    }
}
