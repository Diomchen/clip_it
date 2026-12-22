use std::{
    fs::OpenOptions,
    net::{Ipv4Addr, TcpListener},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use crate::{
    config::AppConfig,
    integration,
    protocol::TRAY_INSTANCE_PORT,
    update::{self, UpdateInfo},
};

#[derive(Debug)]
enum UserEvent {
    Menu(MenuEvent),
    Health(u32, bool),
    UpdateChecked(Result<Option<UpdateInfo>, String>),
    UpdateInstalled(Result<String, String>),
}

pub fn acquire_instance() -> Result<TcpListener> {
    let instance_guard = TcpListener::bind((Ipv4Addr::LOCALHOST, TRAY_INSTANCE_PORT))
        .context("ClipIt 托盘似乎已经在运行")?;
    instance_guard.set_nonblocking(true)?;
    Ok(instance_guard)
}

pub fn run(config: AppConfig, instance_guard: TcpListener) -> Result<()> {
    // GTK/Winit panics when no display backend is available. Convert that
    // startup failure into an error so Linux can keep the receiver alive in
    // headless mode instead of losing file transfers.
    let event_loop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        EventLoopBuilder::<UserEvent>::with_user_event().build()
    }))
    .map_err(|_| anyhow::anyhow!("无法初始化图形会话"))?;
    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |event| {
        let _ = proxy.send_event(UserEvent::Menu(event));
    }));
    let update_proxy = event_loop.create_proxy();

    let health_proxy = event_loop.create_proxy();
    let menu = Menu::new();
    let status = MenuItem::new("正在启动文件服务…", false, None);
    let open_downloads = MenuItem::new("打开接收目录", true, None);
    let restart = MenuItem::new("重启后台服务", true, None);
    let configure = MenuItem::new("设置…", true, None);
    let phone_share = MenuItem::new("手机传文件…", true, None);
    let update_item = MenuItem::new("正在检查更新…", false, None);
    let startup = CheckMenuItem::new("登录时自动启动", true, integration::startup_enabled(), None);
    let quit = MenuItem::new("退出 ClipIt", true, None);
    menu.append_items(&[
        &status,
        &PredefinedMenuItem::separator(),
        &open_downloads,
        &restart,
        &configure,
        &phone_share,
        &update_item,
        &startup,
        &PredefinedMenuItem::separator(),
        &quit,
    ])?;

    // Build the icon before starting the managed receiver. If AppIndicator or
    // the desktop tray is unavailable, the caller can fall back to `serve`
    // without briefly creating an orphaned service.
    let initial_tray_icon = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        TrayIconBuilder::new()
            .with_menu(Box::new(menu.clone()))
            .with_tooltip("ClipIt - 局域网文件传输")
            .with_icon_as_template(cfg!(target_os = "macos"))
            .with_icon(tray_icon_image())
            .build()
    }))
    .map_err(|_| anyhow::anyhow!("创建托盘图标时图形后端异常退出"))?
    .context("创建 ClipIt 托盘图标失败")?;

    let mut service = Service::default();
    let mut current_config = config;
    service.start(&mut current_config, &status);
    let mut tray_icon: Option<TrayIcon> = Some(initial_tray_icon);
    let mut available_update: Option<UpdateInfo> = None;
    let mut update_busy = true;
    let mut startup_check = true;
    let mut retry_update_at = None;
    let mut next_health_check = Instant::now() + Duration::from_secs(1);
    let runtime = tokio::runtime::Handle::current();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::WaitUntil(next_health_check);
        let _keep_instance_guard = &instance_guard;

        match event {
            Event::NewEvents(StartCause::Init) => {
                check_for_update(update_proxy.clone());
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                next_health_check = Instant::now() + Duration::from_secs(2);
                *control_flow = ControlFlow::WaitUntil(next_health_check);
                if retry_update_at.is_some_and(|when| Instant::now() >= when) && !update_busy {
                    retry_update_at = None;
                    update_busy = true;
                    update_item.set_enabled(false);
                    update_item.set_text("正在检查更新…");
                    check_for_update(update_proxy.clone());
                }
                if let Some(pid) = service.poll(&mut current_config, &status) {
                    let identity = current_config.identity.clone();
                    let proxy = health_proxy.clone();
                    runtime.spawn(async move {
                        let ready = crate::transfer::local_ready(&identity, Some(pid)).await;
                        let _ = proxy.send_event(UserEvent::Health(pid, ready));
                    });
                }
            }
            Event::UserEvent(UserEvent::Health(pid, ready)) => {
                if service.child.as_ref().map(Child::id) == Some(pid) {
                    service.health(ready, &mut current_config, &status);
                }
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                if event.id == *restart.id() {
                    service.restart(&mut current_config, &status);
                } else if event.id == *configure.id() {
                    spawn_settings(&current_config);
                } else if event.id == *phone_share.id() {
                    spawn_phone_share(&current_config);
                } else if event.id == *update_item.id() && !update_busy {
                    retry_update_at = None;
                    update_busy = true;
                    update_item.set_enabled(false);
                    if let Some(update) = &available_update {
                        update_item.set_text(format!("正在安装 v{}…", update.version));
                        install_update(
                            current_config.config_dir.clone(),
                            update.clone(),
                            update_proxy.clone(),
                        );
                    } else {
                        update_item.set_text("正在检查更新…");
                        check_for_update(update_proxy.clone());
                    }
                } else if event.id == *open_downloads.id() {
                    if let Err(error) = std::fs::create_dir_all(&current_config.download_dir)
                        .map_err(anyhow::Error::from)
                        .and_then(|_| open_path(&current_config.download_dir))
                    {
                        eprintln!("打开接收目录失败: {error:#}");
                    }
                } else if event.id == *startup.id() {
                    let enable = !integration::startup_enabled();
                    if let Err(error) = integration::set_startup(&current_config.config_dir, enable)
                    {
                        eprintln!("更新登录启动设置失败: {error:#}");
                    }
                    startup.set_checked(integration::startup_enabled());
                } else if event.id == *quit.id() {
                    service.stop();
                    tray_icon.take();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::UpdateChecked(result)) => {
                update_busy = false;
                update_item.set_enabled(true);
                match result {
                    Ok(Some(info)) => {
                        update_item.set_text(format!("安装更新 v{}", info.version));
                        available_update = Some(info);
                    }
                    Ok(None) => {
                        update_item.set_text(format!(
                            "已是最新版本 v{}（点此检查）",
                            env!("CARGO_PKG_VERSION")
                        ));
                        available_update = None;
                    }
                    Err(error) => {
                        update_error(&current_config, "检查更新", &error);
                        // Login can precede Wi-Fi or the user's proxy becoming ready.
                        if startup_check {
                            retry_update_at = Some(Instant::now() + Duration::from_secs(30));
                            update_item.set_text("检查更新失败（稍后自动重试）");
                        } else {
                            update_item.set_text("检查更新失败（点此重试）");
                        }
                        available_update = None;
                    }
                }
                startup_check = false;
            }
            Event::UserEvent(UserEvent::UpdateInstalled(result)) => match result {
                Ok(version) => {
                    update_item.set_text(format!("正在重启到 v{version}…"));
                    service.stop();
                    tray_icon.take();
                    *control_flow = ControlFlow::Exit;
                }
                Err(error) => {
                    update_error(&current_config, "安装更新", &error);
                    update_busy = false;
                    update_item.set_text("安装更新失败（点此重试）");
                    update_item.set_enabled(true);
                }
            },
            Event::LoopDestroyed => service.stop(),
            _ => {}
        }
    });
}

