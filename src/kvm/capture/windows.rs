//! Windows 输入捕获：Raw Input 读事件，低级钩子拦截本机响应。
//!
//! 两条路径分工明确，合成一条就会踩进同类方案的坑：
//!
//! 1. **读**走 Raw Input（`WM_INPUT`）。它给出原始 HID 语义——相对位移、Set 1
//!    make code 与 `E0/E1` 扩展位——并且**不参与低级钩子链**，因此不受
//!    `LowLevelHooksTimeout` 约束，也不会被别的软件挂的钩子拖慢。
//! 2. **拦**走 `WH_KEYBOARD_LL` / `WH_MOUSE_LL`。回调体只读两个原子量然后立即
//!    返回，不做序列化、不做 I/O、不加锁（`docs/kvm-design.md` §5、§6.1）。
//!
//! 回环过滤是两侧各一套：注入侧把 [`INJECTED_TAG`] 写进 `SendInput` 的
//! `dwExtraInfo`，它会原样出现在 Raw Input 的 `ulExtraInformation` /
//! `ExtraInformation` 里；钩子侧则用系统给的 `LLMHF_INJECTED` / `LLKHF_INJECTED`
//! 放行自己注入的事件。少了任一侧，A→B 的注入都会被 B 捕获后再发回 A，
//! 形成回环风暴。
//!
//! 已知平台限制：UIPI 使得非提升进程无法向提升窗口注入，也无法在其上拦截输入。
//! 这一条要在设置页明示而不是静默失败（`docs/kvm-design.md` §6.4）。

use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use windows::{
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            Threading::{
                GetCurrentThread, GetCurrentThreadId, SetThreadPriority,
                THREAD_PRIORITY_TIME_CRITICAL,
            },
        },
        UI::{
            Input::{
                GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWKEYBOARD, RAWMOUSE, RID_INPUT,
                RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RIM_TYPEMOUSE,
                RegisterRawInputDevices,
            },
            WindowsAndMessaging::{
                CallNextHookEx, ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetClipCursor, GetCursorPos, GetSystemMetrics, HHOOK,
                HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT,
                MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
                PostThreadMessageW, QS_ALLINPUT, RI_KEY_BREAK, RI_KEY_E0, RI_KEY_E1,
                RI_MOUSE_BUTTON_1_DOWN, RI_MOUSE_BUTTON_1_UP, RI_MOUSE_BUTTON_2_DOWN,
                RI_MOUSE_BUTTON_2_UP, RI_MOUSE_BUTTON_3_DOWN, RI_MOUSE_BUTTON_3_UP,
                RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN,
                RI_MOUSE_BUTTON_5_UP, RI_MOUSE_HWHEEL, RI_MOUSE_WHEEL, RegisterClassW, SM_CXSCREEN,
                SM_CYSCREEN, SetCursorPos, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL,
                WH_MOUSE_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_INPUT, WNDCLASSW,
            },
        },
    },
    core::w,
};

use crate::kvm::{
    capture::{Capture, CaptureEvent, INJECTED_TAG},
    keymap,
    ring::Producer,
    winsys::TimerResolution,
};

/// HID 用途页与用途编号，用于向系统登记要接收的原始输入设备。
mod hid {
    pub const PAGE_GENERIC_DESKTOP: u16 = 0x01;
    pub const USAGE_MOUSE: u16 = 0x02;
    pub const USAGE_KEYBOARD: u16 = 0x06;
}

/// 唤醒捕获线程用的线程消息。只为把有界等待打断，本身不携带任何语义。
const WM_CLIPIT_WAKE: u32 = WM_APP + 1;

/// 消息循环的最长空转时长。
///
/// 它**不影响输入延迟**：有 `WM_INPUT` 到达时等待会立刻返回。它只决定两件事的
/// 反应上限——停止标志被看到的时刻，以及光标钉住跟随抑制状态翻转的时刻。
const POLL_MS: u32 = 8;

/// 编译期守住上限：轮询步长一旦超过一帧，停止与光标钉住的滞后就会被用户察觉。
const _: () = assert!(POLL_MS <= 16);

/// 抑制标志，指向 [`WinCapture`] 持有的 `Arc<AtomicBool>` 内部。
///
/// 低级钩子的回调签名不带用户数据指针，只能走静态量。启动时发布、`join()` 之后
/// 清空；此期间 `WinCapture` 一直持有那个 `Arc`，指针必然有效。
static SUPPRESS: AtomicPtr<AtomicBool> = AtomicPtr::new(ptr::null_mut());

