use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u16 = 4;
pub const DISCOVERY_MAGIC: &str = "CLIPIT_DISCOVERY_V4";
pub const DISCOVERY_GROUP: &str = "239.255.42.89";
pub const DISCOVERY_PORT: u16 = 42_489;
pub const TRANSFER_PORT: u16 = 42_490;
pub const TRAY_INSTANCE_PORT: u16 = 42_491;
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_PIXELS: u64 = 40_000_000;
pub const MAX_CLIPBOARD_IMAGE_DIMENSION: u32 = 16_384;

pub fn default_device_emoji() -> String {
    "📋".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Request {
    FileTransfer(Manifest),
    FileChunk(FileChunk),
    CompleteTransfer(CompleteTransfer),
    ClipboardText(ClipboardText),
    ClipboardImage(ClipboardImage),
    Ping(Ping),
    Connection(ConnectionUpdate),
    Benchmark(BenchmarkRequest),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Announcement {
    pub magic: String,
    pub version: u16,
    pub id: Uuid,
    pub name: String,
    #[serde(default = "default_device_emoji")]
    pub emoji: String,
    pub transfer_port: u16,
    #[serde(default)]
    pub connected_devices: Vec<Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u16,
    pub sender: SenderIdentity,
    pub intent: TransferIntent,
    pub transfer_id: Uuid,
    pub chunk_size: u32,
    pub files: Vec<FileEntry>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransferIntent {
    Manual,
    Clipboard,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ping {
    pub version: u16,
    pub sender: SenderIdentity,
}

/// Display hint only. Old v4 peers omit it and future platforms use the generic icon.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    MacOS,
    Windows,
    #[default]
    #[serde(other)]
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOS
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pong {
    pub ok: bool,
    pub message: String,
    // Older v4 receivers only return ok and message.
    pub receiver_id: Option<Uuid>,
    pub name: Option<String>,
    pub emoji: Option<String>,
    #[serde(default)]
    pub platform: Platform,
    pub process_id: Option<u32>,
    pub paired: Option<bool>,
    pub clipboard_sync: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionUpdate {
    pub version: u16,
    pub sender: SenderIdentity,
    #[serde(default = "default_device_emoji")]
    pub emoji: String,
    pub connected: bool,
    pub transfer_port: Option<u16>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileChunk {
    pub version: u16,
    pub sender: SenderIdentity,
    pub transfer_id: Uuid,
    pub file_index: u32,
    pub offset: u64,
    pub length: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompleteTransfer {
    pub version: u16,
    pub sender: SenderIdentity,
    pub transfer_id: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipboardText {
    pub version: u16,
    pub sender: SenderIdentity,
    pub event_id: Uuid,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClipboardImage {
    pub version: u16,
    pub sender: SenderIdentity,
    pub event_id: Uuid,
    pub width: u32,
    pub height: u32,
    /// PNG byte length. The raw PNG follows the framed JSON request.
    pub bytes: u64,
    /// Lowercase BLAKE3 hex digest of the raw PNG.
    pub digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchmarkRequest {
    pub version: u16,
    pub sender: SenderIdentity,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SenderIdentity {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileEntry {
    pub relative_path: String,
    pub size: u64,
    pub modified_millis: u64,
    pub kind: EntryKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ChunkRange {
    pub file_index: u32,
    pub offset: u64,
    pub length: u32,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Directory,
    File,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub missing_chunks: Vec<ChunkRange>,
    #[serde(default)]
    pub elapsed_micros: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_is_optional_and_unknown_hints_fall_back_to_generic() {
        for hint in ["", r#", "platform":"unknown-os""#] {
            let json = format!(r#"{{"ok":true,"message":"pong"{hint}}}"#);
            let pong: Pong = serde_json::from_str(&json).unwrap();
            assert_eq!(pong.platform, Platform::Other);
        }
        assert_eq!(
            serde_json::to_string(&Platform::MacOS).unwrap(),
            r#""macos""#
        );
        assert_eq!(
            serde_json::to_string(&Platform::Windows).unwrap(),
            r#""windows""#
        );
    }

    #[test]
    fn clipboard_text_request_round_trips() {
        let request = Request::ClipboardText(ClipboardText {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: Uuid::new_v4(),
                name: "Linux Sender".into(),
            },
            event_id: Uuid::new_v4(),
            text: "你好，ClipIt\ntext".into(),
        });
        let encoded = serde_json::to_vec(&request).unwrap();
        let decoded: Request = serde_json::from_slice(&encoded).unwrap();
        let Request::ClipboardText(decoded) = decoded else {
            panic!("expected clipboard text request");
        };
        assert_eq!(decoded.text, "你好，ClipIt\ntext");
    }

    #[test]
    fn clipboard_image_request_round_trips() {
        let request = Request::ClipboardImage(ClipboardImage {
            version: PROTOCOL_VERSION,
            sender: SenderIdentity {
                id: Uuid::new_v4(),
                name: "Sender".into(),
            },
            event_id: Uuid::new_v4(),
            width: 1920,
            height: 1080,
            bytes: 123_456,
            digest: "a".repeat(64),
        });
        let encoded = serde_json::to_vec(&request).unwrap();
        let decoded: Request = serde_json::from_slice(&encoded).unwrap();
        let Request::ClipboardImage(decoded) = decoded else {
            panic!("expected clipboard image request");
        };
        assert_eq!(decoded.width, 1920);
        assert_eq!(decoded.height, 1080);
        assert_eq!(decoded.bytes, 123_456);
        assert_eq!(decoded.digest.len(), 64);
    }

    #[test]
    fn old_announcement_defaults_to_no_connections() {
        let announcement: Announcement = serde_json::from_str(
            r#"{"magic":"CLIPIT_DISCOVERY_V4","version":4,"id":"00000000-0000-4000-8000-000000000001","name":"旧设备","emoji":"📋","transfer_port":42490}"#,
        )
        .unwrap();
        assert!(announcement.connected_devices.is_empty());
    }
}
