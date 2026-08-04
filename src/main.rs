mod clipboard;
mod config;
mod confirmation;
mod discovery;
mod integration;
mod kvm;
mod phone;
mod picker;
mod protocol;
mod settings_ui;
mod transfer;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod tray;
mod update;
#[cfg(target_os = "windows")]
mod windows_shell;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::{
    config::{AppConfig, ReceivePolicy, TrustedDevice},
    discovery::{Discovery, Peer},
    transfer::{receive_loop, run_benchmark, send_paths},
};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the receiver and advertise this device on the LAN.
    Serve {
        /// How incoming transfers from untrusted devices are handled.
        #[arg(long, value_enum)]
        receive_policy: Option<ReceivePolicy>,
    },
    /// List ClipIt devices visible on the LAN.
    Devices {
        #[arg(long, default_value_t = 2)]
        timeout: u64,
    },
    /// Send one or more files/directories to an address or discovered device.
    Send {
        #[arg(long, value_name = "IP:PORT", conflicts_with = "device")]
        to: Option<SocketAddr>,
        #[arg(long, value_name = "NAME", conflicts_with = "to")]
        device: Option<String>,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Measure memory-to-memory LAN throughput with parallel TCP streams.
    Benchmark {
        #[arg(long, value_name = "IP:PORT", conflicts_with = "device")]
        to: Option<SocketAddr>,
        #[arg(long, value_name = "NAME", conflicts_with = "to")]
        device: Option<String>,
        #[arg(long, default_value_t = 1, value_name = "GiB")]
        size_gib: u64,
        #[arg(long, default_value_t = 4)]
        streams: usize,
    },
    /// Open the browser-based device picker (used by the context menu).
    Pick {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Install or remove the native file-manager context-menu entry.
    Integrate {
        #[command(subcommand)]
        action: IntegrationAction,
    },
    /// Manage devices that may send without an interactive confirmation.
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
    /// Open the loopback-only settings page.
    Configure,
    /// Manage login startup for the tray application.
    Startup {
        #[command(subcommand)]
        action: StartupAction,
    },
    /// Check for or install signed ClipIt updates.
    Update {
        #[command(subcommand)]
        action: UpdateAction,
    },
    /// Cross-screen keyboard/mouse sharing (in development; see docs/kvm-design.md).
    Kvm {
        #[command(subcommand)]
        action: KvmAction,
    },
    #[cfg(target_os = "windows")]
    #[command(hide = true)]
    ShellServer {
        #[arg(hide = true, allow_hyphen_values = true)]
        com_arguments: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum IntegrationAction {
    Install,
    Remove,
}

#[derive(Debug, Subcommand)]
enum TrustAction {
    /// List trusted devices.
    List,
    /// Add or rename a trusted device by UUID.
    Add {
        #[arg(value_name = "DEVICE_ID")]
        id: uuid::Uuid,
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
    /// Remove a trusted device by UUID.
    Remove {
        #[arg(value_name = "DEVICE_ID")]
        id: uuid::Uuid,
    },
    /// Remove every device from the trusted list.
    Clear,
}

#[derive(Debug, Subcommand)]
enum StartupAction {
    Install,
    Remove,
    Status,
}

#[derive(Debug, Subcommand)]
enum UpdateAction {
    Check,
    Install {
        #[arg(long, hide = true)]
        parent_pid: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
enum KvmAction {
    /// Measure input-path round-trip latency (transport only; see docs/kvm-design.md §13).
    Bench {
        /// Peer running `clip-it kvm listen`. Omit to benchmark over loopback.
        #[arg(long, value_name = "IP:PORT")]
        to: Option<SocketAddr>,
        #[arg(long, default_value_t = 10_000)]
        packets: usize,
    },
    /// Run the benchmark echo responder. Measurement only; not an input session.
    Listen {
        #[arg(long, default_value_t = protocol::KVM_INPUT_PORT)]
        port: u16,
    },
    /// Check whether this machine can capture and inject input (permissions, backends).
    Probe,
    /// Verify capture and injection really work on this machine (moves the cursor by 1px).
    Selftest,
    /// Print captured input events live, to verify key mapping by hand.
    Watch {
        #[arg(long, default_value_t = 10)]
        seconds: u64,
    },
    /// Start a cross-screen input session. With no arguments it uses saved settings.
    Start {
        /// Peer address. Omit to find the configured peer by name on the LAN.
        #[arg(long, value_name = "IP:PORT", conflicts_with = "device")]
        to: Option<SocketAddr>,
        /// Peer device name, resolved via LAN discovery.
        #[arg(long, value_name = "NAME", conflicts_with = "to")]
        device: Option<String>,
        /// Which edge of this screen leads to the peer.
        #[arg(long)]
        edge: Option<KvmEdge>,
        /// Shared secret. Temporary stand-in for M5 pairing; both ends must match.
        #[arg(long, value_name = "TEXT")]
        secret: Option<String>,
        /// Pixels of sustained outward push needed to cross. Use 1 for instant crossing.
        #[arg(long)]
        threshold: Option<i32>,
        /// Save these settings so future runs need no arguments.
        #[arg(long)]
        save: bool,
    },
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum KvmEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl From<KvmEdge> for kvm::layout::Edge {
    fn from(value: KvmEdge) -> Self {
        match value {
            KvmEdge::Left => Self::Left,
            KvmEdge::Right => Self::Right,
            KvmEdge::Top => Self::Top,
            KvmEdge::Bottom => Self::Bottom,
        }
    }
}

impl From<KvmEdge> for config::KvmEdgeSetting {
    fn from(value: KvmEdge) -> Self {
        match value {
            KvmEdge::Left => Self::Left,
            KvmEdge::Right => Self::Right,
            KvmEdge::Top => Self::Top,
            KvmEdge::Bottom => Self::Bottom,
        }
    }
}

impl From<config::KvmEdgeSetting> for kvm::layout::Edge {
    fn from(value: config::KvmEdgeSetting) -> Self {
        match value {
            config::KvmEdgeSetting::Left => Self::Left,
            config::KvmEdgeSetting::Right => Self::Right,
            config::KvmEdgeSetting::Top => Self::Top,
            config::KvmEdgeSetting::Bottom => Self::Bottom,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = AppConfig::load_or_create()?;

    match cli.command {
        None => run_default(config).await?,
        Some(Command::Serve { receive_policy }) => {
            let policy = receive_policy.unwrap_or(config.settings.receive_policy);
            serve(config, policy).await?;
        }
        Some(Command::Devices { timeout }) => {
            let peers = discover(Duration::from_secs(timeout), config.identity.id).await?;
            if peers.is_empty() {
                println!("未发现设备；请确认对方正在运行 `clip-it serve`。");
            } else {
                for peer in peers {
                    println!("{} {}\t{}\t{}", peer.emoji, peer.name, peer.addr, peer.id);
                }
            }
        }
        Some(Command::Send { to, device, paths }) => {
            let target = resolve_target(to, device.as_deref(), config.identity.id).await?;
            let receipt = send_paths(target, &paths, &config.identity).await?;
            println!(
                "已发送 {} 个文件，共 {} 字节到 {}",
                receipt.files, receipt.bytes, target
            );
        }
        Some(Command::Benchmark {
            to,
            device,
            size_gib,
            streams,
        }) => {
            let target = resolve_target(to, device.as_deref(), config.identity.id).await?;
            let bytes = size_gib
                .checked_mul(1024 * 1024 * 1024)
                .context("基准大小溢出")?;
            let receipt = run_benchmark(target, bytes, streams, &config.identity).await?;
            println!(
                "已发送 {:.2} GiB，{} 条并发流，用时 {:.3} 秒，吞吐 {:.2} Gbit/s",
                receipt.bytes as f64 / 1024_f64.powi(3),
                streams,
                receipt.elapsed.as_secs_f64(),
                receipt.gigabits_per_second
            );
        }
        Some(Command::Pick { paths }) => picker::run(paths, config.identity).await?,
        Some(Command::Integrate { action }) => match action {
            IntegrationAction::Install => integration::install()?,
            IntegrationAction::Remove => integration::remove()?,
        },
        Some(Command::Trust { action }) => manage_trust(&config, action)?,
        Some(Command::Configure) => settings_ui::run(config).await?,
        Some(Command::Startup { action }) => manage_startup(action)?,
        Some(Command::Update { action }) => match action {
            UpdateAction::Check => match update::check_for_update()? {
                Some(update) => println!("发现新版本 v{}", update.version),
                None => println!("当前已是最新版本 v{}", env!("CARGO_PKG_VERSION")),
            },
            UpdateAction::Install { parent_pid } => {
                let version = update::install_latest(&config.config_dir, parent_pid)?;
                println!("已验证 v{version}，更新将在 ClipIt 退出后安装");
            }
        },
        Some(Command::Kvm { action }) => match action {
            KvmAction::Bench { to, packets } => {
                let report = tokio::task::spawn_blocking(move || kvm::bench::run(to, packets))
                    .await
                    .context("运行 KVM 基准失败")??;
                println!("{report}");
                println!(
                    "注意：该数字只覆盖传输往返，不含捕获与注入开销；对外延迟结论请用 \
                     docs/kvm-design.md §13 的方法 B 测量。"
                );
            }
            KvmAction::Listen { port } => {
                tokio::task::spawn_blocking(move || kvm::bench::run_echo(port))
                    .await
                    .context("运行 KVM 回显端失败")??;
            }
            KvmAction::Probe => {
                tokio::task::spawn_blocking(probe_kvm)
                    .await
                    .context("运行 KVM 自检失败")?;
            }
            KvmAction::Selftest => {
                let report = tokio::task::spawn_blocking(kvm::selftest::run)
                    .await
                    .context("运行 KVM 真机自检失败")??;
                println!(
                    "  捕获外来事件：{}",
                    if report.captured_plain {
                        "通过"
                    } else {
                        "失败"
                    }
                );
                println!(
                    "  过滤自注入事件：{}",
                    if report.filtered_injected {
                        "通过"
                    } else {
                        "失败（存在注入回环风险）"
                    }
                );
                println!(
                    "  捕获外来按键：{}",
                    if report.keyboard_captured {
                        "通过"
                    } else {
                        "失败（检查「输入监控」授权；它与「辅助功能」是分开裁决的）"
                    }
                );
                println!(
                    "  注入按键生效：{}",
                    if report.keyboard_injected {
                        "通过"
                    } else {
                        "失败（对端将无法用键盘控制本机）"
                    }
                );
                println!(
                    "  过滤自注入按键：{}",
                    if report.keyboard_filtered {
                        "通过"
                    } else {
                        "失败（存在注入回环风险）"
                    }
                );
                if !report.passed() {
                    anyhow::bail!("KVM 真机自检未通过");
                }
            }
            KvmAction::Watch { seconds } => {
                tokio::task::spawn_blocking(move || kvm::selftest::watch(seconds))
                    .await
                    .context("运行 KVM 输入监听失败")??;
            }
            KvmAction::Start {
                to,
                device,
                edge,
                secret,
                threshold,
                save,
            } => {
                start_kvm(&config, to, device, edge, secret, threshold, save).await?;
            }
        },
        #[cfg(target_os = "windows")]
        Some(Command::ShellServer { com_arguments }) => {
            let _ = com_arguments;
            windows_shell::run_server()?;
        }
    }

    Ok(())
}

/// 启动跨屏会话。命令行参数优先，缺省的部分从已保存的设置里取。
///
/// 目标是「配置一次，之后不再需要指令」：对端只记名字，地址每次靠局域网发现解析，
/// 换了 DHCP 地址也不用改配置。
async fn start_kvm(
    config: &AppConfig,
    to: Option<SocketAddr>,
    device: Option<String>,
    edge: Option<KvmEdge>,
    secret: Option<String>,
    threshold: Option<i32>,
    save: bool,
) -> Result<()> {
    let saved = &config.settings.kvm;
    let peer_name = device.unwrap_or_else(|| saved.peer_name.clone());
    let secret = secret.unwrap_or_else(|| saved.secret.clone());
    let edge_setting = edge.map_or(saved.edge, Into::into);
    let switch_threshold = threshold.unwrap_or(saved.switch_threshold);

    if secret.is_empty() {
        anyhow::bail!("缺少共享口令：请用 --secret 指定，或先在设置里保存");
    }

    if save {
        let mut settings = config.settings.clone();
        settings.kvm = config::KvmSettings {
            enabled: true,
            peer_name: peer_name.clone(),
            edge: edge_setting,
            secret: secret.clone(),
            switch_threshold,
        };
        config.save_settings(&settings)?;
        println!("已保存跨屏设置，以后直接运行 `clip-it kvm start` 即可。");
    }

    let peer = match to {
        Some(address) => address,
        None => resolve_kvm_peer(&peer_name, config.identity.id).await?,
    };

    let options = kvm::run::Options {
        peer,
        // 对端设备 ID 由 M5 的配对流程提供；当前从地址派生一个稳定值，
        // 只用于拓扑里区分链接，不参与任何信任判断。
        peer_id: kvm::run::peer_id_from_addr(peer),
        edge: edge_setting.into(),
        key: kvm::run::key_from_secret(&secret),
        session_id: rand_session_id(),
        switch_threshold,
    };
    eprintln!("警告：共享口令是 M5 配对落地前的临时手段，不做密钥交换也不防中间人。");
    tokio::task::spawn_blocking(move || kvm::run::run(options))
        .await
        .context("运行 KVM 会话失败")??;
    Ok(())
}

/// 用现有的局域网发现按设备名找到对端，并换算到 KVM 输入端口。
async fn resolve_kvm_peer(name: &str, own_id: uuid::Uuid) -> Result<SocketAddr> {
    let name = name.trim();
    if name.is_empty() {
        anyhow::bail!("缺少对端设备：请用 --device NAME 或 --to IP:PORT 指定，或先在设置里保存");
    }
    let peers = discover(Duration::from_secs(3), own_id).await?;
    let peer = peers
        .into_iter()
        .find(|peer| peer.name.eq_ignore_ascii_case(name))
        .with_context(|| format!("局域网上未发现设备 {name}；请确认对方正在运行 ClipIt"))?;
    Ok(SocketAddr::new(peer.addr.ip(), protocol::KVM_INPUT_PORT))
}

/// 会话 ID 只需要在对端重启时发生变化，用来让接收端复位累计量与按键状态。
fn rand_session_id() -> u16 {
    let id = uuid::Uuid::new_v4();
    let bytes = id.as_bytes();
    u16::from_le_bytes([bytes[0], bytes[1]])
}

/// 检查本机能否捕获与注入输入，并把不满足的前置条件说清楚。
fn probe_kvm() {
    println!("ClipIt KVM 自检");

    match kvm::inject::platform::new_inject() {
        Ok(_) => println!("  注入后端：可用"),
        Err(error) => println!("  注入后端：不可用 — {error:#}"),
    }

    let (producer, _consumer) = kvm::ring::channel(256);
    let suppress = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    match kvm::capture::platform::new_capture(suppress) {
        Ok(mut capture) => match capture.start(producer) {
            Ok(()) => {
                // 立刻停掉：自检只验证权限与后端可用，不接管任何输入。
                capture.stop();
                #[cfg(target_os = "macos")]
                println!("  捕获后端：可用（辅助功能与输入监控已授权）");
                #[cfg(target_os = "windows")]
                println!("  捕获后端：可用（Raw Input 与低级钩子均已就绪）");
                #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                println!("  捕获后端：可用");
            }
            Err(error) => println!("  捕获后端：不可用 — {error:#}"),
        },
        Err(error) => println!("  捕获后端：不可用 — {error:#}"),
    }

    #[cfg(target_os = "macos")]
    println!("  提示：密码框等启用 Secure Input 的场景下按键无法被捕获，这是系统限制。");
    #[cfg(target_os = "windows")]
    match kvm::winsys::is_elevated() {
        Ok(true) => println!("  权限：已提升，可以控制以管理员身份运行的窗口。"),
        Ok(false) => println!(
            "  权限：未提升 — UIPI 会挡住对以管理员身份运行的窗口（含 UAC 弹窗）的\
             输入注入。需要控制它们时请以管理员身份启动 ClipIt；Synergy 同样受限。"
        ),
        Err(error) => println!("  权限：无法确定 — {error:#}"),
    }
}

async fn serve(config: AppConfig, policy: ReceivePolicy) -> Result<()> {
    println!(
        "ClipIt {} 正在监听 {}",
        config.device_name,
        config.listen_addr()
    );
    let clipboard = clipboard::ClipboardBridge::new();
    if config.settings.clipboard_sync {
        clipboard::start(config.clone(), clipboard.clone())?;
        println!("文本及文件剪贴板自动同步已开启");
    }
    if config.settings.kvm.is_ready() {
        // 跨屏共享失败不能影响文件传输，因此单独跑一个任务并只记录错误。
        let kvm_config = config.clone();
        tokio::spawn(async move {
            println!(
                "正在启动跨屏键鼠共享，对端 {}",
                kvm_config.settings.kvm.peer_name
            );
            if let Err(error) = start_kvm(&kvm_config, None, None, None, None, None, false).await {
                eprintln!("跨屏键鼠共享启动失败: {error:#}");
            }
        });
    }
    let discovery = Discovery::new(config.identity.clone(), config.paired_devices.clone())?;
    tokio::try_join!(
        discovery.run_announcer(),
        receive_loop(config, policy, clipboard)
    )?;
    Ok(())
}

async fn run_default(config: AppConfig) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        if let Err(error) = integration::install() {
            eprintln!("安装文件右键菜单失败: {error:#}");
        }
        if let Err(error) = integration::startup_install() {
            eprintln!("启用登录启动失败: {error:#}");
        }
        // Integration prints status messages, so keep the console handles valid
        // until it finishes. Detaching earlier makes release builds abort when
        // println! writes to an invalid Windows console handle.
        #[cfg(target_os = "windows")]
        detach_windows_console();
        tray::run(config)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let policy = config.settings.receive_policy;
        serve(config, policy).await
    }
}

#[cfg(target_os = "windows")]
fn detach_windows_console() {
    if std::env::var_os("CLIP_IT_KEEP_CONSOLE").is_some() {
        return;
    }
    unsafe extern "system" {
        fn FreeConsole() -> i32;
    }
    unsafe {
        FreeConsole();
    }
}

fn manage_startup(action: StartupAction) -> Result<()> {
    match action {
        StartupAction::Install => {
            integration::startup_install()?;
            println!("已启用登录时自动启动 ClipIt");
        }
        StartupAction::Remove => {
            integration::startup_remove()?;
            println!("已关闭登录时自动启动 ClipIt");
        }
        StartupAction::Status => println!(
            "登录启动：{}",
            if integration::startup_enabled() {
                "已启用"
            } else {
                "未启用"
            }
        ),
    }
    Ok(())
}

fn manage_trust(config: &AppConfig, action: TrustAction) -> Result<()> {
    match action {
        TrustAction::List => {
            let devices = config.trusted_devices.list()?;
            if devices.is_empty() {
                println!("可信设备列表为空。");
            } else {
                for device in devices {
                    println!("{}\t{}", device.name, device.id);
                }
            }
        }
        TrustAction::Add { id, name } => {
            if id == config.identity.id {
                anyhow::bail!("不能把本机加入可信设备列表");
            }
            let name = name.unwrap_or_else(|| id.to_string());
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
                anyhow::bail!("设备名称必须为 1 到 128 个可见字符");
            }
            config.trusted_devices.add(TrustedDevice {
                id,
                name: name.into(),
            })?;
            println!("已信任 {name} ({id})");
        }
        TrustAction::Remove { id } => {
            if config.trusted_devices.remove(id)? {
                println!("已移除可信设备 {id}");
            } else {
                println!("可信设备列表中没有 {id}");
            }
        }
        TrustAction::Clear => {
            let count = config.trusted_devices.clear()?;
            println!("已清空可信设备列表（移除 {count} 项）");
        }
    }
    Ok(())
}

async fn discover(timeout: Duration, own_id: uuid::Uuid) -> Result<Vec<Peer>> {
    let mut peers = Discovery::listen(timeout).await?;
    peers.retain(|peer| peer.id != own_id);
    Ok(peers)
}

async fn resolve_target(
    to: Option<SocketAddr>,
    device: Option<&str>,
    own_id: uuid::Uuid,
) -> Result<SocketAddr> {
    if let Some(addr) = to {
        return Ok(addr);
    }

    let peers = discover(Duration::from_secs(3), own_id).await?;
    match device {
        Some(name) => peers
            .into_iter()
            .find(|peer| peer.name.eq_ignore_ascii_case(name) || peer.id.to_string() == name)
            .map(|peer| peer.addr)
            .with_context(|| format!("未发现设备 {name}")),
        None if peers.len() == 1 => Ok(peers[0].addr),
        None if peers.is_empty() => anyhow::bail!("未发现 ClipIt 设备"),
        None => anyhow::bail!("发现多个设备，请使用 --device NAME 或 --to IP:PORT"),
    }
}