/// 捕获事件出口，指向捕获线程栈上的 [`Producer`]。
static SINK: AtomicPtr<Producer> = AtomicPtr::new(ptr::null_mut());

/// 已按下的键位图，索引为 HID Usage。
///
/// Raw Input 不提供自动重复标志，只能靠「已经按下又收到一次按下」推断。
static HELD: [AtomicU8; 32] = [const { AtomicU8::new(0) }; 32];

/// Pause 键的虚拟键码。键位表刻意不收录这颗键（见 [`hid_for`]）。
const VK_PAUSE: u16 = 0x13;

/// 鼠标按钮位标志到线上按钮编号的对照。1 左、2 右、3 中、4/5 侧键。
const BUTTONS: [(u32, u32, u16); 5] = [
    (RI_MOUSE_BUTTON_1_DOWN, RI_MOUSE_BUTTON_1_UP, 1),
    (RI_MOUSE_BUTTON_2_DOWN, RI_MOUSE_BUTTON_2_UP, 2),
    (RI_MOUSE_BUTTON_3_DOWN, RI_MOUSE_BUTTON_3_UP, 3),
    (RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, 4),
    (RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, 5),
];

pub struct WinCapture {
    suppress: Arc<AtomicBool>,
    /// 置位后捕获线程会在下一个轮询步长内退出。
    stopping: Arc<AtomicBool>,
    /// 捕获线程 ID，`stop()` 用它投递唤醒消息。
    thread_id: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Default for WinCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl WinCapture {
    pub fn new() -> Self {
        Self::with_suppress_flag(Arc::new(AtomicBool::new(false)))
    }

    /// 用外部提供的抑制标志构造。会话状态机与捕获后端必须共享同一个标志，
    /// 否则「切换焦点」与「吞掉本机输入」会各说各话。
    pub fn with_suppress_flag(suppress: Arc<AtomicBool>) -> Self {
        Self {
            suppress,
            stopping: Arc::new(AtomicBool::new(false)),
            thread_id: Arc::new(AtomicU32::new(0)),
            thread: None,
        }
    }
}

impl Capture for WinCapture {
    fn start(&mut self, sink: Producer) -> Result<()> {
        if self.thread.is_some() {
            bail!("捕获线程已经在运行");
        }
        for byte in &HELD {
            byte.store(0, Ordering::Relaxed);
        }
        // 发布抑制标志供钩子读取。`self` 持有这个 Arc 直到 stop() 收线程之后，
        // 因此指针在钩子存活的整个期间都有效。
        SUPPRESS.store(Arc::as_ptr(&self.suppress).cast_mut(), Ordering::Release);
        self.stopping.store(false, Ordering::Release);

        let stopping = Arc::clone(&self.stopping);
        let thread_id = Arc::clone(&self.thread_id);
        let suppress = Arc::clone(&self.suppress);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let thread = std::thread::Builder::new()
            .name("clipit-kvm-capture".into())
            .spawn(move || {
                thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
                // 提优先级失败不致命：延迟会略高，功能仍然完整。
                let _ =
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
                // 同理：省电策略会给后台进程降频，直接反映成输入延迟抖动。
                if let Err(error) = crate::kvm::winsys::disable_power_throttling() {
                    eprintln!("{error:#}");
                }

                match Installed::acquire(&sink) {
                    Ok(installed) => {
                        let _ = ready_tx.send(Ok(()));
                        pump(&stopping, &suppress);
                        // 显式丢弃，强调「恢复本机输入」发生在线程退出之前。
                        drop(installed);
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
                SUPPRESS.store(ptr::null_mut(), Ordering::Release);
                bail!("{message}")
            }
            Err(_) => {
                let _ = thread.join();
                SUPPRESS.store(ptr::null_mut(), Ordering::Release);
                bail!("捕获线程未能报告启动结果")
            }
        }
    }

    fn set_suppress(&self, suppress: bool) {
        // Relaxed 足够：钩子只需要最终看到新值，不需要与其它内存操作建立顺序。
        self.suppress.store(suppress, Ordering::Relaxed);
    }

    fn stop(&mut self) {
        // 先放行本机输入：即使后面的停止过程出错，用户的键鼠也不会被锁死。
        self.suppress.store(false, Ordering::Relaxed);
        self.stopping.store(true, Ordering::Release);

        // 立刻唤醒捕获线程。这条消息**不是**正确性的前提——即使它没送达，
        // 有界等待也会在一个轮询步长内让循环看到停止标志。macOS 后端当年正是
        // 因为把停止完全寄托在一次唤醒上，撞上「线程尚未进入 run loop」的竞态
        // 而挂死 join()；有界等待从结构上消除了这一类问题。
        let id = self.thread_id.load(Ordering::Acquire);
        if id != 0 {
            let _ = unsafe { PostThreadMessageW(id, WM_CLIPIT_WAKE, WPARAM(0), LPARAM(0)) };
        }

        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // 线程 ID 会被系统回收再分配给别的线程，留着它会让重复的 stop()
        // 把唤醒消息投给一个毫不相干的线程。
        self.thread_id.store(0, Ordering::Release);
        // 钩子已随线程退出卸载，此时清空指针不会再被回调读到。
        SUPPRESS.store(ptr::null_mut(), Ordering::Release);
    }
}

impl Drop for WinCapture {
    fn drop(&mut self) {
        // 进程正常退出、panic 展开、或调用方忘记 stop() 时都必须恢复本机输入。
        self.stop();
    }
}

/// 会话期间向系统安装的全部状态。
///
/// 用 `Drop` 统一拆除，保证任何退出路径都会卸载钩子、放开光标并成对释放定时器
/// 精度。进程异常终止时 Windows 也会自动卸载本进程的钩子并解除 `ClipCursor`，
/// 因此**任何路径都不会让用户的键鼠被永久锁死**（`docs/kvm-design.md` §8.5）。
struct Installed {
    window: HWND,
    keyboard: HHOOK,
    mouse: HHOOK,
    /// 结构体自身的 `Drop` 跑完之后才释放，顺序天然正确。
    _timer: TimerResolution,
}

impl Installed {
    fn acquire(sink: &Producer) -> Result<Self> {
        let instance = unsafe { GetModuleHandleW(None) }.context("读取模块句柄失败")?;

        // 定时器精度与消息循环同生命周期。它是 RAII 的，因此下面任何一处
        // `?` 或 `bail!` 提前返回都会自动放掉，不需要额外的回滚代码。
        let timer = TimerResolution::acquire();

        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class_name()?,
                w!("ClipIt KVM"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                // 仅消息窗口：不占桌面，也不会被任务栏或 Alt+Tab 看到。
                Some(HWND_MESSAGE),
                None,
                Some(instance.into()),
                None,
            )
        }
        .context("创建 Raw Input 消息窗口失败")?;

        // 发布事件出口。回调只会在本线程上被调用，而 `sink` 是捕获线程的参数，
        // 在 Drop 清空这个指针之前一直存活。
        SINK.store(ptr::from_ref(sink).cast_mut(), Ordering::Release);

        let devices = [
            raw_device(hid::USAGE_MOUSE, RIDEV_INPUTSINK.0, window),
            raw_device(hid::USAGE_KEYBOARD, RIDEV_INPUTSINK.0, window),
        ];
        // RIDEV_INPUTSINK：窗口不在前台也能收到输入，这是跨屏接管的前提。
        if let Err(error) =
            unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }
        {
            SINK.store(ptr::null_mut(), Ordering::Release);
            let _ = unsafe { DestroyWindow(window) };
            return Err(error).context("登记原始输入设备失败");
        }

        let hooks = unsafe {
            (
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard), Some(instance.into()), 0),
                SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse), Some(instance.into()), 0),
            )
        };
        let (keyboard, mouse) = match hooks {
            (Ok(keyboard), Ok(mouse)) => (keyboard, mouse),
            (keyboard, mouse) => {
                // 只装上一半的钩子会让「焦点在远端时本机不响应」半失效，
                // 必须整体回滚。
                if let Ok(hook) = keyboard {
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                }
                if let Ok(hook) = mouse {
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                }
                SINK.store(ptr::null_mut(), Ordering::Release);
                unregister_raw_input();
                let _ = unsafe { DestroyWindow(window) };
                bail!(
                    "安装低级输入钩子失败；若目标程序以管理员身份运行，请同样以管理员身份启动 ClipIt"
                );
            }
        };

        Ok(Self {
            window,
            keyboard,
            mouse,
            _timer: timer,
        })
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        unsafe {
            // 顺序要紧：先摘钩子，本机输入立刻恢复响应。
            let _ = UnhookWindowsHookEx(self.keyboard);
            let _ = UnhookWindowsHookEx(self.mouse);
            unregister_raw_input();
            let _ = DestroyWindow(self.window);
            let _ = ClipCursor(None);
        }
        // 必须早于 `Producer` 被丢弃：回调是同线程调用，此刻不可能有回调在途。
        SINK.store(ptr::null_mut(), Ordering::Release);
        // `_timer` 在本函数返回后随字段一起释放，定时器精度就此还原。
    }
}

