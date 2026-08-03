//! Windows 输入注入：`SendInput`。
//!
//! 三个必须做对的地方：
//!
//! 1. **键盘发扫描码而不是虚拟键**（`KEYEVENTF_SCANCODE`）。传的是物理键位，
//!    目标机用自己的键盘布局与输入法去解释，中文输入法、德语、Dvorak 都不会
//!    错位。传虚拟键的方案在这些场景下必错。
//! 2. **每个事件都带上 [`INJECTED_TAG`]**（`dwExtraInfo`）。它会原样出现在
//!    捕获侧 Raw Input 的 `ulExtraInformation` / `ExtraInformation` 里，
//!    捕获侧据此放行，否则 A→B 的注入会被 B 捕获后再发回 A，形成回环风暴。
//! 3. **鼠标走相对模式**（不带 `MOUSEEVENTF_ABSOLUTE`），保持与源机相同的原始
//!    delta 语义；指针加速由目标机自己的设置决定。
//!
//! 已知平台限制：UIPI 使得非提升进程无法向提升窗口注入，因此 UAC 弹窗与以
//! 管理员运行的程序不受控。Synergy 同样受限，设置页要明示而不是静默失败
//! （`docs/kvm-design.md` §6.4）。

use anyhow::{Context, Result};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
    },
    WindowsAndMessaging::{ClipCursor, SetCursorPos, XBUTTON1, XBUTTON2},
};

use crate::kvm::{capture::INJECTED_TAG, inject::Inject, keymap};

#[derive(Default)]
pub struct WinInject;

impl WinInject {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }

    /// 投递一个事件。`SendInput` 返回 0 表示被系统拦下。
    fn send(&self, input: INPUT) -> Result<()> {
        let inputs = [input];
        // SAFETY: `inputs` 是本地数组，`cbsize` 如实给出单个 INPUT 的大小。
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent == 0 {
            // 几乎总是 UIPI：非提升进程无法向提升窗口注入。
            return Err(windows::core::Error::from_win32()).context(
                "注入输入事件被系统拒绝；若前台程序以管理员身份运行，\
                 需要同样以管理员身份启动 ClipIt",
            );
        }
        Ok(())
    }

    fn mouse(&self, flags: MOUSE_EVENT_FLAGS, data: u32, dx: i32, dy: i32) -> Result<()> {
        self.send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED_TAG as usize,
                },
            },
        })
    }
}

impl Inject for WinInject {
    fn mouse_move(&mut self, dx: i32, dy: i32) -> Result<()> {
        // 相对模式：不带 MOUSEEVENTF_ABSOLUTE，delta 语义与源机一致。
        self.mouse(MOUSEEVENTF_MOVE, 0, dx, dy)
    }

