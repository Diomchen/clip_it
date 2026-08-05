# ClipIt KVM：跨屏鼠标键盘共享设计文稿

> 状态：设计草案（未实现）。目标版本 v0.6.0。
> 目标：提供与 Synergy 3 等价的多端跨屏鼠标键盘能力，并在**可测量、可复现**的
> 口径下取得更低的端到端输入延迟。

---

## 1. 目标与非目标

### 目标

- 多台设备（Windows / macOS）按屏幕拓扑拼接，鼠标移出边缘即接管对端输入。
- 键盘、鼠标移动、按键、滚轮（含高分辨率滚轮）、鼠标 4/5 键全量转发。
- 跨屏切换时自动同步剪贴板（复用已有的 `clipboard.rs` 通道，不重复造轮子）。
- 端到端输入延迟在有线千兆链路上 P50 < 1.5 ms、P99 < 3 ms；Wi‑Fi 6 上
  P50 < 4 ms、P99 < 12 ms（定义与测法见 §13）。
- 与 Synergy 3、LocalSend 完全共存：独立进程名、端口、配置目录、发现标识。

### 非目标（本期不做）

- 画面串流、拖拽文件跨屏落地（后续可复用 `transfer.rs`）。
- Linux 捕获后端（协议与核心状态机保持平台无关，后端留接口）。
- 文件负载加密策略变更（保持 AGENT.md 现有立场，见 §9.4 的例外说明）。

---

## 2. 为什么这套设计能比 Synergy 3 更低延迟

不预设 Synergy 3 的具体毫秒数字——那必须实测（§13）。这里只列**机制层面**的
差异，每一条都是可以独立验证的延迟来源：

| # | Synergy 3 的机制约束 | ClipIt KVM 的做法 | 预期收益 |
|---|---|---|---|
| 1 | 输入事件走 TCP（barrier 协议族，24800）。单个丢包触发重传，队头阻塞会把**其后所有已到达的事件**一起卡住，Wi‑Fi 上一次 RTO 就是几十到几百毫秒 | 热路径走 UDP，不重传；用「累计计数器 + 冗余捎带 + 关键帧」实现**自愈**（§7.3） | 消除尾部延迟尖峰，P99/P99.9 改善最大 |
| 2 | TCP 小包受 Nagle / delayed‑ACK 交互影响；即使关掉 Nagle，拥塞控制仍会在链路抖动时限速 | 无连接、无拥塞窗口、无 ACK 时钟；固定 ≤200 B 单包，不分片 | 去掉不可控的排队时延 |
| 3 | 依赖 `WH_KEYBOARD_LL`/`WH_MOUSE_LL` 低级钩子读事件。钩子回调串行在钩子线程消息队列上，且受 `LowLevelHooksTimeout` 约束；回调里做序列化和网络 I/O 会被系统整体拖慢 | Raw Input（`WM_INPUT`）在专用线程读取，低级钩子**只做拦截、立即返回 1，不做任何工作**（§6.1） | 捕获抖动从「毫秒级不可控」降到「亚毫秒可控」 |
| 4 | 事件在通用事件循环里被聚合处理，调度粒度受 GUI 循环影响 | 捕获/编码/发送/注入全部在**专用 OS 线程**上，macOS 用 `THREAD_TIME_CONSTRAINT_POLICY` 实时策略，Windows 提 `THREAD_PRIORITY_TIME_CRITICAL`；tokio 完全不进热路径 | 去掉调度抖动 |
| 5 | 网络包是 best‑effort。Wi‑Fi 上与后台下载、云盘同步竞争同一个 AC_BE 队列 | UDP 套接字打 DSCP EF（`IP_TOS=0xB8`），映射到 Wi‑Fi WMM **AC_VO** 语音队列 | Wi‑Fi 中位数与尾部延迟显著下降（实测项） |
| 6 | 跨屏切换时才建立/唤醒数据路径，第一跳付 ARP/路由/拥塞探测成本 | 链路常热：200 ms 保活 + 光标接近边缘时的**预热包**（§8.3） | 消除切换瞬间的首包尖峰 |
| 7 | JSON/文本化协议开销 | 手写小端二进制，定长 header，热路径**零分配**（预分配数组 + `sendto` 一次系统调用） | 编码耗时 ~50 ns 量级 |

> ClipIt 现有的 `write_json`/`read_json`（`src/transfer.rs:1256`）是长度前缀 JSON，
> 适合控制面，**绝不能用于输入热路径**。KVM 引入独立的二进制编解码器。

---

## 3. 延迟预算与验收指标

端到端定义：**源机 HID 事件到达内核的时刻** → **目标机把事件注入系统事件流的时刻**。
（不含目标机的合成器与显示器延迟；那部分两个产品一致，且只能用高速摄像测。）

| 阶段 | 预算（有线 1GbE） | 说明 |
|---|---:|---|
| 内核 → 捕获回调 | 0.15 – 0.8 ms | OS 决定，两产品同基线；我们只保证不额外拖慢 |
| 捕获线程 → 发送线程（SPSC 环形队列） | < 0.02 ms | 无锁，无分配 |
| 编码 + BLAKE3 keyed MAC + 加密 | < 0.01 ms | 64 B 输入，纳秒量级 |
| `sendto` 系统调用 | 0.01 – 0.03 ms | |
| 线路 + 交换机 | 0.05 – 0.15 ms | 200 B 包在 1GbE 上传输时间 ~1.6 µs，其余是转发 |
| `recvfrom` + 校验 + 解码 | < 0.03 ms | |
| 注入（`SendInput` / `CGEventPost`） | 0.2 – 1.0 ms | OS 决定 |
| **合计目标** | **P50 < 1.5 ms，P99 < 3 ms** | |

Wi‑Fi 6（同 AP、5 GHz、EF 标记）目标：P50 < 4 ms，P99 < 12 ms，P99.9 < 25 ms。

**验收门槛**：在同一套硬件、同一次测试会话内交替运行 Synergy 3 与 ClipIt KVM，
ClipIt 在 P50、P99、P99.9 三个分位上**全部不劣于**，且 P99.9 至少改善 30%。
达不到就不发布该能力（§13 给出测量方法）。

---

## 4. 总体架构

```
        源机 (Active)                                目标机 (Passive)
┌──────────────────────────────┐            ┌──────────────────────────────┐
│ capture thread (RT prio)     │            │ inject thread (RT prio)      │
│  Win: Raw Input + LL 拦截钩子 │            │  Win: SendInput(SCANCODE)    │
│  mac: CGEventTap @HID        │            │  mac: CGEventPost @HID       │
│         │ SPSC ring          │            │        ▲ SPSC ring           │
│         ▼                    │            │        │                     │
│ net thread ── encode+MAC ────┼── UDP 42492 ┼──► net thread ── verify ─────│
│         ▲                    │  (DSCP EF)  │        │ decode              │
│         │                    │            │        │                     │
│ session state machine        │◄── TCP 42490 ──►│ session state machine    │
│  边缘检测 / 预热 / 切换       │  控制面：握手、布局、配对、心跳统计         │
└──────────────────────────────┘            └──────────────────────────────┘
              ▲                                            ▲
              └──────── UDP 42489 组播发现（沿用现有 Announcement）────────┘
```

