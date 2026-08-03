use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::protocol::TRANSFER_PORT;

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
    pub device_name: String,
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
    /// 跨屏键鼠共享。配置一次即可，之后光标滑到边缘就自动切换。
    #[serde(default)]
    pub kvm: KvmSettings,
}

/// 跨屏键鼠共享的持久化配置。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KvmSettings {
    pub enabled: bool,
    /// 对端设备名。留空表示还没配对端；靠局域网发现按名字解析出地址。
    pub peer_name: String,
    /// 本机哪条边通向对端。
    pub edge: KvmEdgeSetting,
    /// 共享口令。M5 配对落地前的临时手段，两端必须一致。
    pub secret: String,
    /// 贴边后还要继续朝外推多少像素才切换。设为 1 即「碰到边缘立刻切」。
    pub switch_threshold: i32,
}

impl Default for KvmSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            peer_name: String::new(),
            edge: KvmEdgeSetting::Right,
            secret: String::new(),
            switch_threshold: 24,
        }
    }
}

impl KvmSettings {
    /// 配置是否完整到可以启动会话。
    pub fn is_ready(&self) -> bool {
        self.enabled && !self.peer_name.trim().is_empty() && !self.secret.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum KvmEdgeSetting {
    Left,
    #[default]
    Right,
    Top,
    Bottom,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            device_name: "ClipIt Device".into(),
            device_emoji: crate::protocol::default_device_emoji(),
            transfer_port: TRANSFER_PORT,
            receive_policy: ReceivePolicy::Confirm,
            clipboard_sync: true,
            kvm: KvmSettings::default(),
        }
    }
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
    entries: Arc<Mutex<BTreeMap<Uuid, String>>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: Uuid,
    pub name: String,
    #[serde(default = "crate::protocol::default_device_emoji")]
    pub emoji: String,
    #[serde(default)]
    expires_at_millis: u64,
}

