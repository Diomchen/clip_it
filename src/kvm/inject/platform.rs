//! 按平台选择注入后端。

use anyhow::Result;

#[cfg(target_os = "macos")]
pub use super::macos::MacInject;

use super::Inject;

/// 创建本平台的注入后端。
#[cfg(target_os = "macos")]
pub fn new_inject() -> Result<Box<dyn Inject>> {
    Ok(Box::new(MacInject::new()?))
}

/// 主显示器的像素尺寸，用于构建屏幕拓扑。
#[cfg(target_os = "macos")]
pub fn screen_size() -> Result<(i32, i32)> {
    let bounds = core_graphics::display::CGDisplay::main().bounds();
    Ok((bounds.size.width as i32, bounds.size.height as i32))
}

/// Windows 后端在 M2 落地。
#[cfg(not(target_os = "macos"))]
pub fn new_inject() -> Result<Box<dyn Inject>> {
    anyhow::bail!("当前平台的 KVM 输入注入尚未实现")
}

#[cfg(not(target_os = "macos"))]
pub fn screen_size() -> Result<(i32, i32)> {
    anyhow::bail!("当前平台尚未实现屏幕尺寸查询")
}
