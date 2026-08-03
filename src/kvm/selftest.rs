//! 真机自检：验证捕获与注入在本机上确实按预期工作。
//!
//! 这些性质无法用普通单元测试覆盖——它们需要真实的系统权限和真实的事件流，
//! 因此做成一个显式调用的命令，而不是 `cargo test` 的一部分。
//!
//! 当前验证两条（`docs/kvm-design.md` §13 之外的功能性验证）：
//!
//! 1. **捕获确实收得到事件**：投递一个不带标记的合成事件，队列里应当出现它。
//! 2. **自注入事件被正确过滤**：经由注入后端发出的事件带 `INJECTED_MARKER`，
//!    捕获侧必须放行且不入队，否则 A→B 的注入会被 B 捕获后再发回 A，形成回环风暴。

use std::{
    sync::{Arc, atomic::AtomicBool},
    thread,
    time::Duration,
};

use anyhow::Result;

use super::{
    capture::{CaptureEvent, platform as capture_platform},
    inject::{Inject, platform as inject_platform},
    ring,
};

/// 每一步之后等待事件流经系统的时间。
const SETTLE: Duration = Duration::from_millis(250);

pub struct Report {
    pub captured_plain: bool,
    pub filtered_injected: bool,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.captured_plain && self.filtered_injected
    }
}

pub fn run() -> Result<Report> {
    let suppress = Arc::new(AtomicBool::new(false));
    let (producer, consumer) = ring::channel(1024);
    let mut capture = capture_platform::new_capture(Arc::clone(&suppress))?;
    capture.start(producer)?;
    // 让 tap 稳定下来，并丢掉此前攒下的杂散事件。
    thread::sleep(SETTLE);
    drain(&consumer);

    // 第一步：不带标记的合成事件应当被捕获。
    post_plain_motion(1, 0)?;
    thread::sleep(SETTLE);
    let captured_plain = drain(&consumer)
        .iter()
        .any(|event| matches!(event, CaptureEvent::Motion { .. }));

    // 第二步：经由注入后端发出的事件带标记，必须被过滤掉。
    let mut inject = inject_platform::new_inject()?;
    inject.mouse_move(-1, 0)?;
    thread::sleep(SETTLE);
    let filtered_injected = !drain(&consumer)
        .iter()
        .any(|event| matches!(event, CaptureEvent::Motion { .. }));

    capture.stop();
    Ok(Report {
        captured_plain,
        filtered_injected,
    })
}

fn drain(consumer: &ring::Consumer) -> Vec<CaptureEvent> {
    let mut buffer = [0_u64; 256];
    let mut events = Vec::new();
    loop {
        let count = consumer.drain(&mut buffer);
        if count == 0 {
            break;
        }
        events.extend(
            buffer[..count]
                .iter()
                .filter_map(|value| CaptureEvent::unpack(*value)),
        );
    }
    events
}

/// 实时打印捕获到的事件，持续 `seconds` 秒。
///
/// 有些性质只能靠人来确认——比如物理左右 Shift 是否被区分成不同的 HID Usage
/// （macOS 上它们走 `FlagsChanged` 路径，无法用合成事件覆盖）。这个模式把捕获
/// 结果直接摊开给用户看。
pub fn watch(seconds: u64) -> Result<()> {
    let suppress = Arc::new(AtomicBool::new(false));
    let (producer, consumer) = ring::channel(4096);
    let mut capture = capture_platform::new_capture(Arc::clone(&suppress))?;
    capture.start(producer)?;
    println!("正在监听输入 {seconds} 秒（本机输入不受影响）。试试左右 Shift、Ctrl、滚轮…");

    let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
    let mut motion = 0_u64;
    while std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        for event in drain(&consumer) {
            match event {
                // 位移量太大，只计数不刷屏。
                CaptureEvent::Motion { .. } => motion += 1,
                CaptureEvent::Key { hid, down, repeat } => println!(
                    "  按键 HID {hid:#04X}{} {}{}",
                    key_label(hid),
                    if down { "按下" } else { "抬起" },
                    if repeat { "（重复）" } else { "" }
                ),
                CaptureEvent::Button { button, down } => {
                    println!("  鼠标按钮 {button} {}", if down { "按下" } else { "抬起" })
                }
                CaptureEvent::Wheel { dx, dy } => println!("  滚轮 dx={dx} dy={dy}"),
            }
        }
    }
    capture.stop();
    println!("共捕获 {motion} 个鼠标位移事件。");
    Ok(())
}

fn key_label(hid: u16) -> &'static str {
    match hid {
        super::keymap::usage::LEFT_CONTROL => "（左 Ctrl）",
        super::keymap::usage::RIGHT_CONTROL => "（右 Ctrl）",
        super::keymap::usage::LEFT_SHIFT => "（左 Shift）",
        super::keymap::usage::RIGHT_SHIFT => "（右 Shift）",
        super::keymap::usage::LEFT_ALT => "（左 Option）",
        super::keymap::usage::RIGHT_ALT => "（右 Option）",
        super::keymap::usage::LEFT_GUI => "（左 Command）",
        super::keymap::usage::RIGHT_GUI => "（右 Command）",
        _ => "",
    }
}

/// 投递一个**不带**注入标记的鼠标移动，模拟真实硬件事件。
#[cfg(target_os = "macos")]
fn post_plain_motion(dx: i32, dy: i32) -> Result<()> {
    use core_graphics::{
        event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton, EventField},
        event_source::{CGEventSource, CGEventSourceStateID},
        geometry::CGPoint,
    };

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| anyhow::anyhow!("创建自检事件源失败"))?;
    let current = CGEvent::new(source.clone())
        .map_err(|()| anyhow::anyhow!("读取光标位置失败"))?
        .location();
    let target = CGPoint::new(current.x + f64::from(dx), current.y + f64::from(dy));
    let event =
        CGEvent::new_mouse_event(source, CGEventType::MouseMoved, target, CGMouseButton::Left)
            .map_err(|()| anyhow::anyhow!("创建自检事件失败"))?;
    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, i64::from(dx));
    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, i64::from(dy));
    // 关键：不设置 EVENT_SOURCE_USER_DATA，因此它对捕获侧而言是「外来」事件。
    event.post(CGEventTapLocation::HID);
    Ok(())
}

#[cfg(target_os = "windows")]
fn post_plain_motion(dx: i32, dy: i32) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };

    let inputs = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                // 关键：**不**带 INJECTED_TAG，因此它对捕获侧而言是「外来」事件。
                dwExtraInfo: 0,
            },
        },
    }];
    // SAFETY: `inputs` 是本地数组，`cbsize` 如实给出单个 INPUT 的大小。
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent == 0 {
        anyhow::bail!("投递自检事件失败");
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn post_plain_motion(dx: i32, dy: i32) -> Result<()> {
    let _ = (dx, dy);
    anyhow::bail!("当前平台尚未实现自检事件投递")
}
