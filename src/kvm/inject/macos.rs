//! macOS 输入注入：`CGEventPost`。
//!
//! 两个必须做对的地方：
//!
//! 1. **每个注入事件都打上 `EVENT_SOURCE_USER_DATA` 标记**，捕获侧据此放行，
//!    否则 A→B 的注入会被 B 捕获后再发回 A，形成回环风暴。
//! 2. **维护自己的绝对坐标**。`CGEventCreateMouseEvent` 需要一个绝对位置，
//!    而线上传来的是相对位移；这里累加并钳制在主显示器范围内，同时把 delta
//!    字段一并设上，让相对模式的应用（游戏、3D 软件）也能拿到正确的位移。

use anyhow::{Context, Result};
use core_graphics::{
    display::CGDisplay,
    event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};

use crate::kvm::{capture::INJECTED_MARKER, inject::Inject, keymap};

pub struct MacInject {
    source: CGEventSource,
    /// 自己维护的光标绝对位置。
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// 当前按下的鼠标按钮，决定移动事件该用 Moved 还是 Dragged。
    pressed: Option<CGMouseButton>,
    /// 光标是否已被本进程隐藏。`CGDisplayHideCursor` 是引用计数的，
    /// 多调一次隐藏就要多调一次显示才能恢复，因此必须自己记账。
    cursor_hidden: bool,
}

// SAFETY: `CGEventSource` 是不可变的 CoreFoundation 对象，Quartz Event Services
// 允许从任意线程使用。这里只需要在启动时把注入器移动到专用注入线程上，之后它
// 始终只被那一个线程访问（不共享，因此不需要 `Sync`）。
unsafe impl Send for MacInject {}

impl MacInject {
    pub fn new() -> Result<Self> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|()| anyhow::anyhow!("创建输入事件源失败"))?;
        let bounds = CGDisplay::main().bounds();
        // 用一个空事件读取当前光标位置：这是 Quartz 提供的标准做法。
        let location = CGEvent::new(source.clone())
            .map_err(|()| anyhow::anyhow!("读取当前光标位置失败"))?
            .location();
        Ok(Self {
            source,
            x: location.x,
            y: location.y,
            width: bounds.size.width,
            height: bounds.size.height,
            pressed: None,
            cursor_hidden: false,
        })
    }

    /// 焦点进入本机时调用，把光标放到入口位置。
    pub fn warp_to(&mut self, x: f64, y: f64) -> Result<()> {
        self.x = x.clamp(0.0, self.width - 1.0);
        self.y = y.clamp(0.0, self.height - 1.0);
        CGDisplay::warp_mouse_cursor_position(CGPoint::new(self.x, self.y))
            .map_err(|error| anyhow::anyhow!("移动光标失败: {error:?}"))?;
        // 让相对模式的应用重新与光标关联，否则会出现指针与视角脱节。
        CGDisplay::associate_mouse_and_mouse_cursor_position(true)
            .map_err(|error| anyhow::anyhow!("恢复光标关联失败: {error:?}"))?;
        Ok(())
    }

    fn post(&self, event: &CGEvent) {
        event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MARKER);
        event.post(CGEventTapLocation::HID);
    }

    fn point(&self) -> CGPoint {
        CGPoint::new(self.x, self.y)
    }
}

impl Inject for MacInject {
    fn mouse_to(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.x = f64::from(x).clamp(0.0, self.width - 1.0);
        self.y = f64::from(y).clamp(0.0, self.height - 1.0);

        // 按住按钮时必须发 Dragged，否则拖拽会在跨屏后中断。
        let (event_type, button) = match self.pressed {
            Some(CGMouseButton::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
            Some(CGMouseButton::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
            Some(CGMouseButton::Center) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
            None => (CGEventType::MouseMoved, CGMouseButton::Left),
        };

        let event = CGEvent::new_mouse_event(self.source.clone(), event_type, self.point(), button)
            .map_err(|()| anyhow::anyhow!("创建鼠标移动事件失败"))?;
        // 同时提供 delta，供读取原始位移的应用使用。
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, i64::from(dx));
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, i64::from(dy));
        self.post(&event);
        Ok(())
    }

    fn button(&mut self, button: u16, down: bool) -> Result<()> {
        let (event_type, cg_button) = match (button, down) {
            (1, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (1, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (2, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (2, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
            (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };

        let event =
            CGEvent::new_mouse_event(self.source.clone(), event_type, self.point(), cg_button)
                .map_err(|()| anyhow::anyhow!("创建鼠标按钮事件失败"))?;
        if button > 2 {
            // 侧键靠按钮序号区分：macOS 的 2 起对应线上的 3 起。
            event.set_integer_value_field(
                EventField::MOUSE_EVENT_BUTTON_NUMBER,
                i64::from(button) - 1,
            );
        }
        self.post(&event);
        self.pressed = if down { Some(cg_button) } else { None };
        Ok(())
    }

    fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()> {
        // 线上以 120 为一格；macOS 的 line 单位以 1 为一格。
        let lines = i32::from(delta) / 120;
        let lines = if lines == 0 && delta != 0 {
            if delta > 0 { 1 } else { -1 }
        } else {
            lines
        };
        let (vertical, sideways) = if horizontal { (0, lines) } else { (lines, 0) };
        let event = CGEvent::new_scroll_event(
            self.source.clone(),
            ScrollEventUnit::LINE,
            2,
            vertical,
            sideways,
            0,
        )
        .map_err(|()| anyhow::anyhow!("创建滚轮事件失败"))?;
        self.post(&event);
        Ok(())
    }

    fn key(&mut self, hid: u16, down: bool) -> Result<()> {
        let virtual_key =
            keymap::mac_from_hid(hid).with_context(|| format!("HID {hid:#04X} 无 macOS 对应键"))?;
        let event = CGEvent::new_keyboard_event(self.source.clone(), virtual_key, down)
            .map_err(|()| anyhow::anyhow!("创建键盘事件失败"))?;
        self.post(&event);
        Ok(())
    }

    fn warp(&mut self, x: i32, y: i32) -> Result<()> {
        self.warp_to(f64::from(x), f64::from(y))
    }

    fn set_cursor_visible(&mut self, visible: bool) -> Result<()> {
        // 已经是目标状态就跳过：引用计数多加一次就要多减一次才能恢复。
        if visible != self.cursor_hidden {
            return Ok(());
        }
        let display = CGDisplay::main();
        if visible {
            display
                .show_cursor()
                .map_err(|error| anyhow::anyhow!("显示光标失败: {error:?}"))?;
        } else {
            display
                .hide_cursor()
                .map_err(|error| anyhow::anyhow!("隐藏光标失败: {error:?}"))?;
        }
        self.cursor_hidden = !visible;
        Ok(())
    }
}

impl Drop for MacInject {
    fn drop(&mut self) {
        // 进程退出、panic 展开、调用方忘记恢复——任何一条路径都不能把用户留在
        // 「光标不见了」的状态里。
        if self.cursor_hidden {
            let _ = CGDisplay::main().show_cursor();
        }
    }
}