#[derive(Clone, Debug)]
pub struct PairedDevices {
    path: Arc<PathBuf>,
    access: Arc<Mutex<()>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PairedDevicesFile {
    devices: Vec<PairedDevice>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustedDevicesFile {
    devices: Vec<TrustedDevice>,
}

impl AppConfig {
    pub fn load_or_create() -> Result<Self> {
        let config_dir = std::env::var_os("CLIP_IT_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::config_dir().map(|path| path.join("clip-it")))
            .context("无法确定用户配置目录")?;
        let identity_path = config_dir.join("identity.json");

        let mut identity = if identity_path.exists() {
            let bytes = fs::read(&identity_path).context("读取 ClipIt 身份配置失败")?;
            serde_json::from_slice(&bytes).context("ClipIt 身份配置格式错误")?
        } else {
            fs::create_dir_all(&config_dir).context("创建 ClipIt 配置目录失败")?;
            let name = hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .trim()
                .to_owned();
            let identity = Identity {
                id: Uuid::new_v4(),
                name: if name.is_empty() {
                    "ClipIt Device".into()
                } else {
                    name
                },
                emoji: crate::protocol::default_device_emoji(),
                transfer_port: TRANSFER_PORT,
            };
            fs::write(&identity_path, serde_json::to_vec_pretty(&identity)?)
                .context("保存 ClipIt 身份配置失败")?;
            identity
        };

        let settings_path = config_dir.join("settings.json");
        let mut settings = if settings_path.exists() {
            let bytes = fs::read(&settings_path).context("读取 ClipIt 设置失败")?;
            serde_json::from_slice::<Settings>(&bytes).context("ClipIt 设置格式错误")?
        } else {
            Settings {
                device_name: identity.name.clone(),
                device_emoji: identity.emoji.clone(),
                transfer_port: identity.transfer_port,
                ..Settings::default()
            }
        };
        if settings.device_name.trim().is_empty() {
            settings.device_name = identity.name.clone();
        }
        validate_settings(&settings)?;
        identity.name.clone_from(&settings.device_name);
        identity.emoji.clone_from(&settings.device_emoji);
        identity.transfer_port = settings.transfer_port;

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
            device_name: identity.name.clone(),
            identity,
            download_dir,
            settings,
            trusted_devices,
            paired_devices,
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        SocketAddr::new(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            self.identity.transfer_port,
        )
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        validate_settings(settings)?;
        fs::create_dir_all(&self.config_dir).context("创建 ClipIt 配置目录失败")?;
        fs::write(
            self.config_dir.join("settings.json"),
            serde_json::to_vec_pretty(settings)?,
        )
        .context("保存 ClipIt 设置失败")
    }
}

impl PairedDevices {
    pub(crate) fn load(path: PathBuf) -> Result<Self> {
        let store = Self {
            path: Arc::new(path),
            access: Arc::new(Mutex::new(())),
        };
        store.read_entries()?;
        Ok(store)
    }

    pub fn list(&self) -> Result<Vec<PairedDevice>> {
        let _access = self
            .access
            .lock()
            .map_err(|_| anyhow::anyhow!("已连接设备列表锁已损坏"))?;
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
        let _access = self
            .access
            .lock()
            .map_err(|_| anyhow::anyhow!("已连接设备列表锁已损坏"))?;
        let mut entries = self.read_entries()?;
        device.expires_at_millis = default_pair_expiry_millis();
        entries.insert(device.id, device);
        self.save(&entries)
    }

    pub fn remove(&self, id: Uuid) -> Result<bool> {
        let _access = self
            .access
            .lock()
            .map_err(|_| anyhow::anyhow!("已连接设备列表锁已损坏"))?;
        let mut entries = self.read_entries()?;
        let removed = entries.remove(&id).is_some();
        if removed {
            self.save(&entries)?;
        }
        Ok(removed)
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
        fs::write(self.path.as_ref(), bytes).context("保存已连接设备列表失败")
    }
}

impl PairedDevice {
    pub fn new(id: Uuid, name: String, emoji: String) -> Self {
        Self {
            id,
            name,
            emoji,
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

fn validate_settings(settings: &Settings) -> Result<()> {
    let name = settings.device_name.trim();
    if name.is_empty() || name.chars().count() > 48 || name.chars().any(char::is_control) {
        bail!("设备名称不能为空、不能包含控制字符，且最多 48 个字符");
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
    validate_kvm(&settings.kvm)?;
    Ok(())
}

fn validate_kvm(kvm: &KvmSettings) -> Result<()> {
    let peer = kvm.peer_name.trim();
    if peer.chars().count() > 48 || peer.chars().any(char::is_control) {
        bail!("跨屏对端名称最多 48 个字符，且不能包含控制字符");
    }
    if kvm.secret.chars().count() > 128 || kvm.secret.chars().any(char::is_control) {
        bail!("跨屏共享口令最多 128 个字符，且不能包含控制字符");
    }
    if !(1..=1000).contains(&kvm.switch_threshold) {
        bail!("跨屏切换阈值必须为 1-1000 像素");
    }
    if kvm.enabled && peer.is_empty() {
        bail!("启用跨屏共享前必须先指定对端设备名");
    }
    if kvm.enabled && kvm.secret.is_empty() {
        bail!("启用跨屏共享前必须先设置共享口令");
    }
    Ok(())
}

impl TrustedDevices {
    fn load(path: PathBuf) -> Result<Self> {
        let entries = if path.exists() {
            if fs::metadata(&path)?.len() > 1024 * 1024 {
                bail!("可信设备列表过大");
            }
            let bytes = fs::read(&path).context("读取可信设备列表失败")?;
            let stored: TrustedDevicesFile =
                serde_json::from_slice(&bytes).context("可信设备列表格式错误")?;
            stored
                .devices
                .into_iter()
                .map(|device| (device.id, device.name))
                .collect()
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            path: Arc::new(path),
            entries: Arc::new(Mutex::new(entries)),
        })
    }

    pub fn contains(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("可信设备列表锁已损坏"))?
            .contains_key(&id))
    }

    pub fn list(&self) -> Result<Vec<TrustedDevice>> {
        Ok(self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("可信设备列表锁已损坏"))?
            .iter()
            .map(|(id, name)| TrustedDevice {
                id: *id,
                name: name.clone(),
            })
            .collect())
    }

    pub fn add(&self, device: TrustedDevice) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("可信设备列表锁已损坏"))?;
        let mut updated = entries.clone();
        updated.insert(device.id, device.name);
        self.save(&updated)?;
        *entries = updated;
        Ok(())
    }

    pub fn remove(&self, id: Uuid) -> Result<bool> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("可信设备列表锁已损坏"))?;
        let mut updated = entries.clone();
        let removed = updated.remove(&id).is_some();
        if removed {
            self.save(&updated)?;
            *entries = updated;
        }
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("可信设备列表锁已损坏"))?;
        let count = entries.len();
        if count > 0 {
            self.save(&BTreeMap::new())?;
            entries.clear();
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
        fs::write(self.path.as_ref(), bytes).context("保存可信设备列表失败")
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

        let identity: Identity = serde_json::from_str(
            r#"{"id":"00000000-0000-4000-8000-000000000001","name":"旧电脑","transfer_port":42490}"#,
        )
        .unwrap();
        assert_eq!(identity.name, "旧电脑");
        assert_eq!(identity.emoji, "📋");
    }
}