fn raw_device(usage: u16, flags: u32, window: HWND) -> RAWINPUTDEVICE {
    RAWINPUTDEVICE {
        usUsagePage: hid::PAGE_GENERIC_DESKTOP,
        usUsage: usage,
        dwFlags: RAWINPUTDEVICE_FLAGS(flags),
        hwndTarget: window,
    }
}

fn unregister_raw_input() {
    // 注销时 hwndTarget 必须为空，否则调用会被拒绝。
    let devices = [
        raw_device(hid::USAGE_MOUSE, RIDEV_REMOVE.0, HWND::default()),
        raw_device(hid::USAGE_KEYBOARD, RIDEV_REMOVE.0, HWND::default()),
    ];
    let _ = unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) };
}

/// 注册消息窗口类。类名带 ClipIt 前缀，避免与 Synergy / LocalSend 或宿主程序撞名。
///
/// 类是进程级的且不随窗口销毁，因此只需成功注册一次。**失败不写入 `OnceLock`**：
/// 缓存一次失败会让之后每一次 `start()` 都无法恢复，只能重启进程。
fn class_name() -> Result<windows::core::PCWSTR> {
    static REGISTERED: OnceLock<()> = OnceLock::new();

    if REGISTERED.get().is_none() {
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: unsafe { GetModuleHandleW(None) }
                .context("读取模块句柄失败")?
                .into(),
            lpszClassName: w!("ClipItKvmRawInput"),
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            // 类已存在也返回 0。这在正常重启捕获时不会发生（有 OnceLock 挡着），
            // 但进程内若有别处注册过同名类，视作成功而不是硬失败。
            let last = unsafe { GetLastError() };
            if last != ERROR_CLASS_ALREADY_EXISTS {
                bail!("注册 Raw Input 消息窗口类失败: {last:?}");
            }
        }
        let _ = REGISTERED.set(());
    }
    Ok(w!("ClipItKvmRawInput"))
}