- **发现**：沿用 `discovery.rs`。`Announcement` 增加 `#[serde(default)]` 的
  `capabilities: Vec<String>`（含 `"kvm"`）与 `kvm_port: Option<u16>`。
  **不动 `DISCOVERY_MAGIC` 与 `PROTOCOL_VERSION`**——`discovery.rs:96` 对二者
  做严格相等校验，一旦改动，所有 v4 老设备会互相看不见；而 serde 默认忽略未知
  字段，新增字段对老设备天然兼容。
- **控制面**：复用现有 TCP 42490 与 `Request` 枚举，新增变体
  `KvmHello / KvmLayout / KvmSessionKey / KvmStats`。控制面继续用 JSON，无所谓延迟。
- **数据面**：新增 UDP `KVM_INPUT_PORT = 42_492`。仅此一个新端口。

端口占用总表（补充到 README 的共存表）：

| 功能 | 协议/端口 |
|---|---|
| 设备发现 | UDP 组播 `239.255.42.89:42489` |
| 文件/控制 | TCP `0.0.0.0:42490` |
| 托盘单例 | TCP `127.0.0.1:42491` |
| **KVM 输入** | **UDP `0.0.0.0:42492`** |

Synergy 用 24800，LocalSend 用 53317，均不冲突。

---

## 5. 线程模型与热路径规则

新增 `src/kvm/` 模块，热路径**不使用 tokio**：

```
kvm/
  mod.rs        // 对外入口：start(config) -> KvmHandle
  wire.rs       // 二进制编解码 + MAC/加密（no_alloc, #[inline]）
  net.rs        // UdpSocket 收发线程、保活、时钟估计
  session.rs    // 状态机：Local / Switching / Remote，看门狗
  layout.rs     // 屏幕拓扑、边缘命中、迟滞
  keymap.rs     // HID Usage <-> Win scancode / mac virtual keycode
  capture/      // windows.rs, macos.rs
  inject/       // windows.rs, macos.rs
  bench.rs      // clip-it kvm bench
```

热路径硬规则（写进 AGENT.md 维护指南）：

1. 捕获线程、注入线程、网络线程都是 `std::thread`，不是 tokio task。
2. 热路径禁止：堆分配、`serde_json`、锁（用 SPSC 环形队列）、日志 I/O、`format!`。
3. 每个输入事件最多触发**一次** `sendto`；多事件同帧到达时合并进同一包。
4. 统计计数用原子量累加，采样由控制面线程异步读取。
5. 捕获回调（LL 钩子 / EventTap 回调）内只做：读字段 → 写环形队列 → 返回。

---

## 6. 输入捕获与注入

### 6.1 Windows

**捕获（读）**：`RegisterRawInputDevices` 注册鼠标 + 键盘，带 `RIDEV_INPUTSINK`，
在一个专用的隐藏消息窗口线程上处理 `WM_INPUT`。Raw Input 提供原始 HID 报文语义
（相对位移、`MAKECODE` 扫描码、`RI_KEY_E0/E1` 扩展位），并且**不参与低级钩子链**，
不受 `LowLevelHooksTimeout` 影响。

**拦截（屏蔽本机）**：当焦点在远端时必须让本机不响应输入。安装
`WH_KEYBOARD_LL` / `WH_MOUSE_LL`，回调体只做一件事：

```rust
unsafe extern "system" fn ll_mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 && SUPPRESS.load(Ordering::Relaxed) && !is_injected(l) {
        return LRESULT(1); // 吞掉，不做任何其它工作
    }
    CallNextHookEx(None, code, w, l)
}
```

- 通过 `LLMHF_INJECTED` / `LLKHF_INJECTED` 标志放行自己注入的事件，避免回环。
- 同时 `ClipCursor` 把光标钉在 1×1 矩形并隐藏，防止本机指针漂移。
- 线程优先级：`SetThreadPriority(THREAD_PRIORITY_TIME_CRITICAL)`，
  进程 `SetProcessInformation` 关闭节流（`PROCESS_POWER_THROTTLING_EXECUTION_SPEED`）。
- `timeBeginPeriod(1)` 仅在会话激活期间调用，退出时成对释放。

**注入**：`SendInput`。
- 鼠标移动：`MOUSEEVENTF_MOVE` 相对模式（不带 `ABSOLUTE`），保持与源机相同的
  原始 delta 语义；鼠标加速由目标机自己的设置决定，可在设置里选「透传原始
  delta」或「按目标机 DPI 归一化」。
- 键盘：`KEYEVENTF_SCANCODE`（+ `KEYEVENTF_EXTENDEDKEY`），**发扫描码而非虚拟键**，
  这样目标机用自己的键盘布局解释，中文/德语/Dvorak 布局都不会错位。
- 已知限制：UIPI 使得**非提升进程无法向提升窗口注入**。设置页要明确提示
  「以管理员身份运行才能控制提升窗口」，Synergy 也是同样的限制。

### 6.2 macOS

**捕获 + 拦截**：`CGEventTapCreate(kCGHIDEventTapLocation, kCGHeadInsertEventTap,
kCGEventTapOptionDefault, mask, cb, ctx)`。`Default`（非 `ListenOnly`）模式允许
回调返回 `NULL` 来**吞掉**事件，天然满足屏蔽本机的需求，不需要第二套机制。

- Tap 挂在**专用线程自己的 CFRunLoop** 上，不复用主线程（主线程跑 tao 事件循环）。
- 线程用 `thread_policy_set(THREAD_TIME_CONSTRAINT_POLICY)` 设为实时：
  `period = 1ms, computation = 100µs, constraint = 500µs, preemptible = false`。
- 鼠标位移读 `kCGMouseEventDeltaX/Y`（原始 delta，不受指针加速二次影响）；
  键盘读 `kCGKeyboardEventKeycode`。
- Tap 可能被系统在超时后禁用，必须监听 `kCGEventTapDisabledByTimeout` /
  `ByUserInput` 并立即 `CGEventTapEnable` 重新启用（这是 EventTap 方案最常见的
  线上故障，必须处理）。
- 权限：需要「辅助功能」与「输入监控」两项授权。首启引导页 + 深链
  `x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent`。
- **Secure Input**：当前台应用调用了 `EnableSecureEventInput`（密码框、终端
  `Secure Keyboard Entry`）时，EventTap 收不到按键。这是系统级限制，Synergy 同样
  受限。行为约定：检测到 `IsSecureEventInputEnabled()` 为真时，在托盘显示提示并
  自动把焦点交还本机，绝不静默丢键。

**注入**：`CGEventCreateMouseEvent` / `CGEventCreateKeyboardEvent` +
`CGEventPost(kCGHIDEventTapLocation)`。
- 鼠标移动用 `kCGEventMouseMoved` 并设置 `kCGMouseEventDeltaX/Y`，同时用
  `CGWarpMouseCursorPosition` 维护绝对坐标，配合
  `CGAssociateMouseAndMouseCursorPosition(true)`，避免游戏类相对模式应用错位。
- 注入事件打上自定义 `CGEventSetIntegerValueField(kCGEventSourceUserData, MAGIC)`，
  捕获侧据此过滤回环。

### 6.3 平台后端接口

