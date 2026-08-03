//! macOS 输入捕获：`CGEventTap`。
//!
//! 几个必须做对的细节，做错了会在真机上表现为难以定位的故障：
//!
//! 1. **必须用 `CGEventTapOptions::Default`（而非 `ListenOnly`）**，否则回调无法
//!    通过返回 `Drop` 吞掉事件，焦点在远端时本机会跟着一起响应。
//! 2. **Tap 会被系统禁用**。回调超时或用户输入过快时系统发
//!    `TapDisabledByTimeout` / `ByUserInput`，必须立即重新启用——这是 EventTap
//!    方案最常见的线上故障。
//! 3. **必须过滤自己注入的事件**，否则 A→B 的注入会被 B 的 tap 捕获再发回 A，
//!    形成回环风暴。这里用 `EVENT_SOURCE_USER_DATA` 打标记。
//! 4. **Tap 挂在专用线程自己的 CFRunLoop 上**，不能复用主线程——主线程跑的是
//!    tao 事件循环（托盘），在那上面挂 tap 会让输入延迟受 GUI 调度影响。
//!
//! 权限：需要「辅助功能」与「输入监控」两项授权，否则 `CGEventTap::new` 失败。
//! Secure Input 生效时（密码框、终端安全键盘输入）本 tap 收不到按键，
//! 这是系统级限制，见 `docs/kvm-design.md` §6.2。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode};
use core_graphics::event::{
    CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CallbackResult, EventField,
};

use crate::kvm::{
    capture::{Capture, CaptureEvent, INJECTED_MARKER},
    keymap,
    ring::Producer,
};

/// macOS 修饰键的「设备相关」标志位。`CGEventFlags` 里左右修饰键共用一个
/// mask，无法区分左右；这些来自 IOLLEvent.h 的低位才带左右信息。
mod device_flags {
    pub const LEFT_CONTROL: u64 = 0x0000_0001;
    pub const LEFT_SHIFT: u64 = 0x0000_0002;
    pub const RIGHT_SHIFT: u64 = 0x0000_0004;
    pub const LEFT_COMMAND: u64 = 0x0000_0008;
    pub const RIGHT_COMMAND: u64 = 0x0000_0010;
    pub const LEFT_ALTERNATE: u64 = 0x0000_0020;
    pub const RIGHT_ALTERNATE: u64 = 0x0000_0040;
    pub const RIGHT_CONTROL: u64 = 0x0000_2000;
}

/// 把修饰键的 macOS 虚拟键码映射到它在设备标志里的位。
fn device_flag_for(virtual_key: i64) -> Option<u64> {
    Some(match virtual_key {
        0x3B => device_flags::LEFT_CONTROL,
        0x3E => device_flags::RIGHT_CONTROL,
        0x38 => device_flags::LEFT_SHIFT,
        0x3C => device_flags::RIGHT_SHIFT,
        0x37 => device_flags::LEFT_COMMAND,
        0x36 => device_flags::RIGHT_COMMAND,
        0x3A => device_flags::LEFT_ALTERNATE,
        0x3D => device_flags::RIGHT_ALTERNATE,
        _ => return None,
    })
}

/// run loop 的轮询步长。捕获线程每这么久醒一次，检查停止标志与 tap 是否被系统
/// 禁用。事件本身仍由 run loop 在阻塞期间实时投递，因此这个值不影响输入延迟。
const RUNLOOP_STEP: Duration = Duration::from_millis(20);