/// 消息循环。
///
/// `WM_INPUT` 在这里被派发到 [`wndproc`]，事件随即进入环形队列。等待有上界，
/// 因此停止与光标钉住都不依赖任何一条消息必须送达。
fn pump(stopping: &AtomicBool, suppress: &AtomicBool) {
    let mut pinned: Option<RECT> = None;
    // 抑制开始前光标在哪，解除时放回去。
    let mut parked_from: Option<POINT> = None;
    while !stopping.load(Ordering::Acquire) {
        let mut message = MSG::default();
        // 抽干队列。不调用 TranslateMessage：仅消息窗口不需要字符翻译。
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&message) };
        }

        // 钩子已经吞掉了移动事件；钉住光标是钩子被系统跳过
        // （`LowLevelHooksTimeout`）时的兜底，防止本机指针跟着漂移。
        match (suppress.load(Ordering::Relaxed), pinned) {
            (true, None) => {
                parked_from = current_cursor();
                pinned = pin_cursor();
            }
            // 每轮重新断言，而不是只在抑制状态翻转时钉一次：注入侧的 `warp()`
            // 会主动解除 clip（否则落点会被钳住），只靠边沿触发的话 clip 一去
            // 不回，本机指针就会在抑制期间跟着漂。断言时复用最初钉住的矩形而不
            // 是当前光标位置，这样即使钩子被跳过导致指针漂了一下，也会被拉回去。
            (true, Some(rect)) => reassert_cursor_clip(&rect),
            (false, Some(_)) => {
                pinned = None;
                let _ = unsafe { ClipCursor(None) };
                if let Some(point) = parked_from.take() {
                    // 放回抑制开始前的位置：停到角落是为了不碍眼，不是要挪走它。
                    let _ = unsafe { SetCursorPos(point.x, point.y) };
                }
            }
            (false, None) => {}
        }

        unsafe {
            MsgWaitForMultipleObjectsEx(None, POLL_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
    if pinned.is_some() {
        let _ = unsafe { ClipCursor(None) };
        if let Some(point) = parked_from {
            let _ = unsafe { SetCursorPos(point.x, point.y) };
        }
    }
}

fn current_cursor() -> Option<POINT> {
    let mut point = POINT::default();
    // SAFETY: 输出缓冲是本地变量。
    unsafe { GetCursorPos(&mut point) }.ok().map(|()| point)
}

/// 把光标停到屏幕右下角并钉在 1×1 矩形里，返回钉住的矩形。
///
/// 停到角落是 Windows 上「隐藏光标」的安全做法：焦点在对端时本机光标该消失，
/// 但 `SetSystemCursor` 换透明光标会在进程崩溃后让整机没有光标，代价太大
/// （`docs/kvm-design.md` §16.4）。停到角落只留下 1 px 痕迹，且随时可恢复。
fn pin_cursor() -> Option<RECT> {
    // SAFETY: 纯值参数的查询。
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let corner = POINT {
        x: (width - 1).max(0),
        y: (height - 1).max(0),
    };
    let _ = unsafe { SetCursorPos(corner.x, corner.y) };
    let point = current_cursor().unwrap_or(corner);
    let rect = RECT {
        left: point.x,
        top: point.y,
        right: point.x + 1,
        bottom: point.y + 1,
    };
    if unsafe { ClipCursor(Some(&rect)) }.is_err() {
        return None;
    }
    Some(rect)
}

/// 若当前的 clip 矩形已不是我们钉的那个，就重新钉一次。
///
/// 读一次再决定写，避免在没人动过 clip 的常态下每 8 ms 白调一次系统调用。
fn reassert_cursor_clip(rect: &RECT) {
    let mut current = RECT::default();
    if unsafe { GetClipCursor(&mut current) }.is_ok() && same_rect(&current, rect) {
        return;
    }
    let _ = unsafe { ClipCursor(Some(rect)) };
}

fn same_rect(left: &RECT, right: &RECT) -> bool {
    left.left == right.left
        && left.top == right.top
        && left.right == right.right
        && left.bottom == right.bottom
}

/// 当前是否要吞掉本机输入。
#[inline]
fn suppressing() -> bool {
    let flag = SUPPRESS.load(Ordering::Acquire);
    // SAFETY: 指针来自 `WinCapture` 持有的 `Arc<AtomicBool>`，在钩子被卸载
    // （`stop()` 里 join 之后才清空）之前始终有效；非空即可解引用。
    !flag.is_null() && unsafe { &*flag }.load(Ordering::Relaxed)
}

unsafe extern "system" fn wndproc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        on_raw_input(lparam);
    }
    // `WM_INPUT` 也要交给默认处理，让系统回收原始输入缓冲。
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// `WM_INPUT` 处理：读字段 → 打包 → 入队，别的一概不做。
fn on_raw_input(lparam: LPARAM) {
    let sink = SINK.load(Ordering::Acquire);
    if sink.is_null() {
        return;
    }
    // SAFETY: 指针指向捕获线程栈上的 `Producer`，由 `Installed` 在同一线程上
    // 发布与清空；本函数只在该线程的消息派发中被调用，因此目标必然存活。
    let sink = unsafe { &*sink };

    let mut raw = RAWINPUT::default();
    let mut size = size_of::<RAWINPUT>() as u32;
    // SAFETY: `lparam` 是系统给出的 HRAWINPUT 句柄；缓冲区大小如实传入，
    // 只登记了鼠标与键盘，二者都装得下。
    let copied = unsafe {
        GetRawInputData(
            HRAWINPUT(lparam.0 as *mut c_void),
            RID_INPUT,
            Some(ptr::from_mut(&mut raw).cast::<c_void>()),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == 0 || copied == u32::MAX {
        return;
    }

    if raw.header.dwType == RIM_TYPEMOUSE.0 {
        // SAFETY: `dwType` 表明联合体当前是 mouse 分支。
        let mouse = unsafe { raw.data.mouse };
        // 自己注入的事件不再捕获，否则会形成 A→B→A 的回环风暴。
        if mouse.ulExtraInformation != INJECTED_TAG {
            translate_mouse(&mouse, sink);
        }
    } else if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        // SAFETY: `dwType` 表明联合体当前是 keyboard 分支。
        let keyboard = unsafe { raw.data.keyboard };
        if keyboard.ExtraInformation != INJECTED_TAG {
            translate_keyboard(&keyboard, sink);
        }
    }
}

fn translate_mouse(mouse: &RAWMOUSE, sink: &Producer) {
    // 只接受相对位移。绝对模式来自数位板与远程桌面，把它当相对量会让光标乱飞，
    // 宁可丢弃也不要送出一个语义不同的位移。
    if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 && (mouse.lLastX != 0 || mouse.lLastY != 0) {
        sink.push(
            CaptureEvent::Motion {
                dx: clamp_i16(mouse.lLastX),
                dy: clamp_i16(mouse.lLastY),
            }
            .pack(),
        );
    }

    // SAFETY: 联合体两个分支是同一段 32 位的不同视图，读位域有定义。
    let buttons = unsafe { mouse.Anonymous.Anonymous };
    let flags = u32::from(buttons.usButtonFlags);

    for (down_mask, up_mask, button) in BUTTONS {
        if flags & down_mask != 0 {
            sink.push(CaptureEvent::Button { button, down: true }.pack());
        }
        if flags & up_mask != 0 {
            sink.push(
                CaptureEvent::Button {
                    button,
                    down: false,
                }
                .pack(),
            );
        }
    }

    // 滚轮：`usButtonData` 是带符号量，120 为一格，与线上口径一致，直接透传。
    let wheel = buttons.usButtonData as i16;
    if wheel != 0 {
        if flags & RI_MOUSE_WHEEL != 0 {
            sink.push(CaptureEvent::Wheel { dx: 0, dy: wheel }.pack());
        }
        if flags & RI_MOUSE_HWHEEL != 0 {
            sink.push(CaptureEvent::Wheel { dx: wheel, dy: 0 }.pack());
        }
    }
}

fn translate_keyboard(keyboard: &RAWKEYBOARD, sink: &Producer) {
    let Some(hid) = hid_for(keyboard.MakeCode, u32::from(keyboard.Flags), keyboard.VKey) else {
        return;
    };
    let down = u32::from(keyboard.Flags) & RI_KEY_BREAK == 0;

    // Raw Input 不提供自动重复标志，只能靠「已经按下又收到一次按下」推断。
    let index = usize::from(hid) / 8;
    let bit = 1_u8 << (usize::from(hid) % 8);
    let mut repeat = false;
    if let Some(slot) = HELD.get(index) {
        let previous = slot.load(Ordering::Relaxed);
        repeat = down && previous & bit != 0;
        slot.store(
            if down {
                previous | bit
            } else {
                previous & !bit
            },
            Ordering::Relaxed,
        );
    }

    sink.push(CaptureEvent::Key { hid, down, repeat }.pack());
}

/// 把一份原始键盘报文解析成 HID Usage，无法安全表示的键返回 `None`。
fn hid_for(make_code: u16, flags: u32, virtual_key: u16) -> Option<u16> {
    // Pause/Break 是 `E1 1D 45 E1 9D C5` 这样的多字节序列，它的 make code 0x1D
    // 与左 Ctrl 完全相同。按单字节查表会把 Pause 错认成 Ctrl，直接丢弃——
    // 键位表也正是因为这个歧义刻意没有收录它。
    if flags & RI_KEY_E1 != 0 {
        return None;
    }
    // 同一个序列的第二段 `45` 又与 NumLock 的 make code 完全相同，而它**不带**
    // E1 前缀，上面那条拦不住。只看扫描码会让一次 Pause 变成对端的一次 NumLock
    // 切换，因此这里按虚拟键把整颗 Pause 拦掉。
    if virtual_key == VK_PAUSE {
        return None;
    }
    // 0xFF 是 Ctrl+NumLock、PrintScreen 等组合产生的占位键，没有物理含义。
    if virtual_key == 0xFF || make_code == 0 {
        return None;
    }
    let code = u8::try_from(make_code).ok()?;
    keymap::hid_from_win(code, flags & RI_KEY_E0 != 0)
}

unsafe extern "system" fn ll_keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && suppressing() {
        // SAFETY: `code >= 0` 时系统保证 lparam 指向一个有效的 KBDLLHOOKSTRUCT。
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // 自己注入的事件必须放行，否则本机会吞掉从对端发来的输入。
        if info.flags.0 & LLKHF_INJECTED.0 == 0 {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn ll_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && suppressing() {
        // SAFETY: 同上，`code >= 0` 时 lparam 指向有效的 MSLLHOOKSTRUCT。
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if info.flags & LLMHF_INJECTED == 0 {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn clamp_i16(value: i32) -> i16 {
    value.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kvm::capture::INJECTED_MARKER;

    #[test]
    fn the_injection_tag_survives_the_trip_through_raw_input() {
        // Raw Input 的 ExtraInformation 只有 32 位；标记必须完整装得下，
        // 否则注入的事件会被当成外来事件重新捕获，形成回环风暴。
        assert_eq!(i64::from(INJECTED_TAG), INJECTED_MARKER);
    }

    #[test]
    fn button_masks_are_distinct() {
        // 任何两个按钮共用位标志都会让按下张冠李戴。
        let mut seen = Vec::new();
        for (down, up, button) in BUTTONS {
            assert_ne!(down, up, "按钮 {button} 的按下与抬起标志相同");
            assert!(
                !seen.contains(&down),
                "按钮 {button} 的按下标志与其它键重复"
            );
            assert!(!seen.contains(&up), "按钮 {button} 的抬起标志与其它键重复");
            seen.push(down);
            seen.push(up);
        }
    }

    #[test]
    fn buttons_are_numbered_one_to_five() {
        let numbers: Vec<u16> = BUTTONS.iter().map(|(_, _, button)| *button).collect();
        assert_eq!(numbers, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn pause_is_rejected_instead_of_being_mistaken_for_control() {
        // Pause 的第一段 make code 与左 Ctrl 同为 0x1D，仅靠 E1 前缀区分。
        // 放过去就会让对端收到一个永远不会抬起的 Ctrl。
        assert_eq!(hid_for(0x1D, RI_KEY_E1, VK_PAUSE), None);
        assert_eq!(hid_for(0x1D, 0, 0x11), Some(keymap::usage::LEFT_CONTROL));
    }

    #[test]
    fn pause_is_rejected_instead_of_being_mistaken_for_numlock() {
        // Pause 的第二段 `45` 与 NumLock 的 make code 完全相同，且**不带** E1
        // 前缀。只看扫描码会让一次 Pause 变成对端的一次 NumLock 切换。
        assert_eq!(hid_for(0x45, 0, VK_PAUSE), None);
        // 真正的 NumLock（虚拟键 0x90）必须照常通过。
        assert_eq!(hid_for(0x45, 0, 0x90), Some(0x53));
    }

    #[test]
    fn placeholder_keys_are_rejected() {
        assert_eq!(hid_for(0x1D, 0, 0xFF), None, "0xFF 是占位键，不该上线");
        assert_eq!(hid_for(0, 0, 0x11), None, "make code 0 不是真实按键");
    }

    #[test]
    fn the_extended_bit_separates_left_and_right_control() {
        assert_eq!(hid_for(0x1D, 0, 0x11), Some(keymap::usage::LEFT_CONTROL));
        assert_eq!(
            hid_for(0x1D, RI_KEY_E0, 0xA3),
            Some(keymap::usage::RIGHT_CONTROL)
        );
    }

    #[test]
    fn the_break_flag_is_not_part_of_key_lookup() {
        // 抬起与按下必须解析成同一个 HID，否则会漏抬起而卡键。
        assert_eq!(hid_for(0x1E, RI_KEY_BREAK, 0x41), hid_for(0x1E, 0, 0x41));
    }

    #[test]
    fn unmappable_keys_are_dropped_rather_than_guessed() {
        // PrintScreen 的 `E0 2A` 在键位表里没有对应项，必须落到 None。
        assert_eq!(hid_for(0x2A, RI_KEY_E0, 0x2C), None);
    }

    #[test]
    fn clamping_saturates_instead_of_wrapping() {
        assert_eq!(clamp_i16(i32::MAX), i16::MAX);
        assert_eq!(clamp_i16(i32::MIN), i16::MIN);
        assert_eq!(clamp_i16(-7), -7);
    }
}
