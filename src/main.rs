mod clipboard;
mod config;
mod confirmation;
mod discovery;
mod feedback;
mod integration;
mod panel;
mod phone;
mod picker;
mod protocol;
mod settings_ui;
mod transfer;
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod tray;
mod update;
#[cfg(target_os = "windows")]
mod windows_shell;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::{
    config::{AppConfig, ReceivePolicy, TrustedDevice},
    discovery::Discovery,
    transfer::{receive_loop, run_benchmark, send_paths},
};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Start the tray application explicitly instead of the default mode.
    #[arg(long)]
    tray: bool,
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

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.tray && cli.command.is_some() {
        return Err(anyhow::anyhow!("--tray 只能与默认启动一起使用"));
    }
    let config = AppConfig::load_or_create()?;

    match cli.command {
        None if cli.tray => run_tray(config, cfg!(target_os = "linux")).await?,
        None => run_default(config).await?,
        Some(Command::Serve { receive_policy }) => {
            let policy = receive_policy.unwrap_or(config.settings.receive_policy);
            serve(config, policy).await?;
        }
        Some(Command::Devices { timeout }) => {
            let peers = Discovery::new(&config)
                .peers(Duration::from_secs(timeout))
                .await?;
            if peers.is_empty() {
                println!("未发现设备；请确认对方正在运行 `clip-it serve`。");
            } else {
                for peer in peers {
                    println!("{} {}\t{}\t{}", peer.emoji, peer.name, peer.addr, peer.id);
                }
            }
        }
        Some(Command::Send { to, device, paths }) => {
            let target = resolve_target(to, device.as_deref(), &config).await?;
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
            let target = resolve_target(to, device.as_deref(), &config).await?;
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
        Some(Command::Pick { paths }) => picker::run(paths, config).await?,
        Some(Command::Integrate { action }) => match action {
            IntegrationAction::Install => integration::install()?,
            IntegrationAction::Remove => integration::remove()?,
        },
        Some(Command::Trust { action }) => manage_trust(&config, action)?,
        Some(Command::Configure) => settings_ui::run(config).await?,
        Some(Command::Startup { action }) => manage_startup(&config, action)?,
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
        #[cfg(target_os = "windows")]
        Some(Command::ShellServer { com_arguments }) => {
            let _ = com_arguments;
            windows_shell::run_server()?;
        }
    }

    Ok(())
}

// Only the managed service follows the settings file. A foreground `serve`
// keeps its explicit CLI policy until the user restarts it.
async fn changed_config(config: &AppConfig) -> AppConfig {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut updated = config.clone();
        let result = tokio::task::spawn_blocking(move || {
            updated.reload_settings()?;
            Ok::<_, anyhow::Error>(updated)
        })
        .await;
        match result {
            Ok(Ok(updated)) if updated.settings != config.settings => return updated,
            Ok(Ok(_)) => (),
            Ok(Err(error)) => eprintln!("读取新设置失败，继续使用当前设置: {error:#}"),
            Err(error) => eprintln!("检查设置失败: {error}"),
        }
    }
}

const STORAGE_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(10 * 60);

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_storage_maintenance_once(
    config_dir: PathBuf,
    download_dir: PathBuf,
    registry: transfer::TransferRegistry,
) {
    registry.prune_stale_sessions().await;
    let active_roots = registry.active_transfer_roots().await;
    let clipboard_cache_dir = clipboard::received_image_cache_dir();
    let _ = tokio::task::spawn_blocking(move || {
        clipboard::prune_staged_images();
        transfer::cleanup_stale_transfers_on_disk(
            &download_dir,
            &clipboard_cache_dir,
            &active_roots,
        );
        update::cleanup_old_updates(&config_dir);
    })
    .await;
}

fn spawn_storage_maintenance(
    config_dir: PathBuf,
    download_dir: PathBuf,
    registry: transfer::TransferRegistry,
) -> AbortOnDrop {
    AbortOnDrop(tokio::spawn(async move {
        let mut interval = tokio::time::interval(STORAGE_MAINTENANCE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            run_storage_maintenance_once(
                config_dir.clone(),
                download_dir.clone(),
                registry.clone(),
            )
            .await;
        }
    }))
}