```rust
pub trait Capture: Send {
    fn start(&mut self, sink: Producer) -> Result<()>;
    fn set_suppress(&self, suppress: bool);   // 是否吞掉本机输入
    fn stop(&mut self);
}

pub trait Inject: Send {
    fn mouse_move(&mut self, dx: i32, dy: i32) -> Result<()>;
    fn button(&mut self, button: u16, down: bool) -> Result<()>;
    fn wheel(&mut self, delta: i16, horizontal: bool) -> Result<()>;
    fn key(&mut self, hid: u16, down: bool) -> Result<()>;
    fn warp(&mut self, x: i32, y: i32) -> Result<()>;
}
```

### 6.4 Windows 后端接入指引

协议、自愈状态机、键位表、屏幕拓扑、会话状态机、运行循环**全部是平台无关的**，
且已有 135 个单元测试覆盖。Windows 端只需要新增两个文件并在 `platform.rs` 里
接上分发，不要改动 `kvm` 下的其它模块：

| 新增文件 | 实现 | 已有的 macOS 参考 |
|---|---|---|
| `src/kvm/capture/windows.rs` | `Capture` | `capture/macos.rs` |
| `src/kvm/inject/windows.rs` | `Inject` | `inject/macos.rs` |

接入点：`capture/platform.rs` 与 `inject/platform.rs` 里的 `#[cfg]` 分支，
以及 `inject/platform.rs::screen_size()`。

必须满足的约束（前四条踩了就是线上故障）：

1. **捕获回调里只做「读字段 → 打包 → 入队」**，不做序列化、I/O、加锁。
   队列是 `kvm::ring` 的无锁 SPSC，`Producer::push` 满了返回 `false` 而不阻塞——
   丢事件可以接受（关键帧会补回状态），在低级钩子里阻塞不可接受。
2. **低级钩子只做拦截**：`suppress` 为真且不是自己注入的事件就立刻
   `return LRESULT(1)`，其余一律 `CallNextHookEx`。靠 `LLMHF_INJECTED` /
   `LLKHF_INJECTED` 识别自己注入的事件——Windows 由系统提供这个标志，
   不需要 macOS 那套 `INJECTED_MARKER`。
3. **`stop()` 必须在任何路径下恢复本机输入**，包括 panic 展开与进程异常退出。
   macOS 后端用 `Drop` + 停止标志实现，Windows 同理；另外记得成对释放
   `ClipCursor` 与 `timeBeginPeriod`。
   > macOS 实现踩过一次：用 `CFRunLoopStop` 停线程存在竞态，若在线程进入
   > run loop 之前调用就是空操作，`join()` 直接挂死。改成「带超时轮询 +
   > 停止标志」才根除。Windows 的消息循环退出同样要避免这类竞态。
4. **键盘走扫描码而非虚拟键**：捕获侧用 Raw Input 的 make code + `E0` 位查
   `keymap::hid_from_win`，注入侧用 `keymap::win_from_hid` 得到
   `WinScancode { code, extended }` 再 `SendInput(KEYEVENTF_SCANCODE)`。
   键位表已有往返测试，不要另起一套映射。
5. **滚轮以 120 为一格**，与 `WHEEL_DELTA` 一致，直接透传即可。
6. **鼠标按钮编号**：1 左、2 右、3 中、4/5 侧键。

验证手段（macOS 已用同一套跑通）：

```powershell
clip-it kvm probe      # 后端可用性与权限
clip-it kvm selftest   # 捕获外来事件 + 过滤自注入事件（防回环）
clip-it kvm watch      # 实时打印捕获事件，人工核对左右修饰键
clip-it kvm bench      # 传输往返延迟（不含捕获注入开销）
```

已知平台限制，需在设置页明示而非静默失败：UIPI 使得非提升进程无法向提升窗口
注入，因此 UAC 弹窗与以管理员运行的应用不受控。Synergy 同样受限。

---

## 7. 线协议（数据面）

### 7.1 包结构

单包 ≤ 200 字节，永不分片。所有整数小端。

```
偏移 长度 字段
 0    4   magic  "CKVM"
 4    1   wire_version = 1
 5    1   flags        bit0=keyframe bit1=prewarm bit2=focus_release
                       bit3=encrypted bit4=heartbeat
 6    2   session_id   （握手协商，防串扰）
 8    4   seq          （单调递增，回绕用 wrapping 比较）
12    4   send_micros  （发送端单调时钟低 32 位，微秒）
16    4   cum_x        （会话内累计 X 位移，i32）
20    4   cum_y        （会话内累计 Y 位移，i32）
24    1   event_count      本包新事件数
25    1   redundant_count  捎带的历史事件数
26    2   reserved
28   8*N  事件数组（N = event_count + redundant_count）
 ..  32   若 keyframe：256 bit 按键按下位图（HID Usage 0x00–0xFF）
 ..   8   MAC = BLAKE3_keyed(k_mac, 以上全部字节)[0..8]
```

事件（8 字节）：

```
0  1  kind   1=Button 2=Wheel 3=Key 4=Modifier
1  2  code   HID Usage ID（键盘页 0x07）/ 按钮编号
3  1  state  bit0=down bit1=repeat
4  4  aux    滚轮：i16 dx, i16 dy（高分辨率，120 = 一格）
         按键：事件序号（用于去重）
```

**鼠标移动不占事件槽**——它由 header 里的 `cum_x/cum_y` 承载（§7.3）。

### 7.2 速率与带宽

- 鼠标 1000 Hz：1000 包/s × ~72 B = **576 kbit/s**。
- 键盘打字峰值 < 20 事件/s，合并进鼠标包，几乎零增量。
- 空闲：5 Hz 心跳（200 ms），保持路径热、NAT/ARP 表新鲜、并做时钟估计。

### 7.3 自愈语义（取代重传）

这是「不用 TCP 也不丢状态」的核心：

1. **鼠标位移：累计计数器**。发送端维护会话内累计位移 `cum_x/cum_y`；接收端注入
   `delta = cum_recv − cum_applied`。丢 3 个包也只是把 3 次位移合并成一次注入，
   光标最终位置**完全正确**，误差自动归零，无需任何重传。
2. **按键/按钮：冗余捎带**。每个包额外携带最近 `redundant_count`（默认 2）个历史
   事件；接收端按事件序号去重。要连丢 3 个连续包才会漏一个按键事件，而这在 1 kHz
   下意味着 3 ms 内的连续丢失——此时冗余仍未耗尽的概率极高。
3. **关键帧兜底**。每 100 ms、以及任何按键状态变化后的连续 3 个包，携带 256 bit
   完整按键位图。接收端用位图与本地状态做差分补齐。**结构上不可能出现卡键**。
4. **乱序**：`seq` 落后于已处理的最大值即丢弃（除去重表内的冗余事件）。

### 7.4 时钟与单向延迟

心跳包携带 `send_micros`，对端回一个 `KvmStats`（TCP 控制面）带上收到时的本地
时刻。用最小 RTT 样本估计时钟偏移（类似 NTP 的最小滤波），据此把每个输入包的
单向延迟算出来，滚动记录 P50/P99/P99.9，托盘设置页直接展示。**产品自带的延迟
可观测性是这个功能的差异化卖点之一**。

---

## 8. 会话与跨屏状态机

### 8.1 屏幕拓扑

