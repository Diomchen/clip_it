use std::{
    fs::OpenOptions,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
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
    feedback::{
        FeedbackListener, FeedbackStateMachine, FeedbackTransition, FeedbackVisualState, SyncEvent,
        TRAY_EVENT_PORT_ENV, TRAY_EVENT_TOKEN_ENV, render_tray_icon_rgba,
        send_desktop_notification,
    },
    integration,
    protocol::TRAY_INSTANCE_PORT,
    update::{self, UpdateInfo},
};

#[derive(Debug)]
enum UserEvent {
    Menu(MenuEvent),
    Health(u32, bool),
    SyncFeedback(SyncEvent),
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
    let feedback_proxy = event_loop.create_proxy();
    let feedback_listener = FeedbackListener::bind().ok();
    let feedback_ipc = feedback_listener
        .as_ref()
        .map(|listener| (listener.port(), listener.token().to_owned()));
    if let Some(listener) = feedback_listener {
        listener.spawn(move |event| {
            let _ = feedback_proxy.send_event(UserEvent::SyncFeedback(event));
        });
    }

    let mut feedback = FeedbackStateMachine::new(config.settings.sync_feedback);
    let menu = Menu::new();
    let status = MenuItem::new("正在启动文件服务…", false, None);
    let sync_status = MenuItem::new(feedback.menu_status_text(), false, None);
    let open_downloads = MenuItem::new("打开接收目录", true, None);
    let restart = MenuItem::new("重启后台服务", true, None);
    let configure = MenuItem::new("设置…", true, None);
    let update_item = MenuItem::new("正在检查更新…", false, None);
    let startup = CheckMenuItem::new("登录时自动启动", true, integration::startup_enabled(), None);
    let quit = MenuItem::new("退出 ClipIt", true, None);
    menu.append_items(&[
        &status,
        &sync_status,
        &PredefinedMenuItem::separator(),
        &open_downloads,
        &restart,
        &configure,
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
            .with_tooltip(feedback.tooltip())
            .with_icon_as_template(cfg!(target_os = "macos"))
            .with_icon(tray_icon_image(feedback.visual_state()))
            .build()
    }))
    .map_err(|_| anyhow::anyhow!("创建托盘图标时图形后端异常退出"))?
    .context("创建 ClipIt 托盘图标失败")?;

    let mut service = Service::new(feedback_ipc);
    let mut current_config = config;
    service.start(&mut current_config, &status);
    let mut tray_icon: Option<TrayIcon> = Some(initial_tray_icon);
    let mut available_update: Option<UpdateInfo> = None;
    let mut update_busy = true;
    let mut startup_check = true;
    let mut retry_update_at = None;
    let mut next_health_check = Instant::now() + Duration::from_secs(1);
    let mut health_check_in_flight = false;
    let runtime = tokio::runtime::Handle::current();

    event_loop.run(move |event, _, control_flow| {
        let _keep_instance_guard = &instance_guard;

        match event {
            Event::NewEvents(StartCause::Init) => {
                check_for_update(update_proxy.clone());
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                let now = Instant::now();
                let transition = feedback.tick(now);
                apply_feedback_transition(tray_icon.as_ref(), &sync_status, &feedback, transition);
                if now >= next_health_check {
                    next_health_check = now + Duration::from_secs(2);
                    if current_config.reload_settings().is_ok()
                        && current_config.settings.sync_feedback != feedback.mode()
                    {
                        let transition = feedback.set_mode(current_config.settings.sync_feedback);
                        apply_feedback_transition(
                            tray_icon.as_ref(),
                            &sync_status,
                            &feedback,
                            transition,
                        );
                    }
                    if retry_update_at.is_some_and(|when| now >= when) && !update_busy {
                        retry_update_at = None;
                        update_busy = true;
                        update_item.set_enabled(false);
                        update_item.set_text("正在检查更新…");
                        check_for_update(update_proxy.clone());
                    }
                    let (pid, restarted) = service.poll(&mut current_config, &status);
                    if restarted {
                        let transition = feedback.reset_active();
                        apply_feedback_transition(
                            tray_icon.as_ref(),
                            &sync_status,
                            &feedback,
                            transition,
                        );
                    }
                    if !health_check_in_flight && let Some(pid) = pid {
                        health_check_in_flight = true;
                        let identity = current_config.identity.clone();
                        let proxy = health_proxy.clone();
                        runtime.spawn(async move {
                            let ready = crate::transfer::local_ready(&identity, Some(pid)).await;
                            let _ = proxy.send_event(UserEvent::Health(pid, ready));
                        });
                    }
                }
            }
            Event::UserEvent(UserEvent::SyncFeedback(sync_event)) => {
                let transition = feedback.apply_event(sync_event, Instant::now());
                apply_feedback_transition(tray_icon.as_ref(), &sync_status, &feedback, transition);
            }
            Event::UserEvent(UserEvent::Health(pid, ready)) => {
                health_check_in_flight = false;
                if service.child.as_ref().map(Child::id) == Some(pid)
                    && service.health(ready, &mut current_config, &status)
                {
                    let transition = feedback.reset_active();
                    apply_feedback_transition(
                        tray_icon.as_ref(),
                        &sync_status,
                        &feedback,
                        transition,
                    );
                }
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                if event.id == *restart.id() {
                    service.restart(&mut current_config, &status);
                    let transition = feedback.reset_active();
                    apply_feedback_transition(
                        tray_icon.as_ref(),
                        &sync_status,
                        &feedback,
                        transition,
                    );
                } else if event.id == *configure.id() {
                    spawn_settings(&current_config);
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

        if *control_flow != ControlFlow::Exit {
            let next_wakeup = match feedback.next_deadline() {
                Some(deadline) => next_health_check.min(deadline),
                None => next_health_check,
            };
            *control_flow = ControlFlow::WaitUntil(next_wakeup);
        }
    });
}

fn apply_feedback_transition(
    tray_icon: Option<&TrayIcon>,
    sync_status: &MenuItem,
    feedback: &FeedbackStateMachine,
    transition: FeedbackTransition,
) {
    if transition.menu_changed {
        sync_status.set_text(feedback.menu_status_text());
    }
    if let Some(tray) = tray_icon {
        if transition.icon_changed {
            let _ = tray.set_icon(Some(tray_icon_image(feedback.visual_state())));
        }
        if transition.tooltip_changed {
            let _ = tray.set_tooltip(Some(feedback.tooltip()));
        }
    }
    if let Some(notification) = transition.notification {
        send_desktop_notification(notification);
    }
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

const MAX_SERVICE_LOG_BYTES: u64 = 5 * 1024 * 1024;

fn backup_log_path(log_path: &Path) -> PathBuf {
    let mut name = log_path.as_os_str().to_os_string();
    name.push(".1");
    PathBuf::from(name)
}

fn rotate_log_if_needed(log_path: &Path, max_bytes: u64) {
    let Ok(meta) = std::fs::metadata(log_path) else {
        return;
    };
    if !meta.is_file() || meta.len() <= max_bytes {
        return;
    }
    let backup_path = backup_log_path(log_path);
    // On Windows, `fs::rename` fails if the destination already exists.
    if let Err(error) = std::fs::remove_file(&backup_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("清理旧服务日志备份失败: {error}");
        return;
    }
    if let Err(error) = std::fs::rename(log_path, &backup_path) {
        eprintln!("轮转服务日志失败: {error}");
    }
}

fn spawn_service(config: &AppConfig, feedback_ipc: Option<&(u16, String)>) -> Result<Child> {
    std::fs::create_dir_all(&config.config_dir)?;
    let log_path = config.config_dir.join("service.log");
    rotate_log_if_needed(&log_path, MAX_SERVICE_LOG_BYTES);
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("serve")
        .env("CLIP_IT_MANAGED_SERVICE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    if let Some((port, token)) = feedback_ipc {
        command
            .env(TRAY_EVENT_PORT_ENV, port.to_string())
            .env(TRAY_EVENT_TOKEN_ENV, token);
    }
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
    feedback_ipc: Option<(u16, String)>,
}

impl Service {
    fn new(feedback_ipc: Option<(u16, String)>) -> Self {
        Self {
            feedback_ipc,
            ..Self::default()
        }
    }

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
        match spawn_service(config, self.feedback_ipc.as_ref()) {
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

    fn poll(&mut self, config: &mut AppConfig, status: &MenuItem) -> (Option<u32>, bool) {
        let mut restarted = false;
        if self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.start(config, status);
            restarted = true;
        }
        let Some(child) = self.child.as_mut() else {
            return (None, restarted);
        };
        match child.try_wait() {
            Ok(None) => return (Some(child.id()), restarted),
            // A managed receiver exits cleanly to request a port/watcher change.
            Ok(Some(exit)) if exit.success() => {
                self.child = None;
                self.start(config, status);
                restarted = true;
            }
            _ => {
                self.stop();
                self.schedule_retry(status);
                restarted = true;
            }
        }
        (None, restarted)
    }

    fn health(&mut self, ready: bool, config: &mut AppConfig, status: &MenuItem) -> bool {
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
            false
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
                if self.failures == 0 {
                    self.failures = 1;
                    self.restart(config, status);
                } else {
                    self.stop();
                    self.schedule_retry(status);
                }
                return true;
            }
            false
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
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("无法打开设置: {error}");
            return;
        }
    };
    let config_dir = config.config_dir.clone();
    std::thread::spawn(move || {
        let mut command = Command::new(executable);
        command
            .arg("configure")
            .env("CLIP_IT_CONFIG_DIR", config_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        suppress_windows_console(&mut command);
        if let Err(error) = command.status() {
            eprintln!("无法打开设置: {error}");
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

fn tray_icon_image(state: &FeedbackVisualState) -> Icon {
    let (rgba, width, height) = render_tray_icon_rgba(state);
    Icon::from_rgba(rgba, width, height).expect("托盘图标像素尺寸固定有效")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_log_skips_missing_or_small_files() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("service.log");
        let backup_path = backup_log_path(&log_path);

        // Missing file is a no-op.
        rotate_log_if_needed(&log_path, 16);
        assert!(!log_path.exists());
        assert!(!backup_path.exists());

        // File at or below threshold is left untouched.
        std::fs::write(&log_path, vec![b'a'; 16]).unwrap();
        rotate_log_if_needed(&log_path, 16);
        assert_eq!(std::fs::read(&log_path).unwrap().len(), 16);
        assert!(!backup_path.exists());
    }

    #[test]
    fn rotate_log_replaces_existing_backup_cross_platform() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("service.log");
        let backup_path = backup_log_path(&log_path);

        std::fs::write(&backup_path, b"older backup").unwrap();
        std::fs::write(&log_path, b"0123456789abcdefX").unwrap();

        rotate_log_if_needed(&log_path, 16);

        assert!(!log_path.exists(), "rotated log should be moved to backup");
        assert_eq!(std::fs::read(&backup_path).unwrap(), b"0123456789abcdefX");
    }

    #[test]
    fn rotate_log_handles_unremovable_backup_gracefully() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("service.log");
        let backup_path = backup_log_path(&log_path);

        // Make backup_path a non-empty directory so remove_file fails across platforms.
        std::fs::create_dir_all(&backup_path).unwrap();
        std::fs::write(backup_path.join("blocker"), b"x").unwrap();
        std::fs::write(&log_path, b"0123456789abcdefX").unwrap();

        // Must not panic or block service startup.
        rotate_log_if_needed(&log_path, 16);
        assert!(log_path.exists());
    }
}