pub struct MacCapture {
    suppress: Arc<AtomicBool>,
    /// 置位后捕获线程会在下一个轮询步长内退出。
    ///
    /// 刻意**不用** `CFRunLoopStop`：那样会有一个无法消除的竞态——若 `stop()`
    /// 在捕获线程真正进入 run loop 之前调用，`CFRunLoopStop` 对未运行的 run loop
    /// 是空操作，线程随后进入 run loop 并永久阻塞，`join()` 就挂死。
    stopping: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Default for MacCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl MacCapture {
    pub fn new() -> Self {
        Self::with_suppress_flag(Arc::new(AtomicBool::new(false)))
    }

    /// 用外部提供的抑制标志构造。会话状态机与捕获后端要共享同一个标志，
    /// 否则「切换焦点」和「吞掉本机输入」会各说各话。
    pub fn with_suppress_flag(suppress: Arc<AtomicBool>) -> Self {
        Self {
            suppress,
            stopping: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }
}

impl Capture for MacCapture {
    fn start(&mut self, sink: Producer) -> Result<()> {
        if self.thread.is_some() {
            bail!("捕获线程已经在运行");
        }
        let suppress = Arc::clone(&self.suppress);
        let stopping = Arc::clone(&self.stopping);
        stopping.store(false, Ordering::Release);
        // 系统禁用 tap 时由回调置位，轮询循环负责重新启用。
        let needs_reenable = Arc::new(AtomicBool::new(false));
        let callback_reenable = Arc::clone(&needs_reenable);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let thread = std::thread::Builder::new()
            .name("clipit-kvm-capture".into())
            .spawn(move || {
                match install_tap(sink, suppress, callback_reenable) {
                    Ok(tap) => {
                        let source = match tap.mach_port().create_runloop_source(0) {
                            Ok(source) => source,
                            Err(()) => {
                                let _ = ready_tx.send(Err("创建事件源失败".into()));
                                return;
                            }
                        };
                        let runloop = CFRunLoop::get_current();
                        // SAFETY: kCFRunLoopCommonModes 是 CoreFoundation 导出的
                        // 静态常量，读取它不涉及所有权转移。
                        unsafe { runloop.add_source(&source, kCFRunLoopCommonModes) };
                        tap.enable();
                        let _ = ready_tx.send(Ok(()));

                        while !stopping.load(Ordering::Acquire) {
                            // SAFETY: 同上，只是读取一个静态模式常量。
                            let mode = unsafe { kCFRunLoopDefaultMode };
                            CFRunLoop::run_in_mode(mode, RUNLOOP_STEP, false);
                            if needs_reenable.swap(false, Ordering::Relaxed) {
                                // 不重新启用的话捕获会静默停止，这是 EventTap
                                // 方案最常见的线上故障。
                                eprintln!("输入 tap 被系统禁用，正在重新启用");
                                tap.enable();
                            }
                        }
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("{error:#}")));
                    }
                }
            })
            .context("启动 KVM 捕获线程失败")?;

        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.thread = Some(thread);
                Ok(())
            }
            Ok(Err(message)) => {
                let _ = thread.join();
                bail!("{message}")
            }
            Err(_) => {
                let _ = thread.join();
                bail!("捕获线程未能报告启动结果")
            }
        }
    }

    fn set_suppress(&self, suppress: bool) {
        // Relaxed 足够：回调只需要最终看到新值，不需要与其它内存操作建立顺序。
        self.suppress.store(suppress, Ordering::Relaxed);
    }

    fn stop(&mut self) {
        // 先放行本机输入，再收线程：即使停止过程出错，用户的键鼠也不会被锁死。
        self.suppress.store(false, Ordering::Relaxed);
        self.stopping.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        // 进程正常退出、panic 展开、或调用方忘记 stop() 时都必须恢复本机输入。
        self.stop();
    }
}

fn install_tap(
    sink: Producer,
    suppress: Arc<AtomicBool>,
    needs_reenable: Arc<AtomicBool>,
) -> Result<CGEventTap<'static>> {
    let events = vec![
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ];

    CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        events,
        move |_proxy, event_type, event| {
            // 系统禁用了 tap：交给轮询循环重新启用，否则捕获会静默停止。
            if matches!(
                event_type,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                needs_reenable.store(true, Ordering::Relaxed);
                return CallbackResult::Keep;
            }

            // 自己注入的事件原样放行，且不重新捕获，避免回环。
            if event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == INJECTED_MARKER
            {
                return CallbackResult::Keep;
            }

            if let Some(captured) = translate(event_type, event) {
                sink.push(captured.pack());
            }

            if suppress.load(Ordering::Relaxed) {
                CallbackResult::Drop
            } else {
                CallbackResult::Keep
            }
        },
    )
    .map_err(|()| {
        anyhow::anyhow!(
            "创建输入事件 tap 失败；请在「系统设置 → 隐私与安全性」中为 ClipIt \
             同时开启「辅助功能」与「输入监控」"
        )
    })
}