```rust
pub struct Layout {
    screens: Vec<Screen>,        // {device_id, w, h, scale}
    links: Vec<Link>,            // {from: (device, Edge), to: (device, Edge), offset}
}
```

设置页复用现有的「设备气泡」可视化（`settings_ui.rs`），把气泡拖成上下左右相邻
即建立链接。布局通过 TCP 控制面广播给所有成员，冲突时以「最后修改时间戳最大者」
为准。

> **v0.6.0 现状修正**：设置页已重写为 80×24 的 ASCII 终端网格
> （`settings_page.html`，`W=80,H=24`），设备节点由 `layoutNodes()` 按设备 ID 哈希
> 径向自动摆放，点击节点即 connect/disconnect——**没有可拖拽的气泡了**。
> 因此屏幕拓扑编辑器改为独立的 `SIGNAL MAP` 同级面板 `SCREEN MAP`：
>
> ```
> ─┤ SCREEN MAP ├──────────────────────────────
>      ┌─────────┐   ┌─────────┐
>      │ 01 MBP  │◄─►│ 02 WIN  │     [←/→] 移动选中屏
>      │ 2560x16 │   │ 3840x21 │     [空格] 选中/放下
>      └─────────┘   └─────────┘     [D] 断开链接
> ```
>
> 用方向键把选中的屏幕矩形推到相邻位置来建立链接，与终端 UI 的键盘驱动风格一致，
> 也避免在字符网格里做像素级拖拽。布局仍通过 TCP 控制面广播，冲突时以「最后修改
> 时间戳最大者」为准。

### 8.2 状态机

```
        ┌──────── Local ────────┐
        │  捕获=读, 拦截=关      │
        └───┬───────────────▲───┘
   边缘命中 │               │ 对端边缘回推 / 热键 / 看门狗
            ▼               │
        ┌── Switching ──┐   │   （≤ 1 帧，仅做：拦截开启、
        └───┬───────────┘   │     光标钉住、release_all 本机、
            ▼               │     发 FocusEnter）
        ┌──────── Remote ───┴───┐
        │  捕获=读, 拦截=开      │
        └───────────────────────┘
```

切换时的强制动作（防「卡键」）：

- 离开一台机器前，本机 `release_all()`：抬起所有按下的键与鼠标按钮。
- 进入对端时先发 keyframe 包，把当前修饰键状态完整同步过去。
- 剪贴板在 `FocusEnter` 时触发一次现有的剪贴板同步（不阻塞输入路径）。

### 8.3 边缘检测与预热

**先决条件：对端可达才存在这条边。**

只看几何位置就交出焦点是错的。对端没运行时，把光标推到边缘——够右侧滚动条、
甩向屏幕角落这类每天都在做的动作——就会交出焦点，本机输入被抑制着发进虚空，
用户只能靠夺回热键救回来。那条热键是**容错兜底，不该出现在日常路径上**。

因此两端无论焦点在哪都持续互发 200 ms 空闲保活；超过 1 s 收不到就认为对端不可
达，此时边缘像普通屏幕边缘一样挡住光标，不做任何抑制。保活同时保持链路热、
NAT/ARP 表新鲜（§7.2）。

保活与真实输入必须**分开计时**：保活只回答「对端在不在」，把它当成输入的话，
一台没人操作的机器会仅仅因为收到保活就自认被控。

- **迟滞**：光标须在边缘 0 px 停留并继续朝外推 `threshold`（默认 24 px 的累计
  位移）才触发切换，避免误触；可在设置里调。
- **预热包（prewarm）**：光标进入距离链接边缘 120 px 且速度朝向该边缘时，向对端
  发一个 `flags.prewarm` 包。对端收到后：把注入线程从空闲唤醒、预热 `SendInput`
  路径、必要时唤醒显示器。这样真正切换的那一刻不会付「冷路径」成本——这是切换
  瞬间的体感延迟最容易被感知的地方。
- **快速返回热键**：默认 `Ctrl+Ctrl`（左右 Ctrl 200 ms 内连按两次），可配置。
  任何情况下都能把焦点抢回本机。

### 8.4 焦点交接

焦点在任意时刻只属于一台机器。交接靠一个专门的线上事件
（`EventKind::Focus`）完成，它复用 8 字节事件槽：

- `code`：沿边位置的**比例**（0..=65535 映射到 0.0..=1.0）
- `state` bit4-5：光标进入**对端**的哪条边

用比例而非绝对像素，是因为两端分辨率往往不同——1920×1080 的中点交给
1280×720 时应当落在它自己的中点，而不是越界或偏到角落。

交接是双向对称的：

```
A 光标顶出右边缘 ──Focus{edge=Left, f=0.25}──► B 光标从左边 1/4 高处滑入
B 光标顶出左边缘 ──Focus{edge=Right, f=0.6}──► A 光标从右边 3/5 高处滑回
```

被控端必须自己跟踪注入的光标位置，否则光标顶到边也无法交还，用户就只能靠
夺回热键回去。

**交还之后必须停止接受输入**，直到对端再次发来交接事件。链路上还可能有在途的
包，继续注入会让两台机器的光标互相打架。

### 8.5 看门狗（故障安全）

- 接收端 500 ms 未收到任何包（含心跳）→ `release_all()` + 交还本机焦点。
- 发送端 1 s 未收到对端回应 → 退回 `Local` 并解除抑制。被控端因此必须在
  `tick()` 里回心跳，否则控制端永远看不到「对端还活着」的证据，会在正常使用中
  误把焦点收回去。计时起点是**接管那一刻**，不是会话开始。
- 进程崩溃：Windows LL 钩子随进程退出自动卸载，macOS EventTap 随进程销毁；
  额外用 `ClipCursor(NULL)` 的 RAII guard + panic hook 兜底。
  **任何路径都不允许让用户的键鼠被永久锁死。**

---

## 9. 配对与安全

### 9.1 威胁模型的变化

文件传输的最坏情况是「收到不想要的文件」；输入注入的最坏情况是
**局域网内任何人可以在你的机器上敲任意命令**。二者不是一个量级，因此 KVM 通道
必须认证，且不能沿用「明文 + 事后确认」的模型。

### 9.2 配对

1. 双方在设置页发起配对，发起端显示 6 位数字码（10 分钟有效）。
2. 控制面（TCP 42490）用现有的 `ed25519-dalek` 身份做签名握手，X25519 ECDH 协商
   共享密钥；配对码作为 HKDF 的 salt 参与派生，防中间人。
3. 派生 `k_mac`（32 B）与 `k_enc`（32 B），存入 `kvm-peers.json`，与
   `trusted-devices.json` 同级但独立——**信任发文件 ≠ 信任控制我的键盘**。

### 9.3 每包保护

- **MAC（必选）**：`BLAKE3::keyed_hash(k_mac, packet)` 取前 8 字节。BLAKE3 对
  ~70 B 输入约 100 ns 量级，在 1 kHz 下是 0.01% CPU，对延迟预算无影响。
- **加密（键盘事件必选）**：ChaCha20 流密码，nonce = `session_id || seq`。
  理由：转发内容里包含密码、私钥口令、聊天内容，明文广播不可接受。
  代价同样是纳秒量级，与文件吞吐的取舍完全不同。