fn check_for_update(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let result = update::check_for_update().map_err(|error| format!("{error:#}"));
        let _ = proxy.send_event(UserEvent::UpdateChecked(result));
    });
}

fn update_error(config: &AppConfig, stage: &str, error: &str) {
    let message = format!("ClipIt v{} {stage}失败: {error}", env!("CARGO_PKG_VERSION"));
    eprintln!("{message}");
    let _ = std::fs::write(config.config_dir.join("update.log"), message);
}

fn install_update(
    config_dir: std::path::PathBuf,
    update: UpdateInfo,
    proxy: EventLoopProxy<UserEvent>,
) {
    std::thread::spawn(move || {
        // Install the exact signed version shown in the menu. The network may
        // have changed since the check, or a new release may have appeared.
        let result =
            update::install(&config_dir, &update, None).map_err(|error| format!("{error:#}"));
        let _ = proxy.send_event(UserEvent::UpdateInstalled(result));
    });
}

fn spawn_service(config: &AppConfig) -> Result<Child> {
    std::fs::create_dir_all(&config.config_dir)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(config.config_dir.join("service.log"))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("serve")
        .env("CLIP_IT_MANAGED_SERVICE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    suppress_windows_console(&mut command);
    command.spawn().context("启动 ClipIt 后台服务失败")
}

#[derive(Default)]
struct Service {
    child: Option<Child>,
    retry_at: Option<Instant>,
    failures: u32,
    missed: u32,
    was_ready: bool,
}

impl Service {
    fn start(&mut self, config: &mut AppConfig, status: &MenuItem) {
        self.missed = 0;
        self.was_ready = false;
        self.retry_at = None;
        // `configure` may have been opened outside this tray. Always probe the
        // same port that the newly spawned receiver will read from disk.
        if let Err(error) = config.reload_settings() {
            eprintln!("重新加载 ClipIt 设置失败: {error:#}");
            self.schedule_retry(status);
            return;
        }
        match spawn_service(config) {
            Ok(child) => {
                self.child = Some(child);
                status.set_text("正在检查文件服务…");
            }
            Err(error) => {
                eprintln!("启动服务失败: {error:#}");
                self.schedule_retry(status);
            }
        }
    }

    fn schedule_retry(&mut self, status: &MenuItem) {
        let delay = Duration::from_secs((2u64 << self.failures.min(4)).min(30));
        self.failures = self.failures.saturating_add(1);
        self.retry_at = Some(Instant::now() + delay);
        status.set_text(format!("文件服务异常 · {} 秒后重试", delay.as_secs()));
    }

    fn poll(&mut self, config: &mut AppConfig, status: &MenuItem) -> Option<u32> {
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.start(config, status);
        }
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(None) => return Some(child.id()),
            // A managed receiver exits cleanly to request a port/watcher change.
            Ok(Some(exit)) if exit.success() => {
                self.child = None;
                self.start(config, status);
            }
            _ => {
                self.stop();
                self.schedule_retry(status);
            }
        }
        None
    }

    fn health(&mut self, ready: bool, config: &mut AppConfig, status: &MenuItem) {
        let port = config.settings.transfer_port;
        if ready {
            self.was_ready = true;
            self.failures = 0;
            self.missed = 0;
            let sync = if config.settings.clipboard_sync {
                "已开启"
            } else {
                "已关闭"
            };
            status.set_text(format!("本机可接收 · TCP {port} · 复制同步设置{sync}"));
        } else {
            self.missed += 1;
            if self.was_ready {
                status.set_text("文件服务无响应 · 正在重试…");
            } else {
                status.set_text(format!("等待文件服务 · 检查端口 {port} · 自动重试"));
            }
            // Allow a full minute for bind retries, but also recover a hung
            // first start. Never terminate an unrelated owner of the port.
            if self.missed >= if self.was_ready { 3 } else { 30 } {
                self.restart(config, status);
            }
        }
    }

    fn restart(&mut self, config: &mut AppConfig, status: &MenuItem) {
        self.stop();
        self.start(config, status);
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_settings(config: &AppConfig) {
    spawn_subcommand(config, &["configure"], "设置");
}

fn spawn_phone_share(config: &AppConfig) {
    spawn_subcommand(config, &["phone"], "手机传文件");
}

fn spawn_subcommand(config: &AppConfig, args: &[&str], label: &str) {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("无法打开{label}: {error}");
            return;
        }
    };
    let config_dir = config.config_dir.clone();
    let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    let label = label.to_owned();
    std::thread::spawn(move || {
        let mut command = Command::new(executable);
        command.args(&args);
        command
            .env("CLIP_IT_CONFIG_DIR", config_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        suppress_windows_console(&mut command);
        if let Err(error) = command.status() {
            eprintln!("无法打开{label}: {error}");
        }
    });
}

