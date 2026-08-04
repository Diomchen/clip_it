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

/// 过滤自检的轮数与每轮间隔。
///
/// 多轮取最小：注入泄漏每轮必现，外部鼠标活动只是随机命中个别轮，因此只要有一
/// 轮一个位移都没漏进来，就证明过滤是好的（见 [`run`] 第二步的注释）。
const FILTER_ROUNDS: usize = 5;
const ROUND_SETTLE: Duration = Duration::from_millis(100);

/// 每轮用一个不同且不常见的位移量，好把「我们注入的那一个」从外部噪声里认出来。
/// 都很小，即使真的漏到桌面上也不会把光标甩走。
const PROBE_DELTAS: [i32; 5] = [-7, 9, -11, 13, -5];

pub struct Report {
    pub captured_plain: bool,
    pub filtered_injected: bool,
    pub keyboard_captured: bool,
    pub keyboard_injected: bool,
    pub keyboard_filtered: bool,
}

impl Report {
    pub fn passed(&self) -> bool {
        self.captured_plain
            && self.filtered_injected
            && self.keyboard_captured
            && self.keyboard_injected
            && self.keyboard_filtered
    }
}

/// 自检用的按键：F13。
///
/// 挑一颗**按下也不会有任何后果**的键——自检会真的把它按下再抬起，落在哪个
/// 应用上都不该产生副作用。F13 在 macOS 与 Windows 上默认都没有绑定。
const PROBE_KEY: u16 = 0x68;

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
    //
    // 判据是「有没有收到**我们注入的那一个**位移」，而不是「有没有收到位移」。
    // 后者在真机上必然误报：物理鼠标、Synergy 注入的移动都会在观察窗口里产生
    // 位移，实测最好的一轮也能混进十几个。改用一个可辨识的位移量之后，外部噪声
    // 要恰好产生同样的 (dx, dy) 才会误判，概率极低。
    let mut inject = inject_platform::new_inject()?;
    let mut leaked_min = usize::MAX;
    for round in 0..FILTER_ROUNDS {
        // 每轮换一个位移量，避免上一轮的残留事件被算进这一轮。
        let probe = PROBE_DELTAS[round % PROBE_DELTAS.len()];
        let (cx, cy) = cursor_position();
        inject.mouse_to(cx + probe, cy, probe, 0)?;
        thread::sleep(ROUND_SETTLE);
        let leaked = drain(&consumer)
            .iter()
            .filter(|event| matches!(event, CaptureEvent::Motion { dx, dy } if *dx == probe as i16 && *dy == 0))
            .count();
        leaked_min = leaked_min.min(leaked);
        if leaked_min == 0 {
            break; // 已经拿到决定性证据，不必再跑后面的轮。
        }
        // 把光标挪回原处。
        inject.mouse_to(cx, cy, -probe, 0)?;
        thread::sleep(ROUND_SETTLE);
        drain(&consumer);
    }
    let filtered_injected = leaked_min == 0;
    if !filtered_injected {
        eprintln!(
            "  诊断：{FILTER_ROUNDS} 轮注入中，最少的一轮也漏进了 {leaked_min} 个位移事件；\
             注入标记可能没有送达捕获侧"
        );
    }

    let (keyboard_captured, keyboard_injected, keyboard_filtered) =
        probe_keyboard(&consumer, &mut inject)?;

    capture.stop();
    Ok(Report {
        captured_plain,
        filtered_injected,
        keyboard_captured,
        keyboard_injected,
        keyboard_filtered,
    })
}

/// 键盘一路的自检。
///
/// 鼠标通而键盘不通是真机上实际发生过的症状，而此前的自检只覆盖鼠标，完全盖不住。
/// 三件事分开验，任何一件坏了都能单独指出来：
///
/// 1. **捕获收得到外来按键**：`CGEventTap` 能否创建由「辅助功能」裁决，键盘事件
///    是否放行由「输入监控」**单独**裁决，所以「tap 建起来了、鼠标也通」完全可能
///    与「一个键盘事件都收不到」并存。
/// 2. **注入真的落到系统**：直接读系统按键状态，而不是看我们自己的捕获——
///    自注入事件本来就会被回环过滤挡掉，用它判断会**空过**（注入根本没生效时
///    同样看不到事件）。
/// 3. **自注入按键被过滤**：漏了就会形成 A→B→A 的回环风暴。
fn probe_keyboard(
    consumer: &ring::Consumer,
    inject: &mut Box<dyn Inject>,
) -> Result<(bool, bool, bool)> {
    // 1. 外来按键应当被捕获。多试几轮：偶发漏采一次就报失败的话，这个自检会把
    //    排查方向带偏——一个会误报的诊断工具比没有更糟。
    let mut keyboard_captured = false;
    for _ in 0..FILTER_ROUNDS {
        drain(consumer);
        post_plain_key(PROBE_KEY, true)?;
        post_plain_key(PROBE_KEY, false)?;
        thread::sleep(SETTLE);
        if drain(consumer)
            .iter()
            .any(|event| matches!(event, CaptureEvent::Key { hid, .. } if *hid == PROBE_KEY))
        {
            keyboard_captured = true;
            break;
        }
    }

    // 2 与 3：注入一次，同时验「真的按下了」和「没有漏进捕获队列」。
    let before = key_is_down(PROBE_KEY);
    inject.key(PROBE_KEY, true)?;
    thread::sleep(SETTLE);
    let keyboard_injected = !before && key_is_down(PROBE_KEY);
    let keyboard_filtered = !drain(consumer)
        .iter()
        .any(|event| matches!(event, CaptureEvent::Key { hid, .. } if *hid == PROBE_KEY));

    // 无论上面结果如何都必须抬起来，绝不能把一颗键留在按下状态。
    inject.key(PROBE_KEY, false)?;
    thread::sleep(ROUND_SETTLE);

    Ok((keyboard_captured, keyboard_injected, keyboard_filtered))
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

/// 读取当前光标位置。自检要在原地附近做微小移动，用完再放回去。
#[cfg(target_os = "macos")]
fn cursor_position() -> (i32, i32) {
    use core_graphics::{
        event::CGEvent,
        event_source::{CGEventSource, CGEventSourceStateID},
    };

    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        return (0, 0);
    };
    match CGEvent::new(source) {
        Ok(event) => {
            let point = event.location();
            (point.x as i32, point.y as i32)
        }
        Err(()) => (0, 0),
    }
}

