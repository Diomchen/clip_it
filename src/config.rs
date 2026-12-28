use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::protocol::TRANSFER_PORT;

const MAX_DEVICE_NAME_CHARS: usize = 48;
const DEFAULT_DEVICE_NAME: &str = "ClipIt Device";
const PAIRED_DEVICE_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Identity {
    pub id: Uuid,
    pub name: String,
    #[serde(default = "crate::protocol::default_device_emoji")]
    pub emoji: String,
    pub transfer_port: u16,
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub config_dir: PathBuf,
    pub identity: Identity,
    pub download_dir: PathBuf,
    pub settings: Settings,
    pub trusted_devices: TrustedDevices,
    pub paired_devices: PairedDevices,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    #[serde(default)]
    pub device_name: String,
    #[serde(default = "crate::protocol::default_device_emoji")]
    pub device_emoji: String,
    pub transfer_port: u16,
    pub receive_policy: ReceivePolicy,
    pub clipboard_sync: bool,
    #[serde(default)]
    pub sync_feedback: SyncFeedbackMode,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            device_name: DEFAULT_DEVICE_NAME.into(),
            device_emoji: crate::protocol::default_device_emoji(),
            transfer_port: TRANSFER_PORT,
            receive_policy: ReceivePolicy::Confirm,
            clipboard_sync: true,
            sync_feedback: SyncFeedbackMode::Subtle,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SyncFeedbackMode {
    /// Subtle tray icon badge/animation, tooltip, and menu status only.
    #[default]
    Subtle,
    /// Subtle tray feedback plus brief, silent desktop notifications.
    Notify,
    /// Completely silent without tray icon animations or notifications.
    Off,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReceivePolicy {
    /// Ask in a loopback-only browser page for devices that are not trusted.
    #[default]
    Confirm,
    /// Accept transfers only from devices in the trusted-device list.
    TrustedOnly,
    /// Accept every transfer without confirmation (legacy behavior).
    AcceptAll,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedDevice {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct TrustedDevices {
    path: Arc<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: Uuid,
    pub name: String,
    #[serde(default = "crate::protocol::default_device_emoji")]
    pub emoji: String,
    #[serde(default)]
    pub addr: Option<SocketAddr>,
    #[serde(default)]
    expires_at_millis: u64,
}

#[derive(Clone, Debug)]
pub struct PairedDevices {
    path: Arc<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairedDevicesFile {
    devices: Vec<PairedDevice>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustedDevicesFile {
    devices: Vec<TrustedDevice>,
}

// Tray, receiver, picker and settings are separate processes. Serialize writes
// across them, and publish whole JSON documents so readers never see a prefix.
fn lock_file(path: &Path) -> Result<fs::File> {
    fs::create_dir_all(path.parent().context("配置路径无效")?)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    file.lock().context("锁定 ClipIt 配置失败")?;
    Ok(file)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4()));
    let result = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(result?)
}

/// Isolate local diagnostics and panel tests from the real LAN.
pub fn loopback_only() -> bool {
    std::env::var_os("CLIP_IT_LOOPBACK_ONLY").is_some()
}

impl Identity {
    fn load_or_create(path: &Path) -> Result<Self> {
        let _access = lock_file(path)?;
        let saved = path.try_exists().context("检查 ClipIt 身份配置失败")?;
        let mut identity: Self = if saved {
            let bytes = fs::read(path).context("读取 ClipIt 身份配置失败")?;
            serde_json::from_slice(&bytes).context("ClipIt 身份配置格式错误")?
        } else {
            Self {
                id: Uuid::new_v4(),
                name: hostname::get()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                emoji: crate::protocol::default_device_emoji(),
                transfer_port: TRANSFER_PORT,
            }
        };

        // Older builds saved the raw hostname before settings validation. Repair
        // just the default name, preserving the UUID used for pairing and trust.
        let name = name_from_hostname(&identity.name);
        if !saved || name != identity.name {
            identity.name = name;
            write_atomic(path, &serde_json::to_vec_pretty(&identity)?)
                .context("保存 ClipIt 身份配置失败")?;
        }
        Ok(identity)
    }

    fn apply_settings(&mut self, settings: &Settings) {
        self.name.clone_from(&settings.device_name);
        self.emoji.clone_from(&settings.device_emoji);
        self.transfer_port = settings.transfer_port;
    }
}

impl Settings {
    fn read(path: &Path, identity: &Identity) -> Result<Self> {
        let mut settings = match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes).context("ClipIt 设置格式错误")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self {
                device_name: identity.name.clone(),
                device_emoji: identity.emoji.clone(),
                transfer_port: identity.transfer_port,
                ..Self::default()
            },
            Err(e) => return Err(e).context("读取 ClipIt 设置失败"),
        };
        if settings.device_name.trim().is_empty() {
            settings.device_name = identity.name.clone();
        }
        validate_settings(&settings)?;
        Ok(settings)
    }

    pub fn needs_restart(&self, updated: &Self) -> bool {
        self.transfer_port != updated.transfer_port || self.clipboard_sync != updated.clipboard_sync
    }
}

impl AppConfig {
    pub fn load_or_create() -> Result<Self> {
        let config_dir = std::env::var_os("CLIP_IT_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::config_dir().map(|path| path.join("clip-it")))
            .context("无法确定用户配置目录")?;
        let mut identity = Identity::load_or_create(&config_dir.join("identity.json"))?;
        let settings = Settings::read(&config_dir.join("settings.json"), &identity)?;
        identity.apply_settings(&settings);

        let download_dir = std::env::var_os("CLIP_IT_DOWNLOAD_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                dirs::download_dir()
                    .or_else(dirs::home_dir)
                    .map(|path| path.join("ClipIt"))
            })
            .context("无法确定接收目录")?;
        let trusted_devices = TrustedDevices::load(config_dir.join("trusted-devices.json"))?;
        let paired_devices = PairedDevices::load(config_dir.join("paired-devices.json"))?;

        Ok(Self {
            config_dir,
            identity,
            download_dir,
            settings,
            trusted_devices,
            paired_devices,
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::new(
            IpAddr::V4(if loopback_only() {
                Ipv4Addr::LOCALHOST
            } else {
                Ipv4Addr::UNSPECIFIED
            }),
            self.identity.transfer_port,
        )
    }

    pub fn reload_settings(&mut self) -> Result<()> {
        self.settings = Settings::read(&self.config_dir.join("settings.json"), &self.identity)?;
        self.identity.apply_settings(&self.settings);
        Ok(())
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        validate_settings(settings)?;
        let path = self.config_dir.join("settings.json");
        let _access = lock_file(&path)?;
        if Settings::read(&path, &self.identity)? != self.settings {
            bail!("设置已在其他窗口更改，请重新打开设置后再保存。");
        }
        write_atomic(&path, &serde_json::to_vec_pretty(settings)?).context("保存 ClipIt 设置失败")
    }
}

impl PairedDevices {
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let store = Self {
            path: Arc::new(path),
        };
        store.read_entries()?;
        Ok(store)
    }

    pub fn list(&self) -> Result<Vec<PairedDevice>> {
        // Writers publish atomically. Ordinary discovery reads need no lock;
        // only re-read under the write lock for migration or expiry.
        let entries = self.read_entries()?;
        let now = unix_millis();
        if entries.values().all(|d| d.expires_at_millis > now) {
            return Ok(entries.into_values().collect());
        }
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        let before = entries.len();
        let now = unix_millis();
        let mut migrated = false;
        for device in entries.values_mut() {
            if device.expires_at_millis == 0 {
                device.expires_at_millis = default_pair_expiry_millis();
                migrated = true;
            }
        }
        entries.retain(|_, device| device.expires_at_millis > now);
        if migrated || entries.len() != before {
            self.save(&entries)?;
        }
        Ok(entries.into_values().collect())
    }

    pub fn add(&self, mut device: PairedDevice) -> Result<()> {
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        device.expires_at_millis = default_pair_expiry_millis();
        entries.insert(device.id, device);
        self.save(&entries)
    }

    pub fn remove(&self, id: Uuid) -> Result<bool> {
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        let removed = entries.remove(&id).is_some();
        if removed {
            self.save(&entries)?;
        }
        Ok(removed)
    }

    /// Only refresh a live link. A late probe must not re-add a disconnected device.
    pub fn remember_address(&self, id: Uuid, addr: SocketAddr) -> Result<()> {
        if !self
            .read_entries()?
            .get(&id)
            .is_some_and(|d| d.needs_refresh(addr))
        {
            return Ok(());
        }
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        if let Some(device) = entries.get_mut(&id)
            && device.needs_refresh(addr)
        {
            device.addr = Some(addr);
            device.expires_at_millis = default_pair_expiry_millis();
            self.save(&entries)?;
        }
        Ok(())
    }

    fn read_entries(&self) -> Result<BTreeMap<Uuid, PairedDevice>> {
        if !self.path.exists() {
            return Ok(BTreeMap::new());
        }
        if fs::metadata(self.path.as_ref())?.len() > 1024 * 1024 {
            bail!("已连接设备列表过大");
        }
        let bytes = fs::read(self.path.as_ref()).context("读取已连接设备列表失败")?;
        let stored: PairedDevicesFile =
            serde_json::from_slice(&bytes).context("已连接设备列表格式错误")?;
        Ok(stored
            .devices
            .into_iter()
            .map(|device| (device.id, device))
            .collect())
    }

    fn save(&self, entries: &BTreeMap<Uuid, PairedDevice>) -> Result<()> {
        let parent = self.path.parent().context("已连接设备列表路径无效")?;
        fs::create_dir_all(parent).context("创建 ClipIt 配置目录失败")?;
        let stored = PairedDevicesFile {
            devices: entries.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec_pretty(&stored)?;
        if bytes.len() > 1024 * 1024 {
            bail!("已连接设备列表过大");
        }
        write_atomic(&self.path, &bytes).context("保存已连接设备列表失败")
    }
}

impl PairedDevice {
    fn needs_refresh(&self, addr: SocketAddr) -> bool {
        const DAY_MILLIS: u64 = 24 * 60 * 60 * 1_000;
        self.expires_at_millis > unix_millis()
            && (self.addr != Some(addr)
                || self.expires_at_millis.saturating_add(DAY_MILLIS)
                    <= default_pair_expiry_millis())
    }

    pub fn new(id: Uuid, name: String, emoji: String) -> Self {
        Self {
            id,
            name,
            emoji,
            addr: None,
            expires_at_millis: default_pair_expiry_millis(),
        }
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn default_pair_expiry_millis() -> u64 {
    unix_millis().saturating_add(
        PAIRED_DEVICE_RETENTION
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX),
    )
}

fn name_from_hostname(hostname: &str) -> String {
    let name: String = hostname
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE_NAME_CHARS)
        .collect();
    match name.trim() {
        "" => DEFAULT_DEVICE_NAME.into(),
        name => name.to_owned(),
    }
}

fn validate_settings(settings: &Settings) -> Result<()> {
    let name = settings.device_name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_DEVICE_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        bail!("设备名称不能为空、不能包含控制字符，且最多 {MAX_DEVICE_NAME_CHARS} 个字符");
    }
    let emoji = settings.device_emoji.trim();
    if emoji.is_empty() || emoji.chars().count() > 12 || emoji.chars().any(char::is_control) {
        bail!("节点图标不能为空、不能包含控制字符，且最多 12 个字符");
    }
    if settings.transfer_port == 0
        || [
            crate::protocol::DISCOVERY_PORT,
            crate::protocol::TRAY_INSTANCE_PORT,
        ]
        .contains(&settings.transfer_port)
    {
        bail!("传输端口必须为 1-65535，且不能使用 ClipIt 保留端口");
    }
    Ok(())
}

impl TrustedDevices {
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let store = Self {
            path: Arc::new(path),
        };
        store.read_entries()?;
        Ok(store)
    }

    fn read_entries(&self) -> Result<BTreeMap<Uuid, String>> {
        let path = self.path.as_ref();
        Ok(if path.exists() {
            if fs::metadata(path)?.len() > 1024 * 1024 {
                bail!("可信设备列表过大");
            }
            let bytes = fs::read(path).context("读取可信设备列表失败")?;
            let stored: TrustedDevicesFile =
                serde_json::from_slice(&bytes).context("可信设备列表格式错误")?;
            stored
                .devices
                .into_iter()
                .map(|device| (device.id, device.name))
                .collect()
        } else {
            BTreeMap::new()
        })
    }

    pub fn contains(&self, id: Uuid) -> Result<bool> {
        Ok(self.read_entries()?.contains_key(&id))
    }

    pub fn list(&self) -> Result<Vec<TrustedDevice>> {
        Ok(self
            .read_entries()?
            .into_iter()
            .map(|(id, name)| TrustedDevice { id, name })
            .collect())
    }

    pub fn add(&self, device: TrustedDevice) -> Result<()> {
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        entries.insert(device.id, device.name);
        self.save(&entries)
    }

    pub fn remove(&self, id: Uuid) -> Result<bool> {
        let _access = lock_file(&self.path)?;
        let mut entries = self.read_entries()?;
        let removed = entries.remove(&id).is_some();
        if removed {
            self.save(&entries)?;
        }
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize> {
        let _access = lock_file(&self.path)?;
        let count = self.read_entries()?.len();
        if count > 0 {
            self.save(&BTreeMap::new())?;
        }
        Ok(count)
    }

    fn save(&self, entries: &BTreeMap<Uuid, String>) -> Result<()> {
        let parent = self.path.parent().context("可信设备列表路径无效")?;
        fs::create_dir_all(parent).context("创建 ClipIt 配置目录失败")?;
        let stored = TrustedDevicesFile {
            devices: entries
                .iter()
                .map(|(id, name)| TrustedDevice {
                    id: *id,
                    name: name.clone(),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&stored)?;
        if bytes.len() > 1024 * 1024 {
            bail!("可信设备列表过大");
        }
        write_atomic(&self.path, &bytes).context("保存可信设备列表失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_devices_round_trip() {
        let root = std::env::temp_dir().join(format!("clip-it-trust-test-{}", Uuid::new_v4()));
        let path = root.join("trusted-devices.json");
        let store = TrustedDevices::load(path.clone()).unwrap();
        let id = Uuid::new_v4();

        assert!(!store.contains(id).unwrap());
        store
            .add(TrustedDevice {
                id,
                name: "测试设备".into(),
            })
            .unwrap();
        assert!(store.contains(id).unwrap());
        assert_eq!(store.list().unwrap()[0].name, "测试设备");

        let reloaded = TrustedDevices::load(path).unwrap();
        assert!(reloaded.contains(id).unwrap());
        assert!(reloaded.remove(id).unwrap());
        assert!(!store.contains(id).unwrap());
        assert!(!reloaded.remove(id).unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paired_devices_round_trip_and_observe_external_updates() {
        let root = std::env::temp_dir().join(format!("clip-it-pair-test-{}", Uuid::new_v4()));
        let path = root.join("paired-devices.json");
        let first = PairedDevices::load(path.clone()).unwrap();
        let second = PairedDevices::load(path.clone()).unwrap();
        let id = Uuid::new_v4();

        first
            .add(PairedDevice::new(id, "客厅 Mac".into(), "🍎".into()))
            .unwrap();
        assert!(second.list().unwrap().iter().any(|device| device.id == id));
        assert_eq!(second.list().unwrap()[0].emoji, "🍎");

        second.remove(id).unwrap();
        assert!(!first.list().unwrap().iter().any(|device| device.id == id));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paired_devices_expire_after_retention_window() {
        let root = std::env::temp_dir().join(format!("clip-it-expiry-test-{}", Uuid::new_v4()));
        let path = root.join("paired-devices.json");
        let store = PairedDevices::load(path).unwrap();
        let id = Uuid::new_v4();
        store
            .save(&BTreeMap::from([(
                id,
                PairedDevice {
                    id,
                    name: "过期设备".into(),
                    emoji: "⌛".into(),
                    addr: None,
                    expires_at_millis: unix_millis().saturating_sub(1),
                },
            )]))
            .unwrap();

        assert!(store.list().unwrap().is_empty());
        assert!(store.read_entries().unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_reserved_transfer_ports() {
        let settings = Settings {
            transfer_port: 0,
            ..Settings::default()
        };
        assert!(validate_settings(&settings).is_err());
        let settings = Settings {
            transfer_port: crate::protocol::DISCOVERY_PORT,
            ..Settings::default()
        };
        assert!(validate_settings(&settings).is_err());
        let settings = Settings {
            transfer_port: crate::protocol::TRAY_INSTANCE_PORT,
            ..Settings::default()
        };
        assert!(validate_settings(&settings).is_err());
    }

    #[test]
    fn automatic_names_clean_up_hostnames_without_relaxing_custom_name_validation() {
        assert_eq!(name_from_hostname("  办公\nMac  "), "办公Mac");
        assert_eq!(name_from_hostname("\0\t "), "ClipIt Device");
        let long = "a".repeat(49);
        assert_eq!(name_from_hostname(&long), "a".repeat(48));
        for device_name in [long, "办公\nMac".into()] {
            assert!(
                validate_settings(&Settings {
                    device_name,
                    ..Settings::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn validates_custom_node_identity() {
        let settings = Settings {
            device_name: "客厅 Mac".into(),
            device_emoji: "🍎".into(),
            ..Settings::default()
        };
        assert!(validate_settings(&settings).is_ok());

        let settings = Settings {
            device_name: " ".into(),
            ..Settings::default()
        };
        assert!(validate_settings(&settings).is_err());
    }

    #[test]
    fn old_settings_receive_profile_defaults() {
        let settings: Settings = serde_json::from_str(
            r#"{"transfer_port":42490,"receive_policy":"confirm","clipboard_sync":true}"#,
        )
        .unwrap();
        assert!(settings.device_name.is_empty());
        assert_eq!(settings.device_emoji, "📋");
        assert_eq!(settings.sync_feedback, SyncFeedbackMode::Subtle);

        let identity: Identity = serde_json::from_str(
            r#"{"id":"00000000-0000-4000-8000-000000000001","name":"旧电脑","transfer_port":42490}"#,
        )
        .unwrap();
        assert_eq!(identity.name, "旧电脑");
        assert_eq!(identity.emoji, "📋");
    }
}