fn suppress_windows_console(command: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = command;
}

fn tray_icon_image() -> Icon {
    // Amber terminal prompt `>▊`, matching the app icon. On macOS the
    // icon is used as a template, so only the alpha channel matters there.
    let size = 32_u32;
    let mut rgba = vec![0_u8; (size * size * 4) as usize];
    let mut paint = |x: i32, y: i32| {
        if (0..size as i32).contains(&x) && (0..size as i32).contains(&y) {
            let offset = ((y as u32 * size + x as u32) * 4) as usize;
            rgba[offset] = 255;
            rgba[offset + 1] = 176;
            rgba[offset + 2] = 0;
            rgba[offset + 3] = 255;
        }
    };
    for step in 0..=10 {
        for dx in 0..3 {
            for dy in 0..3 {
                paint(5 + step + dx, 6 + step + dy);
                paint(5 + step + dx, 26 - step - dy);
            }
        }
    }
    for x in 21..=27 {
        for y in 13..=26 {
            paint(x, y);
        }
    }
    Icon::from_rgba(rgba, size, size).expect("托盘图标像素尺寸固定有效")
}

#[cfg(target_os = "macos")]
fn open_path(path: &std::path::Path) -> Result<()> {
    Command::new("open").arg(path).spawn()?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn open_path(path: &std::path::Path) -> Result<()> {
    Command::new("explorer").arg(path).spawn()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_path(path: &std::path::Path) -> Result<()> {
    Command::new("xdg-open").arg(path).spawn()?;
    Ok(())
}