- **抗重放**：64 位滑动窗口 + `session_id`；重启换 `session_id`。

### 9.4 与 AGENT.md 现有立场的冲突（需要产品确认）

`AGENT.md:51-59` 写明「传输加密不在路线图内」。该结论是针对**文件负载吞吐**
成立的（加密会成为 10/25 GbE 的瓶颈）。KVM 输入通道是 576 kbit/s 的小包流，
加密成本可忽略，而不加密的后果是键盘输入明文可嗅探。

**建议**：把该条修订为「文件负载不加密；输入通道强制认证与加密」。
实现前请确认这一取舍。

---

## 10. 网络调优

| 项 | 设置 | 目的 |
|---|---|---|
| DSCP | `IP_TOS = 0xB8`（EF/46） | Wi‑Fi 映射到 WMM AC_VO 语音队列 |
| 缓冲 | `SO_SNDBUF/SO_RCVBUF = 256 KiB` | 突发不丢，但不制造排队 |
| 分片 | 包 ≤ 200 B，`IP_DONTFRAG` | 永不分片 |
| 接收 | 阻塞 `recv_from` 专用线程；可选 `recvmmsg` 批收 | 避免 epoll 唤醒开销 |
| 地址 | 会话建立后 `connect()` UDP 套接字 | 省掉每次 `sendto` 的路由查找 |
| Windows | `WSAIoctl SIO_UDP_CONNRESET` 关闭 ICMP 复位 | 防止对端重启导致收发线程报错退出 |

设置页给出诊断项：网卡是否开启省电、是否在 2.4 GHz、是否走了无线中继——这三项
对 Wi‑Fi 尾部延迟的影响远大于软件本身，产品要主动告诉用户。

---

## 11. 键位映射

线上统一使用 **USB HID Usage ID（Keyboard/Keypad Page 0x07）**作为规范表示。

| 平台 | 捕获侧 | 注入侧 |
|---|---|---|
| Windows | Raw Input `MakeCode` + `E0/E1` → HID Usage | HID Usage → Set 1 扫描码 → `SendInput(KEYEVENTF_SCANCODE)` |
| macOS | `kCGKeyboardEventKeycode`（ANSI 虚拟键）→ HID Usage | HID Usage → 虚拟键 → `CGEventCreateKeyboardEvent` |

- 两张静态表放在 `keymap.rs`，带完整单元测试（往返映射必须是恒等的）。
- **修饰键跨平台策略**（设置项，默认开启「智能映射」）：
  macOS → Windows 时 `Cmd → Ctrl`、`Option → Alt`；反向亦然。
  提供「原样透传」选项给习惯了物理位置的用户。
- 布局无关：因为传的是物理键位，目标机用自己的输入法/布局解释，中文输入法在
  目标机上正常工作（这点比传字符的方案更正确）。

---

## 12. 代码改动清单

| 文件 | 改动 |
|---|---|
| `src/protocol.rs` | 新增 `KVM_INPUT_PORT = 42_492`；`Announcement` 增加 `#[serde(default)] capabilities`、`kvm_port`；`Request` 新增 `KvmHello/KvmLayout/KvmSessionKey/KvmStats`。**不改 `DISCOVERY_MAGIC` 与 `PROTOCOL_VERSION`** |
| `src/config.rs` | `Settings` 新增 `kvm_enabled`、`kvm_role`、`kvm_switch_threshold`、`kvm_modifier_mapping`、`kvm_hotkey`；新增 `KvmPeers` 存储（`kvm-peers.json`，含配对密钥） |
| `src/kvm/**` | 全新模块（§5） |
| `src/main.rs` | 新增 `clip-it kvm {status,pair,layout,bench}` 子命令；`serve` 在 `kvm_enabled` 时拉起 KVM 线程 |
| `src/settings_ui.rs` / `settings_page.html` | 新增 `SCREEN MAP` 面板（见 §8.1）；`/api/devices` 快照增加 KVM 延迟与丢包字段 |
| `src/tray.rs` | 菜单增加「KVM：本机 / 已接管 <设备>」状态与「立即收回控制」 |
| `Cargo.toml` | Windows 增补 `windows` feature：`Win32_UI_Input_KeyboardAndMouse`、`Win32_UI_WindowsAndMessaging`、`Win32_Media`；macOS 新增 `core-graphics`、`core-foundation`；新增 `chacha20`、`x25519-dalek`、`hkdf` |
| `docs/kvm-benchmarks.md` | 新增，记录 A/B 实测结果 |
| `AGENT.md` | 更新「当前阶段」；补 KVM 热路径规则与加密立场修订（§9.4） |

---

## 13. 如何证明「比 Synergy 3 更低」

只有可复现的测量能支撑这个主张。三种方法，推荐 B。

**方法 A — 传输回环（最容易做，覆盖面最窄）**
`clip-it kvm bench` 发出带时间戳的输入包，对端在**注入前**立刻回环时间戳。
测得的是「网络 + 编解码 + 队列」的往返，不含捕获与注入的 OS 成本。
用途：回归测试与 CI 门禁，不能用于对外宣称。

**方法 B — 外部 HID 注入 + 双端时间戳（推荐）**
用一个 USB HID 微控制器（RP2040/Pico 即可）作为事件源：它在发出 HID 报文的
同一时刻通过 GPIO 拉高一根线接到测量机的串口/逻辑分析仪，得到 T0。
目标机的注入侧在 `SendInput`/`CGEventPost` 返回时记录 T1（同一逻辑分析仪采
另一根 GPIO，由一个极小的观测程序驱动）。**两个时间戳落在同一个采集设备上，
不存在跨机时钟同步问题**。
`延迟 = T1 − T0`，覆盖捕获 + 传输 + 注入全链路，且对 Synergy 与 ClipIt 完全同构。
每组采 ≥ 100000 个事件，报告 P50/P99/P99.9/最大值 + 丢事件数。

**方法 C — 端到端光学（最贴近体感，成本最高）**
240/1000 fps 高速摄像同时拍两块屏，或用光电二极管贴在屏幕上测亮度跃变。
包含显示链路延迟。作为发布前的一次性验证，不进 CI。

**测试矩阵**：{有线 1GbE, Wi‑Fi 6 同 AP, Wi‑Fi 5 有背景流量} × {Win→Mac, Mac→Win,
Win→Win} × {ClipIt, Synergy 3}，每格重复 3 轮取中位数，关闭 VPN 与云盘同步
（与 `docs/benchmarks.md` 的既有纪律一致）。

**诚实披露**：结果以表格形式写进 `docs/kvm-benchmarks.md`，包含硬件型号、
两个产品的版本号与配置。若某个场景我们不占优，如实记录。

---

## 14. 里程碑