    fn button(&mut self, button: u16, down: bool) -> Result<()> {
        let (flags, data) = match (button, down) {
            (1, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (1, false) => (MOUSEEVENTF_LEFTUP, 0),
            (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (3, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (3, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (4, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (4, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (5, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (5, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
            // `Injector` 已经挡掉了 1..=5 之外的按钮；这里再兜一层，
            // 注入一个不存在的按钮没有意义。
            _ => return Ok(()),
        };
        self.mouse(flags, data, 0, 0)
    }

    fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()> {
        // 线上与 Windows 都以 120 为一格（`WHEEL_DELTA`），直接透传，
        // 高分辨率滚轮的细分值也因此得以保留。
        let flags = if horizontal {
            MOUSEEVENTF_HWHEEL
        } else {
            MOUSEEVENTF_WHEEL
        };
        // `mouseData` 按位模式承载带符号量。
        self.mouse(flags, i32::from(delta) as u32, 0, 0)
    }

    fn key(&mut self, hid: u16, down: bool) -> Result<()> {
        let scancode = keymap::win_from_hid(hid)
            .with_context(|| format!("HID {hid:#04X} 无 Windows 对应键"))?;
        let mut flags = KEYEVENTF_SCANCODE;
        if scancode.extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        self.send(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    // 走扫描码时虚拟键必须留空，否则系统会优先按它解释。
                    wVk: VIRTUAL_KEY(0),
                    wScan: u16::from(scancode.code),
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED_TAG as usize,
                },
            },
        })
    }

    fn warp(&mut self, x: i32, y: i32) -> Result<()> {
        // 捕获线程在抑制期间把光标钉在 1×1 矩形里，而它要到下一个轮询步长才会
        // 解除（最长 8 ms）。`SetCursorPos` 受当前 clip 矩形约束，此刻直接调用会
        // 被钳回原位、落点静默失效——焦点交还给本机时光标就不会出现在进入边缘。
        // 先放开再移动；捕获线程会在下一轮重新断言自己的 clip。
        // SAFETY: 纯值参数，无指针。
        let _ = unsafe { ClipCursor(None) };
        // SAFETY: 同上。
        unsafe { SetCursorPos(x, y) }.context("移动光标失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 复刻 `button()` 里的映射，用于在不真的注入的前提下检查这张表。
    fn mapping(button: u16, down: bool) -> Option<(MOUSE_EVENT_FLAGS, u32)> {
        match (button, down) {
            (1, true) => Some((MOUSEEVENTF_LEFTDOWN, 0)),
            (1, false) => Some((MOUSEEVENTF_LEFTUP, 0)),
            (2, true) => Some((MOUSEEVENTF_RIGHTDOWN, 0)),
            (2, false) => Some((MOUSEEVENTF_RIGHTUP, 0)),
            (3, true) => Some((MOUSEEVENTF_MIDDLEDOWN, 0)),
            (3, false) => Some((MOUSEEVENTF_MIDDLEUP, 0)),
            (4, true) => Some((MOUSEEVENTF_XDOWN, u32::from(XBUTTON1))),
            (4, false) => Some((MOUSEEVENTF_XUP, u32::from(XBUTTON1))),
            (5, true) => Some((MOUSEEVENTF_XDOWN, u32::from(XBUTTON2))),
            (5, false) => Some((MOUSEEVENTF_XUP, u32::from(XBUTTON2))),
            _ => None,
        }
    }

    #[test]
    fn side_buttons_are_told_apart_by_mouse_data() {
        // 4 与 5 共用 XDOWN/XUP，只能靠 mouseData 区分；写反了两个侧键就会互换。
        let (flags_four, data_four) = mapping(4, true).unwrap();
        let (flags_five, data_five) = mapping(5, true).unwrap();
        assert_eq!(flags_four, flags_five);
        assert_ne!(data_four, data_five);
    }

    #[test]
    fn every_supported_button_maps_both_directions() {
        for button in 1..=5_u16 {
            assert!(
                mapping(button, true).is_some(),
                "按钮 {button} 缺少按下映射"
            );
            assert!(
                mapping(button, false).is_some(),
                "按钮 {button} 缺少抬起映射"
            );
            let (down, _) = mapping(button, true).unwrap();
            let (up, _) = mapping(button, false).unwrap();
            assert_ne!(down, up, "按钮 {button} 的按下与抬起标志相同");
        }
    }

    #[test]
    fn unknown_buttons_are_not_injected() {
        assert!(mapping(0, true).is_none());
        assert!(mapping(6, true).is_none());
    }

    #[test]
    fn extended_keys_carry_the_extended_flag() {
        // 方向键必须带 E0，否则会被当成小键盘数字。
        let up = keymap::win_from_hid(0x52).expect("方向键必须在键位表里");
        assert!(up.extended);
        let a = keymap::win_from_hid(0x04).expect("字母 A 必须在键位表里");
        assert!(!a.extended);
    }

    #[test]
    fn key_flags_combine_without_clobbering_each_other() {
        let mut flags = KEYEVENTF_SCANCODE;
        flags |= KEYEVENTF_EXTENDEDKEY;
        flags |= KEYEVENTF_KEYUP;
        assert_ne!(flags.0 & KEYEVENTF_SCANCODE.0, 0);
        assert_ne!(flags.0 & KEYEVENTF_EXTENDEDKEY.0, 0);
        assert_ne!(flags.0 & KEYEVENTF_KEYUP.0, 0);
    }

    #[test]
    fn negative_wheel_deltas_survive_the_cast_to_mouse_data() {
        // 向下滚是负值，按 u32 传过去必须还原成同一个带符号量。
        assert_eq!(i32::from(-120_i16) as u32 as i32, -120);
        assert_eq!(i32::from(120_i16) as u32 as i32, 120);
    }
}
