//! ClipIt KVM：跨屏鼠标键盘共享。
//!
//! 设计文稿见 `docs/kvm-design.md`。当前进度为 M1：线协议与自愈状态机。
//!
//! 热路径硬规则（`docs/kvm-design.md` §5）：
//!
//! 1. 捕获、注入、收发都用专用 `std::thread`，不使用 tokio。
//! 2. 热路径禁止堆分配、`serde_json`、锁与日志 I/O。
//! 3. 每个输入事件最多触发一次 `sendto`。

// M1 只落地协议层，其正确性完全由单元测试覆盖；捕获、注入与 UDP 会话在 M2
// 接入后才会出现调用方。接入时删掉这一行。
#![allow(dead_code)]

pub mod bench;
pub mod capture;
pub mod inject;
pub mod keymap;
pub mod layout;
pub mod net;
pub mod ring;
pub mod run;
pub mod selftest;
pub mod session;
#[cfg(target_os = "windows")]
pub mod winsys;
pub mod wire;
