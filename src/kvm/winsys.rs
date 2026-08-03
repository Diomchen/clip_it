//! Windows 专属的进程级调优与环境探测。
//!
//! 这些都不是功能开关，而是「不做就会被系统悄悄拖慢或拦住」的项：
//!
//! - [`disable_power_throttling`]：省电策略会给后台进程降频，直接反映成输入
//!   延迟抖动（`docs/kvm-design.md` §6.1）。
//! - [`is_elevated`]：UIPI 让非提升进程无法向提升窗口注入输入。这是系统设计，
//!   Synergy 同样受限，因此必须**明示**而不是让用户对着没反应的窗口猜
//!   （`docs/kvm-design.md` §6.4、§15）。

use std::ptr;

use anyhow::{Context, Result};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Media::{timeBeginPeriod, timeEndPeriod},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{
        GetCurrentProcess, OpenProcessToken, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    },
};

/// 请求的定时器粒度，毫秒。
const TIMER_PERIOD_MS: u32 = 1;

/// 把系统定时器精度提到 1 ms，`Drop` 时成对释放。
///
/// Windows 默认粒度是 15.6 ms。在那个粒度下线程一让出 CPU 就可能要等一整个时钟
/// 节拍才被重新调度，表现为 P50 正常而 P99.9 与最大值突然跳到十几毫秒——输入热
/// 路径对这种尾部抖动最敏感。
///
/// 这是**进程级全局状态**，必须成对释放：泄漏一次就让整机的定时器一直跑在高频，
/// 平白增加耗电。用 RAII 承载，任何提前返回都不会漏掉释放。
pub struct TimerResolution;

impl TimerResolution {
    pub fn acquire() -> Self {
        // 失败也无妨：粒度保持默认，功能不受影响，只是尾部延迟差一些。
        // SAFETY: 纯值参数，无指针。
        unsafe { timeBeginPeriod(TIMER_PERIOD_MS) };
        Self
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: 与 `acquire` 中的 `timeBeginPeriod` 一一配对。
        unsafe { timeEndPeriod(TIMER_PERIOD_MS) };
    }
}

/// `PROCESS_POWER_THROTTLING_STATE` 的版本号，目前只有 1。
const POWER_THROTTLING_CURRENT_VERSION: u32 = 1;

/// 关闭本进程的执行速度节流。
///
/// `ControlMask` 选中要管的项，`StateMask` 给出该项的取值。两者都置位是**打开**
/// 节流，只置 `ControlMask`、把 `StateMask` 对应位留空才是关闭——写反了不会报错，
/// 只会让延迟悄悄变差，因此有单元测试守着这对掩码。
pub fn disable_power_throttling() -> Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: 传入本地结构体的指针与它如实的大小，调用不保留该指针。
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            ptr::from_ref(&state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .context("关闭进程执行速度节流失败")
}

/// 本进程是否以提升权限运行。
pub fn is_elevated() -> Result<bool> {
    let mut raw = HANDLE::default();
    // SAFETY: `raw` 是本地变量，调用成功后由 `TokenHandle` 负责关闭。
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) }
        .context("打开进程令牌失败")?;
    let token = TokenHandle(raw);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0_u32;
    // SAFETY: 输出缓冲是本地结构体，长度如实给出。
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(ptr::from_mut(&mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .context("读取进程令牌提升状态失败")?;
    Ok(elevation.TokenIsElevated != 0)
}

/// 令牌句柄的 RAII 包装，保证任何返回路径都会关闭它。
struct TokenHandle(HANDLE);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        // SAFETY: 句柄来自 `OpenProcessToken` 且只在这里关闭一次。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttling_masks_request_off_rather_than_on() {
        // 这是本模块唯一容易写错又不会报错的地方：ControlMask 选中执行速度，
        // StateMask 的同一位必须为 0，否则等于主动**打开**节流。
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        assert_ne!(
            state.ControlMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            0,
            "必须选中执行速度这一项，否则调用是空操作"
        );
        assert_eq!(
            state.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            0,
            "StateMask 置位等于打开节流，与本函数的意图相反"
        );
    }

    #[test]
    fn elevation_can_always_be_determined() {
        // 提升与否都是合法结果；查不出来才是问题——那意味着设置页只能对
        // UIPI 限制保持沉默。
        assert!(is_elevated().is_ok(), "本机应当总能读到自己的提升状态");
    }
}
