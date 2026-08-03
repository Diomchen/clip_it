//! 按平台选择捕获后端。
//!
//! 每个平台的实现细节都在自己的文件里；这里只负责分发和「不支持的平台」的
//! 明确报错，不做任何静默降级——输入捕获失败必须让用户看见。

use std::sync::{Arc, atomic::AtomicBool};

use anyhow::Result;

#[cfg(target_os = "macos")]
pub use super::macos::MacCapture;
#[cfg(target_os = "windows")]
pub use super::windows::WinCapture;

use super::Capture;

/// 创建本平台的捕获后端，与调用方共享同一个抑制标志。
#[cfg(target_os = "macos")]
pub fn new_capture(suppress: Arc<AtomicBool>) -> Result<Box<dyn Capture>> {
    Ok(Box::new(MacCapture::with_suppress_flag(suppress)))
}

#[cfg(target_os = "windows")]
pub fn new_capture(suppress: Arc<AtomicBool>) -> Result<Box<dyn Capture>> {
    Ok(Box::new(WinCapture::with_suppress_flag(suppress)))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn new_capture(suppress: Arc<AtomicBool>) -> Result<Box<dyn Capture>> {
    let _ = suppress;
    anyhow::bail!("当前平台的 KVM 输入捕获尚未实现")
}