#[cfg(target_os = "windows")]
fn cursor_position() -> (i32, i32) {
    use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};

    let mut point = POINT::default();
    // SAFETY: 输出缓冲是本地变量。
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return (0, 0);
    }
    (point.x, point.y)
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn cursor_position() -> (i32, i32) {
    (0, 0)
}

/// 直接向系统查询某颗键当前是否按下。
///
/// 用系统状态而不是我们自己的捕获来判断注入是否生效：自注入事件会被回环过滤
/// 挡掉，拿它当证据的话，「注入根本没生效」和「过滤正常工作」看起来一模一样。
#[cfg(target_os = "macos")]
fn key_is_down(hid: u16) -> bool {
    /// `kCGEventSourceStateHIDSystemState`：查询硬件层面的当前状态。
    const HID_SYSTEM_STATE: i32 = 1;

    // SAFETY: 纯值参数、纯查询，不涉及指针或所有权。
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    }

    let Some(virtual_key) = super::keymap::mac_from_hid(hid) else {
        return false;
    };
    unsafe { CGEventSourceKeyState(HID_SYSTEM_STATE, virtual_key) }
}

#[cfg(target_os = "windows")]
fn key_is_down(hid: u16) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VSC_TO_VK_EX, MapVirtualKeyW,
    };

    let Some(scancode) = super::keymap::win_from_hid(hid) else {
        return false;
    };
    // 扩展键要带上 E0 前缀，否则左右修饰键会被映射成同一个虚拟键。
    let raw = if scancode.extended {
        0xE000 | u32::from(scancode.code)
    } else {
        u32::from(scancode.code)
    };
    // SAFETY: 两个调用都是纯值参数的查询。
    let virtual_key = unsafe { MapVirtualKeyW(raw, MAPVK_VSC_TO_VK_EX) };
    if virtual_key == 0 {
        return false;
    }
    // 最高位表示「当前处于按下状态」。
    unsafe { GetAsyncKeyState(virtual_key as i32) as u16 & 0x8000 != 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn key_is_down(hid: u16) -> bool {
    let _ = hid;
    false
}

/// 投递一个**不带**注入标记的按键，模拟真实键盘。
#[cfg(target_os = "macos")]
fn post_plain_key(hid: u16, down: bool) -> Result<()> {
    use core_graphics::{
        event::{CGEvent, CGEventTapLocation},
        event_source::{CGEventSource, CGEventSourceStateID},
    };

    let virtual_key = super::keymap::mac_from_hid(hid)
        .ok_or_else(|| anyhow::anyhow!("HID {hid:#04X} 无 macOS 对应键"))?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| anyhow::anyhow!("创建自检事件源失败"))?;
    let event = CGEvent::new_keyboard_event(source, virtual_key, down)
        .map_err(|()| anyhow::anyhow!("创建自检按键事件失败"))?;
    // 关键：不设置 EVENT_SOURCE_USER_DATA，因此它对捕获侧而言是「外来」事件。
    event.post(CGEventTapLocation::HID);
    Ok(())
}

#[cfg(target_os = "windows")]
fn post_plain_key(hid: u16, down: bool) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
        KEYEVENTF_SCANCODE, SendInput, VIRTUAL_KEY,
    };

    let scancode = super::keymap::win_from_hid(hid)
        .ok_or_else(|| anyhow::anyhow!("HID {hid:#04X} 无 Windows 对应键"))?;
    let mut flags = KEYEVENTF_SCANCODE;
    if scancode.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let inputs = [INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: u16::from(scancode.code),
                dwFlags: flags,
                time: 0,
                // 关键：**不**带 INJECTED_TAG，因此它对捕获侧而言是「外来」事件。
                dwExtraInfo: 0,
            },
        },
    }];
    // SAFETY: `inputs` 是本地数组，`cbsize` 如实给出单个 INPUT 的大小。
    if unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) } == 0 {
        anyhow::bail!("投递自检按键失败");
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn post_plain_key(hid: u16, down: bool) -> Result<()> {
    let _ = (hid, down);
    anyhow::bail!("当前平台尚未实现自检按键投递")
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