| 阶段 | 内容 | 出口标准 | 状态 |
|---|---|---|---|
| M1 | `wire.rs` + `net.rs`：二进制协议、MAC、自愈语义、`kvm bench`（方法 A） | 单机回环 P99 < 0.3 ms；协议单元测试覆盖丢包/乱序/重放 | **已完成**，见下 |
| M2 | Windows 捕获 + 注入；单向 Win→Win 可用 | 能在两台 Windows 间跨屏打字与画图，无卡键 | 后端已实现（Raw Input + 低级钩子 / `SendInput` 扫描码），单机 `probe`/`selftest` 通过；**双机跨屏尚未验证** |
| M3 | macOS 捕获 + 注入；Win↔Mac 双向 | 修饰键映射正确；Secure Input 有明确降级行为 | 后端已实现（`CGEventTap` + `CGEventPost`），待真机授权后验证 |
| M4 | 状态机、拓扑设置页、预热、看门狗、热键、剪贴板联动 | 连续 8 小时日常使用无失控、无卡键 | 状态机、边缘迟滞、预热、看门狗、夺回热键已完成；设置页与剪贴板联动待做 |
| M5 | 配对与加密（§9）、方法 B 基准、文档 | A/B 实测达到 §3 验收门槛 | 未开始 |

### M1 实测（2026-07-30）

开发机回环，20000 包，`cargo run --release -- kvm bench --packets 20000`：

```
样本 19000 · 丢包 0 · P50 0.024 ms · P99 0.052 ms · P99.9 0.071 ms · 最大 0.109 ms
```

P99 为门槛值的 1/6，说明编解码、MAC 与套接字路径都没有成为软件瓶颈。

**这个数字不能对外用作延迟结论**：它只覆盖传输往返，不含输入捕获与注入的操作
系统开销，也不含真实网卡与链路。对外数字必须用 §13 的方法 B 测得。

已交付的代码：

| 文件 | 内容 |
|---|---|
| `src/kvm/wire.rs` | 二进制编解码、BLAKE3 keyed MAC（定时比较）、`Receiver` 自愈状态机 |
| `src/kvm/net.rs` | UDP 套接字调优（DSCP EF、缓冲）、`Sender` 组包与冗余/关键帧调度 |
| `src/kvm/bench.rs` | 方法 A 往返基准与回显端，最近秩分位数 |
| `src/kvm/keymap.rs` | HID Usage ↔ macOS 虚拟键码 ↔ Windows Set 1 扫描码，修饰键跨平台策略 |
| `src/kvm/layout.rs` | 屏幕拓扑、边缘迟滞判定、预热触发、落点计算 |
| `src/kvm/ring.rs` | 无锁 SPSC 环形队列（零 `unsafe`，事件打包进 `AtomicU64`） |
| `src/kvm/capture/` | 捕获接口与事件打包；macOS `CGEventTap` 后端 |
| `src/kvm/inject/` | 注入接口、持键追踪与 `release_all`；macOS `CGEventPost` 后端 |
| `src/kvm/session.rs` | 会话状态机：焦点切换与交接、持键交接、看门狗、夺回热键 |
| `src/kvm/run.rs` | 单线程无锁运行循环，把上述部件接成可运行的会话 |
| `src/kvm/selftest.rs` | 真机自检与输入监听诊断 |
| `src/protocol.rs` | `KVM_INPUT_PORT = 42_492` |
| `src/main.rs` | `clip-it kvm start` / `bench` / `listen` / `probe` / `selftest` / `watch` |

99 个单元测试覆盖协议、自愈、键位、拓扑、队列、注入与状态机。其中状态机部分
专门覆盖了几条最容易出事的路径：跨屏时本机补抬起（不补必卡键）、持键状态随
关键帧交接到对端、预热不改变焦点、双击 Ctrl 夺回焦点而慢速双击不误触发、
看门狗超时释放全部按键、**重放包不刷新看门狗计时**、伪造包只报错不注入、
焦点按沿边比例交接、被控端顶到边自动交还、**交还后在途包被丢弃**。

> 键位表的往返测试当场抓到一个真实缺陷：Windows Set 1 里 NumLock 与 Pause 都是
> `0x45`。根因是 Pause（`E1 1D 45 E1 9D C5`）与 PrintScreen（`E0 2A E0 37`）
> 在 Set 1 中是多字节序列，无法用单个 make code 表示，且二者在 macOS 上都没有
> 对应键。已移除这三个键并在表中说明理由，换入两端都有干净对应的 F13–F20。

### macOS 后端的验证状态

`clip-it kvm probe` 与 `clip-it kvm selftest` 在开发机（已授予辅助功能与输入
监控）上的实际输出：

```
ClipIt KVM 自检
  注入后端：可用
  捕获后端：可用（辅助功能与输入监控已授权）

  捕获外来事件：通过
  过滤自注入事件：通过
```

**已在真机验证**：

1. `CGEventTap` 能创建并实际收到外来事件。
2. 注入后端能真正投递事件（`CGEventSource`、光标位置、显示器边界均正常）。
3. **自注入事件被正确过滤**——`EVENT_SOURCE_USER_DATA` 标记生效，不会形成
   A→B→A 的注入回环风暴。

**仍需人工确认**（`clip-it kvm watch` 可以直接看到捕获结果）：

1. 物理左右修饰键是否被区分成不同的 HID Usage。它们走 `FlagsChanged` 路径，
   依赖 IOLLEvent.h 的设备相关标志位，无法用合成事件覆盖。
2. `TapDisabledByTimeout` 后的自动恢复（难以主动触发）。
3. 高分辨率滚轮的 120 ↔ line 单位换算手感。

> **实际运行找出的一个死锁**：`stop()` 原先用 `CFRunLoopStop` 停止捕获线程，
> 但若它在捕获线程真正进入 run loop **之前**调用，`CFRunLoopStop` 对未运行的
> run loop 是空操作，线程随后进入 run loop 并永久阻塞，`join()` 挂死。
> 已改为「带超时的 `CFRunLoopRunInMode` 轮询 + 停止标志」，竞态从结构上消除，
> 顺带去掉了一处 `unsafe impl Send`，并让轮询循环可以承担 tap 被系统禁用后的
> 重新启用。这个缺陷编译器和单元测试都发现不了，只有真跑才会暴露。

### Windows 后端的验证状态（2026-08-03）

已交付 `capture/windows.rs`（Raw Input 读 + 低级钩子拦）与 `inject/windows.rs`
（`SendInput` 扫描码），另补齐三项本平台专属的调优与探测：

| 文件 | 内容 | 设计出处 |
|---|---|---|
| `src/kvm/capture/windows.rs` | Raw Input（`WM_INPUT`，`RIDEV_INPUTSINK`）读事件；`WH_KEYBOARD_LL` / `WH_MOUSE_LL` 只做拦截 | §6.1 |
| `src/kvm/inject/windows.rs` | `SendInput`：`KEYEVENTF_SCANCODE` 键盘、相对模式鼠标、120 一格滚轮 | §6.1 |
| `src/kvm/winsys.rs` | 关闭进程执行速度节流；读取令牌提升状态以明示 UIPI 限制 | §6.1、§15 |
| `src/kvm/net.rs` | `SIO_UDP_CONNRESET`：关掉 UDP 的 ICMP 复位语义 | §10 |

开发机（未提升）实际输出：

```
ClipIt KVM 自检
  注入后端：可用
  捕获后端：可用（Raw Input 与低级钩子均已就绪）
  权限：未提升 — UIPI 会挡住对以管理员身份运行的窗口（含 UAC 弹窗）的输入注入。

  捕获外来事件：通过
  过滤自注入事件：通过
```

**已在真机验证**：