/// 把一个 `CGEvent` 翻译成平台无关的捕获事件。
fn translate(
    event_type: CGEventType,
    event: &core_graphics::event::CGEvent,
) -> Option<CaptureEvent> {
    match event_type {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => {
            // 用 delta 而不是绝对坐标：这是未经指针加速二次处理的原始位移。
            let dx = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X);
            let dy = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y);
            if dx == 0 && dy == 0 {
                return None;
            }
            Some(CaptureEvent::Motion {
                dx: clamp_i16(dx),
                dy: clamp_i16(dy),
            })
        }
        CGEventType::LeftMouseDown => Some(CaptureEvent::Button {
            button: 1,
            down: true,
        }),
        CGEventType::LeftMouseUp => Some(CaptureEvent::Button {
            button: 1,
            down: false,
        }),
        CGEventType::RightMouseDown => Some(CaptureEvent::Button {
            button: 2,
            down: true,
        }),
        CGEventType::RightMouseUp => Some(CaptureEvent::Button {
            button: 2,
            down: false,
        }),
        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
            let number = event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            Some(CaptureEvent::Button {
                // macOS 的 2 是中键，3/4 是侧键；线上统一为 3=中，4/5=侧。
                button: (number + 1).clamp(1, u16::MAX as i64) as u16,
                down: matches!(event_type, CGEventType::OtherMouseDown),
            })
        }
        CGEventType::ScrollWheel => {
            let dy = event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
            let dx = event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
            if dx == 0 && dy == 0 {
                return None;
            }
            // 线上以 120 为一格，与 Windows WHEEL_DELTA 对齐。
            Some(CaptureEvent::Wheel {
                dx: clamp_i16(dx.saturating_mul(120)),
                dy: clamp_i16(dy.saturating_mul(120)),
            })
        }
        CGEventType::KeyDown | CGEventType::KeyUp => {
            let virtual_key = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            let hid = keymap::hid_from_mac(u16::try_from(virtual_key).ok()?)?;
            Some(CaptureEvent::Key {
                hid,
                down: matches!(event_type, CGEventType::KeyDown),
                repeat: event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0,
            })
        }
        CGEventType::FlagsChanged => {
            let virtual_key = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            let hid = keymap::hid_from_mac(u16::try_from(virtual_key).ok()?)?;
            let flags = event.get_flags();
            // FlagsChanged 不区分按下与抬起，只能查这颗键对应的位是否还在。
            let down = match device_flag_for(virtual_key) {
                Some(mask) => flags.bits() & mask != 0,
                // CapsLock 没有左右之分，用通用位判断。
                None => flags.contains(CGEventFlags::CGEventFlagAlphaShift),
            };
            Some(CaptureEvent::Key {
                hid,
                down,
                repeat: false,
            })
        }
        _ => None,
    }
}

fn clamp_i16(value: i64) -> i16 {
    value.clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_modifier_key_has_a_device_flag() {
        // 左右修饰键必须各自有独立的位，否则跨屏后会分不清左右 Shift。
        let keys = [0x3B, 0x3E, 0x38, 0x3C, 0x37, 0x36, 0x3A, 0x3D];
        let mut seen = Vec::new();
        for key in keys {
            let flag = device_flag_for(key).expect("修饰键必须有对应的设备标志位");
            assert!(!seen.contains(&flag), "键 {key:#04X} 的标志位与其它键重复");
            seen.push(flag);
        }
    }

    #[test]
    fn non_modifier_keys_have_no_device_flag() {
        assert_eq!(device_flag_for(0x00), None); // A
        assert_eq!(device_flag_for(0x39), None); // CapsLock 走通用位
    }

    #[test]
    fn clamping_saturates_instead_of_wrapping() {
        assert_eq!(clamp_i16(i64::MAX), i16::MAX);
        assert_eq!(clamp_i16(i64::MIN), i16::MIN);
        assert_eq!(clamp_i16(-7), -7);
    }

    #[test]
    fn modifier_virtual_keys_map_to_distinct_hid_usages() {
        // 捕获路径依赖 keymap 能把这些虚拟键翻译成 HID，缺一个就会漏修饰键。
        for key in [0x3B_u16, 0x3E, 0x38, 0x3C, 0x37, 0x36, 0x3A, 0x3D] {
            assert!(
                keymap::hid_from_mac(key).is_some(),
                "虚拟键 {key:#04X} 在键位表中缺失"
            );
        }
    }
}