async fn serve(mut config: AppConfig, mut policy: ReceivePolicy) -> Result<()> {
    // The tray is the only writer of this pipe. If it crashes, don't leave
    // an orphan bound to the port, even while waiting for the network.
    let managed = std::env::var_os("CLIP_IT_MANAGED_SERVICE").is_some();
    if managed {
        std::thread::Builder::new()
            .name("clip-it-parent".into())
            .spawn(|| {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                std::process::exit(0);
            })?;
    }
    // Never advertise a receiver that hasn't bound its port yet. Login can
    // race with network setup or an earlier instance releasing the port.
    tokio::fs::create_dir_all(&config.download_dir)
        .await
        .context("创建接收目录失败")?;
    let mut delay = Duration::from_secs(1);
    let listener = loop {
        match tokio::net::TcpListener::bind(config.listen_addr()).await {
            Ok(listener) => break listener,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::AddrNotAvailable
                ) =>
            {
                eprintln!(
                    "绑定文件传输端口 {} 失败，{} 秒后重试: {error}",
                    config.identity.transfer_port,
                    delay.as_secs()
                );
                tokio::select! {
                    _ = tokio::time::sleep(delay) => (),
                    _ = changed_config(&config), if managed => return Ok(()),
                }
                delay = (delay * 2).min(Duration::from_secs(15));
            }
            Err(error) => return Err(error).context("绑定文件传输端口失败"),
        }
    };
    println!(
        "ClipIt {} 正在监听 {}",
        config.identity.name,
        config.listen_addr()
    );
    let clipboard = clipboard::ClipboardBridge::new();
    let feedback = feedback::FeedbackReporter::from_env();
    if config.settings.clipboard_sync
        && let Err(error) = clipboard::start(config.clone(), clipboard.clone(), feedback.clone())
    {
        eprintln!("自动剪贴板同步不可用，仍可手动发送文件: {error:#}");
    }
    // Keep the listener, in-flight chunks and confirmations alive across
    // profile/policy edits. Only a port or watcher change needs a new child.
    let registry = transfer::TransferRegistry::default();
    let _maintenance = spawn_storage_maintenance(
        config.config_dir.clone(),
        config.download_dir.clone(),
        registry.clone(),
    );
    loop {
        let discovery = Discovery::new(&config);
        let updated = tokio::select! {
            _ = discovery.maintain_pairs() => unreachable!(),
            _ = discovery.run_announcer(), if !config::loopback_only() => unreachable!(),
            result = receive_loop(
                &listener,
                &registry,
                config.clone(),
                policy,
                clipboard.clone(),
                feedback.clone(),
            ) => return result,
            updated = changed_config(&config), if managed => updated,
        };
        if config.settings.needs_restart(&updated.settings) {
            return Ok(());
        }
        policy = updated.settings.receive_policy;
        config = updated;
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn run_tray(config: AppConfig, fallback_to_headless: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    if !has_graphical_session() {
        if !fallback_to_headless {
            return Err(anyhow::anyhow!(
                "没有可用的图形会话；请在 GNOME 桌面中运行 `clip-it --tray`，或直接运行 `clip-it serve`"
            ));
        }
        let policy = config.settings.receive_policy;
        return serve(config, policy).await;
    }

    let fallback_config = config.clone();
    let guard = tray::acquire_instance()?;
    if let Err(error) = integration::install() {
        eprintln!("安装文件右键菜单失败: {error:#}");
    }
    if !config.config_dir.join("startup-disabled").exists()
        && let Err(error) = integration::startup_install()
    {
        eprintln!("启用登录启动失败: {error:#}");
    }
    // Integration prints status messages, so keep the console handles valid
    // until it finishes. Detaching earlier makes release builds abort when
    // println! writes to an invalid Windows console handle.
    #[cfg(target_os = "windows")]
    detach_windows_console();

    match tray::run(config, guard) {
        Ok(()) => Ok(()),
        Err(error) if fallback_to_headless && cfg!(target_os = "linux") => {
            eprintln!(
                "创建 Linux 托盘失败，继续以无界面接收服务运行（仍可正常收发文件）: {error:#}"
            );
            let policy = fallback_config.settings.receive_policy;
            serve(fallback_config, policy).await
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn has_graphical_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some()
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
async fn run_tray(_config: AppConfig, _fallback_to_headless: bool) -> Result<()> {
    Err(anyhow::anyhow!(
        "当前平台不支持系统托盘；请运行 `clip-it serve`"
    ))
}

async fn run_default(config: AppConfig) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        run_tray(config, false).await
    }
    #[cfg(target_os = "linux")]
    {
        // A terminal/SSH invocation must remain useful even without GTK or a
        // desktop session. The receiver is the same service used by the tray.
        if !has_graphical_session() {
            let policy = config.settings.receive_policy;
            return serve(config, policy).await;
        }
        run_tray(config, true).await
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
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

fn manage_startup(config: &AppConfig, action: StartupAction) -> Result<()> {
    match action {
        StartupAction::Install => {
            integration::set_startup(&config.config_dir, true)?;
            println!("已启用登录时自动启动 ClipIt");
        }
        StartupAction::Remove => {
            integration::set_startup(&config.config_dir, false)?;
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

async fn resolve_target(
    to: Option<SocketAddr>,
    device: Option<&str>,
    config: &AppConfig,
) -> Result<SocketAddr> {
    if let Some(addr) = to {
        return Ok(addr);
    }

    let peers = Discovery::new(config).peers(Duration::from_secs(3)).await?;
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