1. 仅消息窗口（`HWND_MESSAGE`）配合 `RIDEV_INPUTSINK` 确实收得到 `WM_INPUT`。
   这一条此前只是推断，是整个后端最大的未知数。
2. **自注入事件被正确过滤**。注入侧写进 `SendInput` 的 `dwExtraInfo` 会原样出现在
   Raw Input 的 `ulExtraInformation` 里，A→B→A 的注入回环风暴不会发生。

> 设计文稿 §6.4 原先写「Windows 由系统提供 `LLMHF_INJECTED`，不需要 macOS 那套
> `INJECTED_MARKER`」。这对**钩子**成立，对**捕获**不成立——Raw Input 刻意不参与
> 低级钩子链，因此拿不到那个标志。捕获路径必须自带标记，否则会形成回环风暴。

**仍需验证**：

1. **双机跨屏**（M2 的真正出口标准）：需要第二台 Windows。
2. 物理左右修饰键是否被区分。Windows 靠 `E0` 位区分，与 macOS 的设备相关标志位
   不同，原理上可由合成事件覆盖，但尚未接进 `selftest`；`clip-it kvm watch`
   可人工核对。
3. 高分辨率滚轮手感，以及 `ClipCursor` 在多显示器下的表现。

#### 定时器粒度是 Windows 上尾部延迟的主因（2026-08-03 实测）

同一台开发机、同一个 release 二进制、20000 包回环，唯一变量是有没有把系统定时器
精度提到 1 ms（`winsys::TimerResolution`）：

| 定时器粒度 | P50 | P99 | P99.9 | 最大 |
|---|---:|---:|---:|---:|
| 默认 15.6 ms | 0.058 ms | 0.229 ms | 4.277 ms | 16.471 ms |
| 提到 1 ms | 0.054 ms | 0.196 ms | **0.320 ms** | **2.207 ms** |

（后者取三轮中位数；三轮分别为 P99.9 0.320 / 0.312 / 1.476 ms。）

P50 几乎不动而 P99.9 差 13 倍，说明这**不是**每包的处理成本，而是线程让出 CPU 后
要等一整个时钟节拍才被重新调度。16.4 ms 的最大值正好是一个默认节拍。

两条结论：

1. §6.1 要求的 `timeBeginPeriod(1)` 不是可选优化，它是 Windows 上达成 §3 尾部
   指标的前提。捕获后端在会话期间持有它，基准也必须持有，否则量到的不是会话的
   真实条件。
2. `run.rs` 的 `ACTIVE_POLL = 200 µs` 在 Windows 上**不可能被如实兑现**：套接字读
   超时受同一个定时器粒度约束，提精度后下限也只有 1 ms。空闲时这决定捕获队列里
   的事件最坏要等多久才被发出。若真机测出跨屏输入偏慢，这里是第一个要查的地方
   （可考虑用 `WaitOnAddress` 或事件对象把捕获线程与运行循环直接挂钩，
   而不是靠轮询）。

> 单元测试当场抓到一个真实缺陷：Pause 的扫描码序列 `E1 1D 45` 里，第一段 `1D`
> 与左 Ctrl 相同（靠 `E1` 位可以拦掉），但**第二段 `45` 与 NumLock 完全相同且不带
> `E1` 前缀**。只看扫描码会让一次 Pause 变成对端的一次 NumLock 切换。已改为按
> 虚拟键 `VK_PAUSE` 整颗拦掉。这与 M1 期间键位表暴露的 NumLock/Pause 撞码是同一个
> 根因的两个面。

> **selftest 的「过滤自注入」改为多轮取最小**（2026-08-03）：原实现是注入一次、
> 断言观察窗口内一个位移都不出现。真机上外部输入源——物理鼠标，或 Synergy 控制
> 这台机器时注入的移动——会在窗口内随机产生位移，单次采样必然误报。改成注入
> K 轮、每轮取泄漏数并保留最小值：注入泄漏是确定性的（每轮必现），外部噪声是
> 随机的（很难连续命中所有轮），因此只要有一轮为 0 就证明过滤完好。实测在同一台
> 有外部鼠标活动的机器上，失败率从 10 次里 4 次降到 0。

---

## 15. 风险与待决问题

| 风险 | 影响 | 缓解 |
|---|---|---|
| macOS 权限被拒或 EventTap 被系统禁用 | 功能不可用 | 引导页 + `kCGEventTapDisabledByTimeout` 自动重启 tap + 托盘告警 |
| macOS Secure Input | 密码框内按键无法转发 | 检测到即交还本机焦点并提示；系统限制，Synergy 同样受限 |
| macOS 与 Synergy 3 同时捕获输入 | 本机「鼠标能动但点不了」、按键无响应，看起来像卡死 | 两者都用 `CGEventTap` 挂 HID 位置；任一方处于吞事件状态（Drop）会饿死链上其它 tap。检测到 Synergy 在运行就拒绝启动 KVM 捕获并提示（Windows 不受影响：Raw Input 广播、低级钩子链式传递） |
| Windows UIPI：非提升进程无法控制提升窗口 | UAC 弹窗、部分应用无法操作 | 设置页明示；提供「以管理员启动」选项 |
| Wi‑Fi 上仍有偶发 20 ms+ 尖峰 | 达不到 P99.9 目标 | EF 标记 + 诊断提示；必要时把「仅推荐有线/5GHz」写进产品文案 |
| UDP 被企业网络策略拦截 | 完全不可用 | 检测到 3 s 无握手时，回退到 TCP 42490 传输输入（明确标注为「兼容模式，延迟更高」） |
| 加密立场与 AGENT.md 冲突 | 方向性问题 | §9.4，需产品确认后再实现 |

**待决（需要你拍板）**：

1. §9.4 的加密立场修订是否接受？
2. 首发是否需要 Linux 捕获后端，还是 Windows + macOS 优先？
3. 「兼容模式（TCP 回退）」是否要做——它会稀释「低延迟」的产品叙事，但能救
   受限网络环境下的可用性。
4. 是否接受「达不到 §3 验收门槛就不发布」这条硬约束？

---

## 16. 首次双机实测后的优化方案（2026-08-04）

三条来自真机反馈：键盘不通、Mac→Windows 鼠标发漂、非活动端光标该隐藏。
下面每条都先给归因，再给方案；已经取证排除的假设一并记下，避免重复排查。

### 16.1 键盘不通：先定位，不要盲改

键位表本身是完整的（`keymap.rs`，往返测试覆盖），所以「没做映射」不是原因。
抽查过 A/S/Enter/Space/Esc/Command/Shift 的 macOS 虚拟键码，与 Carbon 头文件
一致。

**已排除**：macOS Secure Input。取证方式 `ioreg -l -w 0 | grep kCGSSessionSecureInputPID`，
当前无该字段，说明没有任何进程持有安全输入。

**剩余候选，按可能性排序**：

1. **「输入监控」权限对当前二进制失效。** TCC 按代码签名（未签名时按 cdhash）
   记账，而我们反复重建过 release 二进制，哈希每次都变。关键在于：
   **`CGEventTap` 能否创建由「辅助功能」裁决，键盘事件是否放行由「输入监控」
   单独裁决**。所以「tap 建起来了、鼠标也通」完全可能与「一个键盘事件都收不到」
   并存——而这正是当前症状。`kvm probe` 只探测 tap 能否创建，`kvm selftest`
   只测鼠标，两者都盖不住这个洞。
2. **Windows 注入侧被拒。** 日志会出现「HID … 无 Windows 对应键」或
   「注入输入事件被系统拒绝」（后者是 UIPI，需管理员身份）。但鼠标能通说明
   注入通道本身没问题，所以可能性低于第 1 条。
3. **键位表 macOS 侧转写错误。** 抽查已过，可能性最低。

**定位步骤**（一步就能二分）：Mac 上跑 `clip-it kvm watch`，按几个键。
有输出 → 捕获正常，问题在对端注入；无输出 → 捕获侧，按候选 1 处理。

**要补的能力**（不论定位结果如何都该做）：

- `kvm selftest` 增加键盘一路。现在只验鼠标，键盘链路完全没有自检。
- `kvm probe` 实际探测「输入监控」是否放行键盘，而不是只看 tap 能否创建；
  同时报告 `IsSecureEventInputEnabled()`（§6.2 设计了但没实现）。
- 捕获侧对「查不到 HID 映射」的按键计数并可诊断，现在是静默丢弃。

### 16.2 鼠标发漂：改为绝对定位（已实现）

**根因**：Windows 侧用 `MOUSEEVENTF_MOVE` 相对注入，系统会在上面叠加「指针速度」
与「提高指针精确度」的加速曲线。源机走 100 px，目标机可能走 150 px，而且是
非线性的——手感就是「漂」。相对量传输还会**累积**偏差：两端对光标在哪的认知
越走越远，跨回来时落点也就不对。

绝对位置在构造上不可能漂，这与 §7.3 用累计计数器消除位移丢失是同一个思路，
只是把「累计量」的定义从「源机走了多远」换成「目标机光标应该在哪」。

**方案**：把「传什么」和「怎么注入」拆开——漂移只由后者引起。

1. 线上仍传**累计像素位移**（`cum_x`/`cum_y`），不做任何屏幕比例换算。
2. 接收端把位移按 **1:1 像素**应用到自己的光标位置上，钳制在自己屏幕内。
3. 落位用**绝对坐标**注入（`SetCursorPos` / warp），而不是把位移交给系统做相对
   注入——后者才会被叠加加速曲线。

> **第一版实现走错了一步，实测才发现。** 我按上面第 1 条的原始设计改成了
> 「归一化绝对位置」，但为了省掉屏幕尺寸交换，用**发送端自己的**尺寸做归一化。
> 结果移动量被乘上了两端分辨率之比：1920 的 Mac 控制高分屏 PC 时快得离谱，
> 反过来慢得拖沓。
>
> 正确的判据是**同一只鼠标插在哪台机器上都该走同样的像素数**，而不是「一次划过
> 整块屏幕」在两端等价。前者按像素 1:1，后者按比例——只有前者符合手感预期，
> 而且不需要交换屏幕尺寸。

**收益**：漂移消失；丢包自愈更简单（绝对位置天然幂等，连差分都不用做）；
被控端的边缘判定变精确；光标隐藏与停靠的落点也随之精确。

**代价**：目标机的指针加速设置不再影响手感——移动比例由两端分辨率之比决定。
Synergy 也是这个行为，用户预期一致。

**实现中发现的两处，都不是设计时想到的**：

1. **不能把位置钳死在屏幕边界上。** 「顶到边缘之后继续朝外推」正是交还焦点所
   依赖的信号；一旦钳死，位置不再变化，这个信号就消失，用户再也回不来。现在
   允许越界 [`EDGE_MARGIN`]（约 120 px 等效），接收端注入时才钳回屏幕内，
   边缘判定用**未钳制**的位移。
2. **收到的位置必须有界。** 位移是两个位置相减，而位置来自网络：损坏或伪造的
   极端值会让减法溢出，debug 下 panic、release 下回绕。现在先收进有界区间再
   做饱和减法。

另外，像素位移换算成归一化单位时**余数要累加而不是丢弃**：1920 宽屏幕上 1 px
约合 34.1 个单位，整数除法每次丢 0.1，约 0.3% 的系统性偏差——那正是我们要
消除的漂移，不能在换算这一步又引进来。

### 16.3 延迟：先排除链路，再谈软件

**实测**：两台 ICMP RTT **4.6 ms**，且不在同一 /24（`10.10.11.11` 与
`10.10.10.168`），说明中间至少一跳路由，很可能还走了无线。

单向 2.3 ms 已经远超 §3 里整个软件路径的预算（编码 + MAC + 系统调用合计
< 0.06 ms）。**在把两台放到同一交换机、同网段之前，测到的延迟基本是链路的，
不是软件的**，据此调软件是白费力气。

顺带一处实现问题（**已修**）：被控端的心跳原先**没有限速**，`tick()` 每 10 ms
触发一次就发一个包（100 包/秒）。空闲保活按 200 ms 限速了，这一路漏了。
现在两路合并走同一个限速判断。

### 16.4 非活动端隐藏光标（已实现）

**现状**：交出焦点的一方，光标仍然停在屏幕上可见。Windows 上虽然被 `ClipCursor`
钉在 1×1 矩形里，但那个 1 px 的箭头还在。

**平台手段差异很大，安全性也不同**：

| 平台 | 手段 | 评价 |
|---|---|---|
| macOS | `CGDisplayHideCursor` / `CGDisplayShowCursor` | 引用计数，进程退出由系统自动恢复。**安全，采用** |
| Windows | `ShowCursor(FALSE)` | 只作用于本线程消息队列，对其它进程无效。**无用** |
| Windows | `SetSystemCursor` 换成透明光标 | 全局生效，但**进程崩溃会让整机光标一直空白**，只能靠重登或手动恢复。**风险不可接受，不采用** |
| Windows | 把光标停到屏幕角落 + 1×1 钳制 | 残留一个角落里的 1 px 箭头。**安全，采用** |

**方案**：与抑制状态同生共死——`focus == Remote` 时隐藏（macOS 真隐藏、
Windows 停到角落），回到 `Local` 时恢复。

**安全底线不变**：任何退出路径（正常停止、panic 展开、进程被杀）都必须恢复光标，
和现有的「绝不让用户键鼠被永久锁死」同等对待。Windows 那条之所以不用
`SetSystemCursor`，正是因为它做不到这一点。

实现要点：macOS 的 `CGDisplayHideCursor` 是**引用计数**的，多隐藏一次就要多显示
一次才能恢复，因此自己记账、已是目标状态就跳过，并在 `Drop` 里兜底恢复。
Windows 侧由捕获线程统一管理光标（停到角落 + 钳制 + 解除时放回原位），注入侧
刻意什么都不做——两处都去动光标会互相打架。

### 16.5 建议实施顺序

1. **键盘定位**（§16.1）——功能完全不可用，优先级最高，且一条命令就能二分。
2. **自检补键盘一路 + 权限实际探测**——不补的话同类问题还会再来一次。
3. **绝对定位**（§16.2）——修漂移，顺带让落点与边缘判定都变精确。
4. **光标隐藏**（§16.4）——体验项，改动小。
5. **心跳限速**（§16.3）——顺手修。

延迟本身暂不优化：链路占了绝大部分，先换同网段有线再测。
