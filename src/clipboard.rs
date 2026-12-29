use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::Result;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
use anyhow::bail;

use crate::{config::AppConfig, feedback::FeedbackReporter};

const STAGED_IMAGE_PREFIX: &str = "clipit-image-";
const STAGED_IMAGE_RETENTION: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageApplyMode {
    NativeImage,
    FileFallback,
}

pub fn staged_image_dir() -> PathBuf {
    std::env::temp_dir().join("clip-it-clipboard")
}

pub fn received_image_cache_dir() -> PathBuf {
    staged_image_dir().join("incoming")
}

pub fn prune_staged_images() {
    prune_staged_images_in(
        &staged_image_dir(),
        SystemTime::now(),
        STAGED_IMAGE_RETENTION,
    );
}

fn prune_staged_images_in(dir: &Path, now: SystemTime, retention: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_staged = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(STAGED_IMAGE_PREFIX));
        if !is_staged {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && let Ok(modified) = meta.modified()
            && now
                .duration_since(modified)
                .is_ok_and(|age| age > retention)
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn is_staged_clipboard_image(paths: &[PathBuf]) -> bool {
    paths.len() == 1
        && paths[0]
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(STAGED_IMAGE_PREFIX))
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
mod desktop {
    use std::{
        collections::{HashSet, VecDeque},
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, Instant, SystemTime},
    };

    use anyhow::{Context, Result};
    use base64::Engine as _;
    use clipboard_rs::{
        Clipboard, ClipboardContext, ClipboardHandler, ClipboardWatcher, ClipboardWatcherContext,
        ContentFormat, RustImageData, common::RustImage,
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use crate::{
        config::AppConfig,
        discovery::{Discovery, PairedPeerEvent},
        feedback::{FeedbackReporter, SyncDirection, SyncItemKind},
        protocol::{MAX_CLIPBOARD_TEXT_BYTES, TransferIntent},
        transfer::{backoff_delay, send_clipboard_text, send_paths_with_intent},
    };

    use super::{
        ClipboardBridge, ImageApplyMode, STAGED_IMAGE_PREFIX, STAGED_IMAGE_RETENTION,
        prune_staged_images_in, staged_image_dir,
    };

    const DUPLICATE_WINDOW: Duration = Duration::from_millis(800);
    const REMOTE_SUPPRESSION_WINDOW: Duration = Duration::from_secs(5);
    const MAX_RECENT_FINGERPRINTS: usize = 128;
    const SYNC_RETRY_BASE: Duration = Duration::from_secs(1);
    const SYNC_RETRY_MAX: Duration = Duration::from_secs(16);
    const SYNC_RETRY_TTL: Duration = Duration::from_secs(30);
    const SYNC_MAX_ATTEMPTS: u32 = 5;
    const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;
    // Uncompressed high-DPI / Retina / 4K-5K TIFF or DIB buffers can exceed 32 MiB
    // before PNG compression (e.g. 5120x2880 RGBA is ~56 MiB raw, ~2-5 MiB as PNG).
    const MAX_RAW_CLIPBOARD_IMAGE_BYTES: usize = 256 * 1024 * 1024;
    const CAPTURE_RETRY_DELAY: Duration = Duration::from_millis(40);
    const CAPTURE_RETRY_BACKOFF_STEPS: &[u32] = &[1, 2, 3, 4, 6, 8];
    const EMPTY_RETRY_ATTEMPTS: usize = 2;
    const APPLY_RETRY_ATTEMPTS: usize = 3;
    const APPLY_RETRY_DELAY: Duration = Duration::from_millis(50);

    const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

    struct PendingSync {
        event: LocalClipboardEvent,
        delivered: HashSet<Uuid>,
        attempt: u32,
        created_at: Instant,
        next_retry_at: Instant,
    }

    impl PendingSync {
        fn new(event: LocalClipboardEvent, now: Instant) -> Self {
            Self {
                event,
                delivered: HashSet::new(),
                attempt: 0,
                created_at: now,
                next_retry_at: now,
            }
        }

        fn schedule_next(&mut self, paired_ids: &HashSet<Uuid>, now: Instant) -> bool {
            if paired_ids.is_empty() || paired_ids.iter().all(|id| self.delivered.contains(id)) {
                return false;
            }
            if self.attempt + 1 >= SYNC_MAX_ATTEMPTS
                || now.saturating_duration_since(self.created_at) >= SYNC_RETRY_TTL
            {
                return false;
            }
            let delay = backoff_delay(self.attempt, SYNC_RETRY_BASE, SYNC_RETRY_MAX);
            self.attempt = self.attempt.saturating_add(1);
            self.next_retry_at = now + delay;
            true
        }
    }

    fn is_permanent_rejection(error: &anyhow::Error) -> bool {
        let message = format!("{error:#}");
        message.contains("接收端拒绝")
    }

    #[derive(Default)]
    pub(super) struct ClipboardState {
        recent_local: VecDeque<([u8; 32], Instant)>,
        recent_remote: VecDeque<([u8; 32], Instant)>,
    }

    #[derive(Clone, Debug)]
    enum LocalClipboardEvent {
        Text {
            event_id: Uuid,
            text: String,
        },
        Image {
            path: PathBuf,
        },
        Files {
            paths: Vec<PathBuf>,
        },
        CaptureFailed {
            item_kind: SyncItemKind,
            reason: String,
        },
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct CapturedImage {
        bytes: Vec<u8>,
        extension: &'static str,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum CapturedPayload {
        Files(Vec<PathBuf>),
        Image(CapturedImage),
        Text(String),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum CaptureReadResult {
        Captured(CapturedPayload),
        Empty,
        TransientFailure {
            advertised_image: bool,
        },
        Error {
            item_kind: SyncItemKind,
            reason: String,
        },
    }

    trait ClipboardReader {
        fn available_formats(&self) -> Vec<String>;
        fn has(&self, format: ContentFormat) -> bool;
        fn get_files(&self) -> Option<Vec<String>>;
        fn get_text(&self) -> Option<String>;
        fn get_html(&self) -> Option<String>;
        fn get_image_png(&self) -> Option<Vec<u8>>;
        fn get_buffer(&self, format: &str) -> Option<Vec<u8>>;
    }

    impl ClipboardReader for ClipboardContext {
        fn available_formats(&self) -> Vec<String> {
            Clipboard::available_formats(self).unwrap_or_default()
        }

        fn has(&self, format: ContentFormat) -> bool {
            #[cfg(target_os = "windows")]
            if matches!(format, ContentFormat::Image) {
                return Clipboard::has(self, ContentFormat::Image)
                    || windows_has_standard_image_format();
            }
            Clipboard::has(self, format)
        }

        fn get_files(&self) -> Option<Vec<String>> {
            Clipboard::get_files(self).ok()
        }

        fn get_text(&self) -> Option<String> {
            Clipboard::get_text(self).ok()
        }

        fn get_html(&self) -> Option<String> {
            Clipboard::get_html(self).ok()
        }

        fn get_image_png(&self) -> Option<Vec<u8>> {
            if let Ok(image) = Clipboard::get_image(self)
                && !image.is_empty()
                && let Ok(png) = image.to_png()
            {
                let bytes = png.get_bytes();
                if !bytes.is_empty() {
                    return Some(bytes.to_vec());
                }
            }
            #[cfg(target_os = "windows")]
            if let Some(bytes) = windows_read_standard_image_png() {
                return Some(bytes);
            }
            None
        }

        fn get_buffer(&self, format: &str) -> Option<Vec<u8>> {
            Clipboard::get_buffer(self, format).ok()
        }
    }

    struct Handler {
        context: ClipboardContext,
        state: Arc<Mutex<ClipboardState>>,
        sender: mpsc::UnboundedSender<LocalClipboardEvent>,
    }

    impl ClipboardHandler for Handler {
        fn on_clipboard_change(&mut self) {
            match capture_with_retries(&self.context, CAPTURE_RETRY_DELAY) {
                CaptureReadResult::Captured(CapturedPayload::Files(paths)) => {
                    let fingerprint = files_fingerprint(&paths);
                    if should_skip(&self.state, fingerprint) {
                        return;
                    }
                    let _ = self.sender.send(LocalClipboardEvent::Files { paths });
                }
                CaptureReadResult::Captured(CapturedPayload::Image(image)) => {
                    let fingerprint = image_fingerprint(&image.bytes);
                    if should_skip(&self.state, fingerprint) {
                        return;
                    }
                    match stage_clipboard_image(&image) {
                        Ok(path) => {
                            let _ = self.sender.send(LocalClipboardEvent::Image { path });
                        }
                        Err(error) => {
                            eprintln!("缓存剪贴板图片失败: {error:#}");
                            let _ = self.sender.send(LocalClipboardEvent::CaptureFailed {
                                item_kind: SyncItemKind::Image,
                                reason: "捕获图片失败：写入临时文件出错".into(),
                            });
                        }
                    }
                }
                CaptureReadResult::Captured(CapturedPayload::Text(text)) => {
                    let fingerprint = text_fingerprint(&text);
                    if should_skip(&self.state, fingerprint) {
                        return;
                    }
                    let _ = self.sender.send(LocalClipboardEvent::Text {
                        event_id: Uuid::new_v4(),
                        text,
                    });
                }
                CaptureReadResult::Error { item_kind, reason } => {
                    let _ = self
                        .sender
                        .send(LocalClipboardEvent::CaptureFailed { item_kind, reason });
                }
                CaptureReadResult::Empty | CaptureReadResult::TransientFailure { .. } => {}
            }
        }
    }

    fn capture_with_retries(
        reader: &dyn ClipboardReader,
        retry_delay: Duration,
    ) -> CaptureReadResult {
        let max_attempts = CAPTURE_RETRY_BACKOFF_STEPS.len() + 1;
        let mut empty_retries = 0_usize;

        for attempt in 0..max_attempts {
            match capture_from_reader(reader) {
                CaptureReadResult::TransientFailure { advertised_image } => {
                    if let Some(&multiplier) = CAPTURE_RETRY_BACKOFF_STEPS.get(attempt) {
                        if !retry_delay.is_zero() {
                            std::thread::sleep(retry_delay.saturating_mul(multiplier));
                        }
                        continue;
                    }
                    if advertised_image {
                        let formats = reader.available_formats();
                        eprintln!(
                            "捕获剪贴板图片失败（已重试 {max_attempts} 次），可用格式: {formats:?}"
                        );
                        return CaptureReadResult::Error {
                            item_kind: SyncItemKind::Image,
                            reason: "捕获图片失败：未能读取剪贴板图像数据".into(),
                        };
                    }
                    return CaptureReadResult::Empty;
                }
                CaptureReadResult::Empty => {
                    if empty_retries < EMPTY_RETRY_ATTEMPTS
                        && let Some(&multiplier) = CAPTURE_RETRY_BACKOFF_STEPS.get(attempt)
                    {
                        empty_retries += 1;
                        if !retry_delay.is_zero() {
                            std::thread::sleep(retry_delay.saturating_mul(multiplier));
                        }
                        continue;
                    }
                    return CaptureReadResult::Empty;
                }
                other => return other,
            }
        }
        CaptureReadResult::Empty
    }

    fn capture_from_reader(reader: &dyn ClipboardReader) -> CaptureReadResult {
        // 1. Existing local files always take precedence (e.g. Finder/Explorer/Nautilus
        //    also attach icon thumbnails or filename text alongside file lists).
        //    If `Files` yields no existing local paths (e.g. browser `text/uri-list`
        //    containing an https:// URL), fall through instead of dropping the copy.
        let mut files_read_failed = false;
        if reader.has(ContentFormat::Files) {
            match reader.get_files() {
                Some(raw_files) => {
                    let paths = raw_files
                        .into_iter()
                        .filter_map(clipboard_path)
                        .filter(|path| path.exists())
                        .collect::<Vec<_>>();
                    if !paths.is_empty() {
                        return CaptureReadResult::Captured(CapturedPayload::Files(paths));
                    }
                }
                None => {
                    files_read_failed = true;
                }
            }
        }

        let formats = reader.available_formats();
        let has_native_image = reader.has(ContentFormat::Image) || has_image_format(&formats);
        let has_rtf = reader.has(ContentFormat::Rtf);
        let has_text = reader.has(ContentFormat::Text);
        let plain_text = if has_text {
            reader.get_text().filter(|text| !text.is_empty())
        } else {
            None
        };
        let html = if reader.has(ContentFormat::Html) {
            reader.get_html().filter(|value| !value.is_empty())
        } else {
            None
        };

        // 2. Native images (Chrome/Safari/Firefox/Edge "Copy Image", screenshots, etc.)
        //    take precedence over companion HTML/URL/alt-text, while preserving rich
        //    text/spreadsheet copies (e.g. Excel/Word with RTF + text + preview bitmap).
        if has_native_image
            && should_prefer_image_over_text(plain_text.as_deref(), html.as_deref(), has_rtf)
        {
            match extract_native_image(reader, &formats) {
                Ok(Some(image)) => {
                    return CaptureReadResult::Captured(CapturedPayload::Image(image));
                }
                Ok(None) => {}
                Err(reason) => {
                    return CaptureReadResult::Error {
                        item_kind: SyncItemKind::Image,
                        reason,
                    };
                }
            }
            if let Some(html_str) = html.as_deref() {
                match extract_html_image(html_str) {
                    Ok(Some(image)) => {
                        return CaptureReadResult::Captured(CapturedPayload::Image(image));
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        return CaptureReadResult::Error {
                            item_kind: SyncItemKind::Image,
                            reason,
                        };
                    }
                }
            }
            return CaptureReadResult::TransientFailure {
                advertised_image: true,
            };
        }

        // 3. HTML-only embedded data:image/... URI or local file:// <img src> fallback
        //    (e.g. web apps or chat/screenshot tools writing HTML referencing a temp image).
        if let Some(html_str) = html.as_deref()
            && !has_rtf
            && plain_text.as_deref().is_none_or(|t| {
                let trimmed = t.trim();
                trimmed.is_empty()
                    || is_data_image_uri(trimmed)
                    || is_url_or_image_filename(trimmed)
                    || html_looks_image_only(html_str)
            })
        {
            match extract_html_image(html_str) {
                Ok(Some(image)) => {
                    return CaptureReadResult::Captured(CapturedPayload::Image(image));
                }
                Ok(None) => {}
                Err(reason) => {
                    return CaptureReadResult::Error {
                        item_kind: SyncItemKind::Image,
                        reason,
                    };
                }
            }
        }

        // 4. Plain text.
        if let Some(text) = plain_text {
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return CaptureReadResult::Error {
                    item_kind: SyncItemKind::Text,
                    reason: "文本超过 1 MiB 同步限制".into(),
                };
            }
            return CaptureReadResult::Captured(CapturedPayload::Text(text));
        }

        if has_text || files_read_failed {
            return CaptureReadResult::TransientFailure {
                advertised_image: false,
            };
        }

        CaptureReadResult::Empty
    }

    fn should_prefer_image_over_text(
        plain_text: Option<&str>,
        html: Option<&str>,
        has_rtf: bool,
    ) -> bool {
        let Some(text) = plain_text else {
            return true;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() || is_url_or_image_filename(trimmed) {
            return true;
        }
        if !has_rtf && html.is_some_and(html_looks_image_only) {
            return true;
        }
        false
    }

    fn is_data_image_uri(value: &str) -> bool {
        value.len() >= 11 && value[..11].eq_ignore_ascii_case("data:image/")
    }

    fn is_recognized_image_extension(ext: &str) -> bool {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "tif"
                | "tiff"
                | "svg"
                | "avif"
                | "heic"
        )
    }

    fn is_url_or_image_filename(value: &str) -> bool {
        if value.contains('\n') || value.contains('\r') || value.contains('\t') {
            return false;
        }
        let lower = value.to_ascii_lowercase();
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("data:image/")
            || lower.starts_with("blob:")
            || lower.starts_with("file://")
        {
            return true;
        }
        let Some(ext) = Path::new(&lower).extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        if !is_recognized_image_extension(ext) {
            return false;
        }
        if !value.contains(' ') {
            return true;
        }
        // Screenshot tools (macOS Screenshot, CleanShot, PixPin, WeChat, etc.) often attach
        // single-line filenames or local paths containing spaces, e.g.
        // "Screenshot 2026-12-28 at 23.04.26.png" or "C:\Users\...\WeChat Files\...\shot.png".
        if value.len() > 260 {
            return false;
        }
        let looks_like_path = value.starts_with('/')
            || value.starts_with("\\\\")
            || value.starts_with("~/")
            || (value.len() >= 3
                && value.as_bytes()[0].is_ascii_alphabetic()
                && value.as_bytes()[1] == b':'
                && matches!(value.as_bytes()[2], b'\\' | b'/'));
        if looks_like_path {
            return true;
        }
        // Reject prose sentences that happen to end with an image filename.
        !value.contains(", ")
            && !value.contains("; ")
            && !value.contains(": ")
            && !value.contains('?')
            && !value.contains('!')
            && !value.contains('，')
            && !value.contains('。')
            && !value.contains('；')
    }

    fn strip_html_block_case_insensitive(input: &str, open_tag: &str, close_tag: &str) -> String {
        let mut result = String::with_capacity(input.len());
        let lower = input.to_ascii_lowercase();
        let mut cursor = 0;
        while cursor < input.len() {
            let Some(rel_start) = lower[cursor..].find(open_tag) else {
                result.push_str(&input[cursor..]);
                break;
            };
            let start = cursor + rel_start;
            result.push_str(&input[cursor..start]);
            let search_from = start + open_tag.len();
            if let Some(rel_end) = lower[search_from..].find(close_tag) {
                cursor = search_from + rel_end + close_tag.len();
            } else {
                break;
            }
        }
        result
    }

    fn html_looks_image_only(html: &str) -> bool {
        let lower = html.to_ascii_lowercase();
        let body = if let Some(start_marker) = lower.find("<!--startfragment-->") {
            let start = start_marker + "<!--startfragment-->".len();
            match lower[start..].find("<!--endfragment-->") {
                Some(end_rel) => &html[start..start + end_rel],
                None => &html[start..],
            }
        } else if let Some(first_tag) = html.find('<') {
            &html[first_tag..]
        } else {
            return false;
        };
        if !body.to_ascii_lowercase().contains("<img") {
            return false;
        }
        let cleaned = strip_html_block_case_insensitive(body, "<!--", "-->");
        let cleaned = strip_html_block_case_insensitive(&cleaned, "<head", "</head>");
        let cleaned = strip_html_block_case_insensitive(&cleaned, "<style", "</style>");
        let cleaned = strip_html_block_case_insensitive(&cleaned, "<script", "</script>");
        let cleaned = strip_html_block_case_insensitive(&cleaned, "<title", "</title>");
        let mut visible = String::new();
        let mut in_tag = false;
        for ch in cleaned.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => visible.push(ch),
                _ => {}
            }
        }
        let visible = visible
            .replace("&nbsp;", " ")
            .replace("&#160;", " ")
            .replace('\u{00a0}', " ");
        visible.trim().is_empty()
    }

    fn image_format_rank_and_ext(format: &str) -> Option<(u8, &'static str)> {
        let normalized = format
            .trim()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match normalized.as_str() {
            "image/png" | "png" | "public.png" | "pngf" => Some((0, "png")),
            "image/jpeg" | "image/jpg" | "jfif" | "public.jpeg" | "jpeg" | "jpg" => {
                Some((1, "jpg"))
            }
            "image/webp" | "org.webmproject.webp" => Some((2, "webp")),
            "image/gif" | "gif" | "com.compuserve.gif" => Some((3, "gif")),
            "image/bmp" | "image/x-ms-bmp" | "com.microsoft.bmp" | "bmp" => Some((4, "bmp")),
            "image/tiff" | "public.tiff" | "tiff" | "next tiff v4.0 pasteboard type" => {
                Some((5, "tiff"))
            }
            "image/svg+xml" => Some((6, "svg")),
            "image/avif" | "public.avif" => Some((7, "avif")),
            "image/heic" | "public.heic" => Some((8, "heic")),
            "cf_dib" | "cf_dibv5" | "deviceindependentbitmap" | "deviceindependentbitmapv5" => {
                Some((9, "bmp"))
            }
            _ => None,
        }
    }

    fn has_image_format(formats: &[String]) -> bool {
        formats
            .iter()
            .any(|fmt| image_format_rank_and_ext(fmt).is_some())
    }

    fn prioritized_image_formats(formats: &[String]) -> Vec<(&str, &'static str)> {
        let mut ranked: Vec<(u8, &str, &'static str)> = formats
            .iter()
            .filter_map(|fmt| {
                image_format_rank_and_ext(fmt).map(|(rank, ext)| (rank, fmt.as_str(), ext))
            })
            .collect();
        ranked.sort_by_key(|(rank, _, _)| *rank);
        ranked.into_iter().map(|(_, fmt, ext)| (fmt, ext)).collect()
    }

    fn extract_native_image(
        reader: &dyn ClipboardReader,
        formats: &[String],
    ) -> std::result::Result<Option<CapturedImage>, String> {
        if let Some(png_bytes) = reader.get_image_png()
            && !png_bytes.is_empty()
        {
            if png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return Err("图片超过 32 MiB 同步限制".into());
            }
            return Ok(Some(CapturedImage {
                bytes: png_bytes,
                extension: "png",
            }));
        }

        for (format_name, default_ext) in prioritized_image_formats(formats) {
            let Some(raw) = reader.get_buffer(format_name) else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            if raw.len() > MAX_RAW_CLIPBOARD_IMAGE_BYTES {
                return Err("图片超过 32 MiB 同步限制".into());
            }
            if let Some(image) = normalize_image_bytes(raw, default_ext)? {
                return Ok(Some(image));
            }
        }

        Ok(None)
    }

    /// Wraps a headerless Windows `CF_DIB` or `CF_DIBV5` buffer in a 14-byte
    /// `BITMAPFILEHEADER` so standard BMP decoders can parse it reliably.
    fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
        if dib.len() < 12 {
            return None;
        }
        if dib.starts_with(b"BM") {
            return Some(dib.to_vec());
        }
        let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
        if header_size < 12 || header_size > dib.len() {
            return None;
        }
        let (extra_masks_size, palette_size) = if header_size == 12 {
            let bit_count = u16::from_le_bytes(dib[10..12].try_into().ok()?);
            let palette = if bit_count <= 8 {
                (1_usize << bit_count).checked_mul(3)?
            } else {
                0
            };
            (0_usize, palette)
        } else if header_size >= 40 {
            let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
            let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
            let clr_used = u32::from_le_bytes(dib[32..36].try_into().ok()?) as usize;
            let extra_masks = if header_size == 40 {
                match compression {
                    3 => 12, // BI_BITFIELDS (R, G, B masks)
                    6 => 16, // BI_ALPHABITFIELDS (R, G, B, A masks)
                    _ => 0,
                }
            } else {
                0
            };
            let palette_entries = if clr_used > 0 {
                clr_used
            } else if bit_count <= 8 {
                1_usize << bit_count
            } else {
                0
            };
            let palette = palette_entries.checked_mul(4)?;
            (extra_masks, palette)
        } else {
            return None;
        };

        let file_header_len = 14_usize;
        let total_size = file_header_len.checked_add(dib.len())?;
        let pixel_offset = file_header_len
            .checked_add(header_size)?
            .checked_add(extra_masks_size)?
            .checked_add(palette_size)?;
        if pixel_offset > total_size {
            return None;
        }
        let bf_size = u32::try_from(total_size).ok()?;
        let bf_off_bits = u32::try_from(pixel_offset).ok()?;

        let mut bmp = Vec::with_capacity(total_size);
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&bf_size.to_le_bytes());
        bmp.extend_from_slice(&0_u32.to_le_bytes());
        bmp.extend_from_slice(&bf_off_bits.to_le_bytes());
        bmp.extend_from_slice(dib);
        Some(bmp)
    }

    fn normalize_image_bytes(
        raw: Vec<u8>,
        default_ext: &'static str,
    ) -> std::result::Result<Option<CapturedImage>, String> {
        if raw.starts_with(PNG_SIGNATURE) {
            if raw.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return Err("图片超过 32 MiB 同步限制".into());
            }
            return Ok(Some(CapturedImage {
                bytes: raw,
                extension: "png",
            }));
        }
        let candidate_bmp = if default_ext == "bmp" && !raw.starts_with(b"BM") {
            dib_to_bmp(&raw)
        } else {
            None
        };
        let decode_slice = candidate_bmp.as_deref().unwrap_or(&raw);
        if let Ok(decoded) = RustImageData::from_bytes(decode_slice)
            && !decoded.is_empty()
            && let Ok(png) = decoded.to_png()
        {
            let bytes = png.get_bytes().to_vec();
            if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return Err("图片超过 32 MiB 同步限制".into());
            }
            if !bytes.is_empty() {
                return Ok(Some(CapturedImage {
                    bytes,
                    extension: "png",
                }));
            }
        }
        let encoded = candidate_bmp.unwrap_or(raw);
        if is_recognized_encoded_image(&encoded, default_ext) {
            if encoded.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return Err("图片超过 32 MiB 同步限制".into());
            }
            return Ok(Some(CapturedImage {
                bytes: encoded,
                extension: default_ext,
            }));
        }
        Ok(None)
    }

    fn is_recognized_encoded_image(bytes: &[u8], ext: &str) -> bool {
        match ext {
            "png" => bytes.starts_with(PNG_SIGNATURE),
            "jpg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
            "webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
            "bmp" => bytes.starts_with(b"BM"),
            "tiff" => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
            "svg" => std::str::from_utf8(bytes)
                .ok()
                .is_some_and(|text| text.to_ascii_lowercase().contains("<svg")),
            "avif" | "heic" => bytes.len() >= 12 && &bytes[4..8] == b"ftyp",
            _ => false,
        }
    }

    fn extract_html_image(html: &str) -> std::result::Result<Option<CapturedImage>, String> {
        if let Some(image) = extract_data_uri_image(html)? {
            return Ok(Some(image));
        }
        extract_html_file_uri_image(html)
    }

    fn extract_html_file_uri_image(
        html: &str,
    ) -> std::result::Result<Option<CapturedImage>, String> {
        let lower = html.to_ascii_lowercase();
        if !lower.contains("<img") {
            return Ok(None);
        }
        let Some(start) = lower.find("file://") else {
            return Ok(None);
        };
        let rest = &html[start..];
        let uri_end = rest
            .find(['"', '\'', '>', '\r', '\n'])
            .unwrap_or(rest.len());
        let uri = rest[..uri_end].trim();
        let Some(path) = clipboard_path(uri.to_owned()) else {
            return Ok(None);
        };
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Ok(None);
        };
        if !is_recognized_image_extension(ext) || !path.is_file() {
            return Ok(None);
        }
        let Ok(meta) = fs::metadata(&path) else {
            return Ok(None);
        };
        if meta.len() == 0 {
            return Ok(None);
        }
        if meta.len() > MAX_RAW_CLIPBOARD_IMAGE_BYTES as u64 {
            return Err("图片超过 32 MiB 同步限制".into());
        }
        let Ok(raw) = fs::read(&path) else {
            return Ok(None);
        };
        let default_ext = match ext.to_ascii_lowercase().as_str() {
            "png" => "png",
            "jpg" | "jpeg" => "jpg",
            "webp" => "webp",
            "gif" => "gif",
            "bmp" => "bmp",
            "tif" | "tiff" => "tiff",
            "svg" => "svg",
            "avif" => "avif",
            "heic" => "heic",
            _ => return Ok(None),
        };
        normalize_image_bytes(raw, default_ext)
    }

    fn extract_data_uri_image(html: &str) -> std::result::Result<Option<CapturedImage>, String> {
        let lower = html.to_ascii_lowercase();
        let Some(start) = lower.find("data:image/") else {
            return Ok(None);
        };
        let rest = &html[start..];
        let uri_end = rest
            .find(['"', '\'', '>', ' ', '\t', '\r', '\n'])
            .unwrap_or(rest.len());
        let uri = &rest[..uri_end];
        let Some((header, payload)) = uri.split_once(',') else {
            return Ok(None);
        };
        let header_lower = header.to_ascii_lowercase();
        if !header_lower.ends_with(";base64") {
            return Ok(None);
        }
        let mime = header_lower
            .strip_prefix("data:")
            .and_then(|s| s.strip_suffix(";base64"))
            .unwrap_or_default();
        let Some((_, default_ext)) = image_format_rank_and_ext(mime) else {
            return Ok(None);
        };
        let cleaned: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if cleaned.is_empty() {
            return Ok(None);
        }
        if cleaned.len() > MAX_CLIPBOARD_IMAGE_BYTES / 3 * 4 + 4 {
            return Err("图片超过 32 MiB 同步限制".into());
        }
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&cleaned) else {
            return Ok(None);
        };
        if raw.is_empty() {
            return Ok(None);
        }
        if raw.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return Err("图片超过 32 MiB 同步限制".into());
        }
        normalize_image_bytes(raw, default_ext)
    }

    fn stage_clipboard_image(image: &CapturedImage) -> Result<PathBuf> {
        let dir = staged_image_dir();
        fs::create_dir_all(&dir).context("创建剪贴板图片缓存目录失败")?;
        prune_staged_images_in(&dir, SystemTime::now(), STAGED_IMAGE_RETENTION);
        let filename = format!(
            "{STAGED_IMAGE_PREFIX}{}.{}",
            Uuid::new_v4().simple(),
            image.extension
        );
        let path = dir.join(filename);
        fs::write(&path, &image.bytes).context("写入剪贴板临时图片失败")?;
        Ok(path)
    }

    fn watch_clipboard(
        sender: mpsc::UnboundedSender<LocalClipboardEvent>,
        state: Arc<Mutex<ClipboardState>>,
    ) -> Result<()> {
        let context = ClipboardContext::new()
            .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?;
        let mut watcher = ClipboardWatcherContext::new()
            .map_err(|error| anyhow::anyhow!("创建剪贴板监听器失败: {error}"))?;
        watcher.add_handler(Handler {
            context,
            state,
            sender,
        });
        watcher.start_watch();
        Ok(())
    }

    pub(super) fn start(
        config: AppConfig,
        bridge: ClipboardBridge,
        feedback: FeedbackReporter,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
            anyhow::bail!("当前没有图形剪贴板会话");
        }

        let (sender, receiver) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("clip-it-clipboard".into())
            .spawn(move || {
                while !sender.is_closed() {
                    if let Err(error) = watch_clipboard(sender.clone(), Arc::clone(&bridge.state)) {
                        eprintln!("{error:#}，稍后重试剪贴板监听");
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            })
            .context("启动剪贴板监听线程失败")?;

        tokio::spawn(run_sync_loop(config, receiver, feedback));
        Ok(())
    }

    fn drain_newer_event(
        mut event: LocalClipboardEvent,
        receiver: &mut mpsc::UnboundedReceiver<LocalClipboardEvent>,
    ) -> LocalClipboardEvent {
        while let Ok(newer) = receiver.try_recv() {
            // Do not let a trailing CaptureFailed from a secondary clipboard
            // notification overwrite a valid captured payload.
            if matches!(newer, LocalClipboardEvent::CaptureFailed { .. })
                && !matches!(event, LocalClipboardEvent::CaptureFailed { .. })
            {
                continue;
            }
            event = newer;
        }
        event
    }

    async fn run_sync_loop(
        mut config: AppConfig,
        mut receiver: mpsc::UnboundedReceiver<LocalClipboardEvent>,
        feedback: FeedbackReporter,
    ) {
        const UDP_FALLBACK_COOLDOWN: Duration = Duration::from_secs(15);
        let mut last_udp_fallback: Option<Instant> = None;
        let mut pending: Option<PendingSync> = None;
        let mut next_event: Option<LocalClipboardEvent> = None;

        loop {
            if let Some(event) = next_event.take() {
                let event = drain_newer_event(event, &mut receiver);
                pending = Some(PendingSync::new(event, Instant::now()));
            } else if let Some(current) = pending.as_mut() {
                let retry_at = tokio::time::Instant::from_std(current.next_retry_at);
                tokio::select! {
                    incoming = receiver.recv() => {
                        let Some(event) = incoming else {
                            break;
                        };
                        // Keep only the newest clipboard event while a previous network
                        // discovery/transfer is in progress.
                        let event = drain_newer_event(event, &mut receiver);
                        pending = Some(PendingSync::new(event, Instant::now()));
                    }
                    _ = tokio::time::sleep_until(retry_at) => {}
                }
            } else {
                let Some(event) = receiver.recv().await else {
                    break;
                };
                // Keep only the newest clipboard event while a previous network
                // discovery/transfer is in progress.
                let event = drain_newer_event(event, &mut receiver);
                pending = Some(PendingSync::new(event, Instant::now()));
            }

            // Re-check consent before each queued copy or retry, including after a
            // long transfer.
            let mut refreshed = config.clone();
            let reload_result = tokio::task::spawn_blocking(move || -> Result<_> {
                refreshed.reload_settings()?;
                let paired_ids = if refreshed.settings.clipboard_sync {
                    refreshed
                        .paired_devices
                        .list()?
                        .into_iter()
                        .map(|d| d.id)
                        .collect::<HashSet<_>>()
                } else {
                    HashSet::new()
                };
                Ok((refreshed, paired_ids))
            })
            .await;
            let (refreshed, paired_ids) = match reload_result {
                Ok(Ok(data)) => data,
                Ok(Err(error)) => {
                    eprintln!("读取剪贴板设置或配对设备失败: {error:#}");
                    if let Some(current) = pending.as_mut()
                        && !current.schedule_next(&HashSet::new(), Instant::now())
                    {
                        pending = None;
                    }
                    continue;
                }
                Err(error) => {
                    eprintln!("读取剪贴板设置任务异常退出: {error:#}");
                    if let Some(current) = pending.as_mut()
                        && !current.schedule_next(&HashSet::new(), Instant::now())
                    {
                        pending = None;
                    }
                    continue;
                }
            };
            config = refreshed;
            if !config.settings.clipboard_sync {
                pending = None;
                continue;
            }
            let Some(current) = pending.as_mut() else {
                continue;
            };
            if let LocalClipboardEvent::CaptureFailed { item_kind, reason } = &current.event {
                feedback.failed(SyncDirection::Outgoing, *item_kind, reason.clone());
                pending = None;
                continue;
            }

            let (item_kind, item_label) = match &current.event {
                LocalClipboardEvent::Text { .. } => (SyncItemKind::Text, "文本".to_owned()),
                LocalClipboardEvent::Image { .. } => (SyncItemKind::Image, "图片".to_owned()),
                LocalClipboardEvent::Files { paths } => {
                    (SyncItemKind::Files, format!("{} 个文件", paths.len()))
                }
                LocalClipboardEvent::CaptureFailed { .. } => unreachable!(),
            };
            if paired_ids.is_empty() {
                feedback.skipped(
                    SyncDirection::Outgoing,
                    item_kind,
                    format!("已捕获{item_label}，暂无已配对设备"),
                );
                pending = None;
                continue;
            }
            if paired_ids.iter().all(|id| current.delivered.contains(id)) {
                pending = None;
                continue;
            }
            if current.attempt == 0 {
                feedback.captured(
                    SyncDirection::Outgoing,
                    item_kind,
                    format!("已捕获{item_label}，准备同步…"),
                );
            }
            let fallback_duration = match last_udp_fallback {
                Some(at) if at.elapsed() < UDP_FALLBACK_COOLDOWN => Duration::ZERO,
                _ => Duration::from_millis(1400),
            };
            let discovery = Discovery::new(&config);
            let mut stream =
                Some(discovery.stream_paired_peers(fallback_duration, &current.delivered));
            let mut sends = tokio::task::JoinSet::new();
            let mut batch_target_count = 0_usize;
            let mut succeeded = Vec::new();
            let mut failed = Vec::new();
            let mut any_send_started = false;
            let mut fallback_started = false;
            let mut discovery_error: Option<anyhow::Error> = None;
            let mut channel_closed = false;

            // Dispatch sends as verified peers stream in while keeping in-flight sends
            // non-overlapping across clipboard events.
            while stream.is_some() || !sends.is_empty() {
                tokio::select! {
                    event = async {
                        match stream.as_mut() {
                            Some(s) => s.next().await,
                            None => std::future::pending().await,
                        }
                    }, if stream.is_some() => {
                        match event {
                            Some(PairedPeerEvent::Peer(peer)) => {
                                if !paired_ids.contains(&peer.id)
                                    || current.delivered.contains(&peer.id)
                                {
                                    continue;
                                }
                                if !peer.paired || !peer.clipboard_sync {
                                    // Peer is reachable and explicitly not configured for mutual sync.
                                    current.delivered.insert(peer.id);
                                    continue;
                                }
                                any_send_started = true;
                                batch_target_count += 1;
                                if batch_target_count == 1 {
                                    feedback.started(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        format!("正在同步{item_label}至 {}…", peer.name),
                                    );
                                } else {
                                    feedback.progress(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        format!("正在同步{item_label}至 {batch_target_count} 台设备…"),
                                    );
                                }
                                let identity = config.identity.clone();
                                let clip_event = current.event.clone();
                                sends.spawn(async move {
                                    let peer_id = peer.id;
                                    let peer_name = peer.name;
                                    let result = match clip_event {
                                        LocalClipboardEvent::Text { event_id, text } => {
                                            send_clipboard_text(peer.addr, &text, event_id, &identity)
                                                .await
                                        }
                                        LocalClipboardEvent::Image { path } => {
                                            send_paths_with_intent(
                                                peer.addr,
                                                &[path],
                                                &identity,
                                                TransferIntent::Clipboard,
                                            )
                                            .await
                                            .map(|_| ())
                                        }
                                        LocalClipboardEvent::Files { paths } => {
                                            send_paths_with_intent(
                                                peer.addr,
                                                &paths,
                                                &identity,
                                                TransferIntent::Clipboard,
                                            )
                                            .await
                                            .map(|_| ())
                                        }
                                        LocalClipboardEvent::CaptureFailed { .. } => Ok(()),
                                    };
                                    (peer_id, peer_name, result)
                                });
                            }
                            Some(PairedPeerEvent::FallbackStarted) => {
                                fallback_started = true;
                            }
                            Some(PairedPeerEvent::Finished {
                                used_udp_fallback,
                                remaining_missing,
                            }) => {
                                stream = None;
                                if used_udp_fallback && remaining_missing > 0 {
                                    last_udp_fallback = Some(Instant::now());
                                }
                            }
                            Some(PairedPeerEvent::Failed(error)) => {
                                stream = None;
                                discovery_error = Some(error);
                            }
                            None => {
                                stream = None;
                            }
                        }
                    }
                    joined = sends.join_next(), if !sends.is_empty() => {
                        if let Some(joined) = joined {
                            match joined {
                                Ok((peer_id, peer_name, Ok(()))) => {
                                    current.delivered.insert(peer_id);
                                    succeeded.push(peer_name);
                                }
                                Ok((peer_id, peer_name, Err(error))) => {
                                    if is_permanent_rejection(&error) {
                                        current.delivered.insert(peer_id);
                                    }
                                    eprintln!("自动同步剪贴板到 {peer_name} 失败: {error:#}");
                                    failed.push(peer_name);
                                }
                                Err(error) => {
                                    eprintln!("剪贴板同步任务异常退出: {error}");
                                    failed.push("未知设备".to_owned());
                                }
                            }
                            if sends.is_empty() && batch_target_count > 0 {
                                let (ok, summary) =
                                    outgoing_sync_outcome(&item_label, &succeeded, &failed);
                                if ok {
                                    feedback.succeeded(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        summary,
                                    );
                                } else {
                                    feedback.failed(
                                        SyncDirection::Outgoing,
                                        item_kind,
                                        summary,
                                    );
                                }
                                succeeded.clear();
                                failed.clear();
                                batch_target_count = 0;
                            }
                        }
                    }
                    incoming = receiver.recv(), if stream.is_some() => {
                        // Cancel in-flight probes/UDP fallback cleanly when a newer local
                        // clipboard event arrives, while finishing active transfers.
                        match incoming {
                            Some(event) => {
                                let event = drain_newer_event(event, &mut receiver);
                                if matches!(event, LocalClipboardEvent::CaptureFailed { .. })
                                    && !matches!(current.event, LocalClipboardEvent::CaptureFailed { .. })
                                {
                                    continue;
                                }
                                stream = None;
                                if fallback_started {
                                    last_udp_fallback = Some(Instant::now());
                                }
                                next_event = Some(event);
                            }
                            None => {
                                stream = None;
                                if fallback_started {
                                    last_udp_fallback = Some(Instant::now());
                                }
                                channel_closed = true;
                            }
                        }
                    }
                }
            }

            if channel_closed {
                break;
            }
            if next_event.is_some() {
                continue;
            }
            if let Some(error) = discovery_error {
                eprintln!("自动同步剪贴板时发现设备失败: {error:#}");
                if !current.schedule_next(&paired_ids, Instant::now()) {
                    pending = None;
                    if !any_send_started {
                        feedback.failed(
                            SyncDirection::Outgoing,
                            item_kind,
                            "同步失败：发现设备出错",
                        );
                    }
                }
                continue;
            }
            if !current.schedule_next(&paired_ids, Instant::now()) {
                if !any_send_started && current.delivered.is_empty() {
                    feedback.skipped(
                        SyncDirection::Outgoing,
                        item_kind,
                        format!("已捕获{item_label}，暂无在线同步设备"),
                    );
                }
                pending = None;
            }
        }
    }

    fn outgoing_sync_outcome(
        item_label: &str,
        succeeded: &[String],
        failed: &[String],
    ) -> (bool, String) {
        if failed.is_empty() {
            let target = if succeeded.len() == 1 {
                succeeded[0].as_str()
            } else {
                return (
                    true,
                    format!("已同步{item_label}至 {} 台设备", succeeded.len()),
                );
            };
            (true, format!("已同步{item_label}至 {target}"))
        } else if succeeded.is_empty() {
            if failed.len() == 1 {
                (false, format!("同步{item_label}至 {} 失败", failed[0]))
            } else {
                (
                    false,
                    format!("同步{item_label}至 {} 台设备失败", failed.len()),
                )
            }
        } else {
            (
                false,
                format!(
                    "同步{item_label}部分失败（{} 成功，{} 失败）",
                    succeeded.len(),
                    failed.len()
                ),
            )
        }
    }

    fn retry_clipboard_write(mut op: impl FnMut() -> Result<()>) -> Result<()> {
        let mut last_error = None;
        for attempt in 0..APPLY_RETRY_ATTEMPTS {
            match op() {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < APPLY_RETRY_ATTEMPTS {
                        std::thread::sleep(APPLY_RETRY_DELAY);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("写入系统剪贴板失败")))
    }

    pub(super) fn apply_text(bridge: &ClipboardBridge, text: &str) -> Result<()> {
        mark_remote(&bridge.state, text_fingerprint(text));
        retry_clipboard_write(|| {
            ClipboardContext::new()
                .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
                .set_text(text.to_owned())
                .map_err(|error| anyhow::anyhow!("写入远端文本剪贴板失败: {error}"))
        })
    }

    pub(super) fn apply_files(bridge: &ClipboardBridge, paths: &[PathBuf]) -> Result<()> {
        mark_remote(&bridge.state, files_fingerprint(paths));
        let file_strings: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        retry_clipboard_write(|| {
            ClipboardContext::new()
                .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
                .set_files(file_strings.clone())
                .map_err(|error| anyhow::anyhow!("写入远端文件剪贴板失败: {error}"))
        })
    }

    pub(super) fn apply_image_file(
        bridge: &ClipboardBridge,
        path: &Path,
    ) -> Result<ImageApplyMode> {
        apply_image_file_with(
            &bridge.state,
            path,
            |image| {
                let bytes = image
                    .to_png()
                    .map_err(|error| anyhow::anyhow!("编码远端剪贴板图片失败: {error}"))?
                    .get_bytes()
                    .to_vec();
                retry_clipboard_write(|| {
                    let decoded = RustImageData::from_bytes(&bytes)
                        .map_err(|error| anyhow::anyhow!("解码远端剪贴板图片失败: {error}"))?;
                    ClipboardContext::new()
                        .map_err(|error| anyhow::anyhow!("打开系统剪贴板失败: {error}"))?
                        .set_image(decoded)
                        .map_err(|error| anyhow::anyhow!("写入远端图片剪贴板失败: {error}"))
                })
            },
            |paths| apply_files(bridge, paths),
        )
    }

    fn apply_image_file_with(
        state: &Arc<Mutex<ClipboardState>>,
        path: &Path,
        set_image: impl FnOnce(RustImageData) -> Result<()>,
        set_files: impl FnOnce(&[PathBuf]) -> Result<()>,
    ) -> Result<ImageApplyMode> {
        let bytes = fs::read(path).context("读取接收的剪贴板图片失败")?;
        mark_remote(state, image_fingerprint(&bytes));
        mark_remote(state, files_fingerprint(&[path.to_path_buf()]));
        if let Ok(image) = RustImageData::from_bytes(&bytes)
            && !image.is_empty()
        {
            if let Ok(png) = image.to_png() {
                mark_remote(state, image_fingerprint(png.get_bytes()));
            }
            match set_image(image) {
                Ok(()) => return Ok(ImageApplyMode::NativeImage),
                Err(error) => {
                    eprintln!("写入原生图片剪贴板失败，回退为文件引用: {error:#}");
                }
            }
        }
        set_files(&[path.to_path_buf()])?;
        Ok(ImageApplyMode::FileFallback)
    }

    fn should_skip(state: &Arc<Mutex<ClipboardState>>, fingerprint: [u8; 32]) -> bool {
        let Ok(mut state) = state.lock() else {
            return true;
        };
        let now = Instant::now();
        prune_expired(&mut state.recent_remote, now, REMOTE_SUPPRESSION_WINDOW);
        if state
            .recent_remote
            .iter()
            .any(|(value, _)| *value == fingerprint)
        {
            return true;
        }
        prune_expired(&mut state.recent_local, now, DUPLICATE_WINDOW);
        if state
            .recent_local
            .iter()
            .any(|(value, _)| *value == fingerprint)
        {
            return true;
        }
        remember(&mut state.recent_local, fingerprint, now);
        false
    }

    fn mark_remote(state: &Arc<Mutex<ClipboardState>>, fingerprint: [u8; 32]) {
        if let Ok(mut state) = state.lock() {
            let now = Instant::now();
            prune_expired(&mut state.recent_remote, now, REMOTE_SUPPRESSION_WINDOW);
            remember(&mut state.recent_remote, fingerprint, now);
        }
    }

    fn prune_expired(entries: &mut VecDeque<([u8; 32], Instant)>, now: Instant, window: Duration) {
        entries.retain(|(_, at)| now.duration_since(*at) < window);
    }

    fn remember(entries: &mut VecDeque<([u8; 32], Instant)>, fingerprint: [u8; 32], now: Instant) {
        if entries.len() == MAX_RECENT_FINGERPRINTS {
            entries.pop_front();
        }
        entries.push_back((fingerprint, now));
    }

    fn clipboard_path(value: String) -> Option<PathBuf> {
        let cleaned = value.trim_matches(|c: char| matches!(c, '\r' | '\n' | '\0'));
        if cleaned.is_empty() {
            return None;
        }
        let trimmed = cleaned.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
            return url::Url::parse(trimmed).ok()?.to_file_path().ok();
        }
        Some(PathBuf::from(cleaned))
    }

    #[cfg(target_os = "windows")]
    fn windows_has_standard_image_format() -> bool {
        use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;

        const CF_BITMAP: u32 = 2;
        const CF_DIB: u32 = 8;
        const CF_DIBV5: u32 = 17;

        unsafe {
            IsClipboardFormatAvailable(CF_DIBV5).is_ok()
                || IsClipboardFormatAvailable(CF_DIB).is_ok()
                || IsClipboardFormatAvailable(CF_BITMAP).is_ok()
        }
    }

    #[cfg(target_os = "windows")]
    fn windows_read_standard_image_png() -> Option<Vec<u8>> {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::Graphics::Gdi::{
            BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetDIBits, GetObjectW,
            HBITMAP, HGDIOBJ, ReleaseDC,
        };
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

        const CF_BITMAP: u32 = 2;
        const CF_DIB: u32 = 8;
        const CF_DIBV5: u32 = 17;

        struct ClipboardGuard;
        impl Drop for ClipboardGuard {
            fn drop(&mut self) {
                let _ = unsafe { CloseClipboard() };
            }
        }

        let mut opened = false;
        for attempt in 0..5 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                opened = true;
                break;
            }
            if attempt + 1 < 5 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        if !opened {
            return None;
        }
        let _guard = ClipboardGuard;

        // Try CF_DIB first (most universally decoded), then CF_DIBV5, both wrapped in
        // a valid BITMAPFILEHEADER so image::load_from_memory can parse them reliably.
        for format in [CF_DIB, CF_DIBV5] {
            if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
                continue;
            }
            let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
                continue;
            };
            if handle.is_invalid() {
                continue;
            }
            let hglobal = HGLOBAL(handle.0);
            let size = unsafe { GlobalSize(hglobal) };
            if !(12..=MAX_RAW_CLIPBOARD_IMAGE_BYTES).contains(&size) {
                continue;
            }
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                continue;
            }
            let raw = unsafe { std::slice::from_raw_parts(ptr as *const u8, size).to_vec() };
            let _ = unsafe { GlobalUnlock(hglobal) };

            if let Some(bmp) = dib_to_bmp(&raw)
                && let Ok(decoded) = RustImageData::from_bytes(&bmp)
                && !decoded.is_empty()
                && let Ok(png) = decoded.to_png()
            {
                let bytes = png.get_bytes();
                if !bytes.is_empty() {
                    return Some(bytes.to_vec());
                }
            }
        }

        // Final fallback: read CF_BITMAP via GDI GetDIBits into a 32-bit BI_RGB BMP.
        if unsafe { IsClipboardFormatAvailable(CF_BITMAP) }.is_err() {
            return None;
        }
        let Ok(handle) = (unsafe { GetClipboardData(CF_BITMAP) }) else {
            return None;
        };
        if handle.is_invalid() {
            return None;
        }
        let mut bm = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                HGDIOBJ(handle.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut BITMAP as *mut _),
            )
        };
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }
        let width = bm.bmWidth as usize;
        let height = bm.bmHeight as usize;
        let pixel_bytes = width.checked_mul(height)?.checked_mul(4)?;
        if pixel_bytes > MAX_RAW_CLIPBOARD_IMAGE_BYTES {
            return None;
        }

        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bm.bmWidth,
                biHeight: bm.bmHeight,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: pixel_bytes as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0_u8; pixel_bytes];
        let lines = unsafe {
            GetDIBits(
                dc,
                HBITMAP(handle.0),
                0,
                bm.bmHeight as u32,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        unsafe {
            ReleaseDC(None, dc);
        }
        if lines == 0 {
            return None;
        }

        let header_bytes = unsafe {
            std::slice::from_raw_parts(
                &bmi.bmiHeader as *const BITMAPINFOHEADER as *const u8,
                std::mem::size_of::<BITMAPINFOHEADER>(),
            )
        };
        let mut dib = Vec::with_capacity(header_bytes.len() + pixels.len());
        dib.extend_from_slice(header_bytes);
        dib.extend_from_slice(&pixels);
        let bmp = dib_to_bmp(&dib)?;
        let decoded = RustImageData::from_bytes(&bmp).ok()?;
        if decoded.is_empty() {
            return None;
        }
        let png = decoded.to_png().ok()?;
        let bytes = png.get_bytes();
        (!bytes.is_empty()).then(|| bytes.to_vec())
    }

    fn text_fingerprint(text: &str) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"text\0");
        hasher.update(text.as_bytes());
        *hasher.finalize().as_bytes()
    }

    fn image_fingerprint(bytes: &[u8]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"image\0");
        hasher.update(bytes);
        *hasher.finalize().as_bytes()
    }

    fn files_fingerprint(paths: &[PathBuf]) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"files\0");
        for path in paths {
            hasher.update(path.to_string_lossy().as_bytes());
            hasher.update(b"\0");
        }
        *hasher.finalize().as_bytes()
    }

    #[cfg(test)]
    mod tests {
        use std::{
            collections::HashMap,
            sync::atomic::{AtomicUsize, Ordering},
        };

        use super::super::is_staged_clipboard_image;
        use super::*;

        // Minimal valid 1x1 red PNG image.
        const SAMPLE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        #[derive(Default)]
        struct MockClipboard {
            formats: Vec<String>,
            has_files: bool,
            has_image: bool,
            has_text: bool,
            has_html: bool,
            has_rtf: bool,
            files: Option<Vec<String>>,
            text: Option<String>,
            html: Option<String>,
            image_png: Option<Vec<u8>>,
            buffers: HashMap<String, Vec<u8>>,
            image_delay_reads: AtomicUsize,
        }

        impl ClipboardReader for MockClipboard {
            fn available_formats(&self) -> Vec<String> {
                self.formats.clone()
            }

            fn has(&self, format: ContentFormat) -> bool {
                match format {
                    ContentFormat::Files => self.has_files,
                    ContentFormat::Image => self.has_image,
                    ContentFormat::Text => self.has_text,
                    ContentFormat::Html => self.has_html,
                    ContentFormat::Rtf => self.has_rtf,
                    ContentFormat::Other(name) => self.buffers.contains_key(&name),
                }
            }

            fn get_files(&self) -> Option<Vec<String>> {
                self.files.clone()
            }

            fn get_text(&self) -> Option<String> {
                self.text.clone()
            }

            fn get_html(&self) -> Option<String> {
                self.html.clone()
            }

            fn get_image_png(&self) -> Option<Vec<u8>> {
                let remaining = self.image_delay_reads.load(Ordering::SeqCst);
                if remaining > 0 {
                    self.image_delay_reads.fetch_sub(1, Ordering::SeqCst);
                    return None;
                }
                self.image_png.clone()
            }

            fn get_buffer(&self, format: &str) -> Option<Vec<u8>> {
                self.buffers.get(format).cloned()
            }
        }

        #[test]
        fn fingerprints_include_clipboard_kind_and_content() {
            assert_ne!(text_fingerprint("a"), text_fingerprint("b"));
            assert_ne!(
                text_fingerprint("/tmp/a"),
                files_fingerprint(&[PathBuf::from("/tmp/a")])
            );
            assert_ne!(text_fingerprint("a"), image_fingerprint(b"a"));
        }

        #[test]
        fn suppresses_multiple_remote_echoes() {
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let first = text_fingerprint("first remote value");
            let second = image_fingerprint(SAMPLE_PNG);
            mark_remote(&state, first);
            mark_remote(&state, second);
            assert!(should_skip(&state, first));
            assert!(should_skip(&state, second));
        }

        #[test]
        fn converts_file_uris_across_platforms() {
            #[cfg(windows)]
            {
                assert_eq!(
                    clipboard_path("file:///C:/tmp/a%20b.txt".into()),
                    Some(PathBuf::from(r"C:\tmp\a b.txt"))
                );
                assert_eq!(
                    clipboard_path(r"C:\tmp\plain.txt".into()),
                    Some(PathBuf::from(r"C:\tmp\plain.txt"))
                );
            }
            #[cfg(not(windows))]
            {
                assert_eq!(
                    clipboard_path("file:///tmp/a%20b.txt".into()),
                    Some(PathBuf::from("/tmp/a b.txt"))
                );
                assert_eq!(
                    clipboard_path("/tmp/plain.txt".into()),
                    Some(PathBuf::from("/tmp/plain.txt"))
                );
            }
        }

        #[test]
        fn chrome_and_edge_copy_image_with_html_and_png_captures_image() {
            let mock = MockClipboard {
                formats: vec!["text/html".into(), "image/png".into()],
                has_image: true,
                has_html: true,
                html: Some(r#"<img src="https://example.com/cat.png" alt="cat">"#.into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn safari_copy_image_with_url_text_and_tiff_prefers_image_over_url() {
            let mock = MockClipboard {
                formats: vec![
                    "public.tiff".into(),
                    "public.utf8-plain-text".into(),
                    "public.html".into(),
                ],
                has_image: true,
                has_text: true,
                has_html: true,
                text: Some("https://cdn.example.com/photo.jpg".into()),
                html: Some(r#"<img src="https://cdn.example.com/photo.jpg">"#.into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn browser_copy_image_with_alt_text_and_image_only_html_prefers_image() {
            let mock = MockClipboard {
                formats: vec!["text/plain".into(), "text/html".into(), "image/png".into()],
                has_image: true,
                has_text: true,
                has_html: true,
                text: Some("A sunset over mountains".into()),
                html: Some(
                    r#"<html><body><img src="https://example.com/sunset.jpg" alt="A sunset over mountains"></body></html>"#
                        .into(),
                ),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn excel_or_word_copy_with_rtf_text_and_preview_bitmap_preserves_text() {
            let mock = MockClipboard {
                formats: vec![
                    "CF_UNICODETEXT".into(),
                    "Rich Text Format".into(),
                    "HTML Format".into(),
                    "CF_DIB".into(),
                ],
                has_image: true,
                has_text: true,
                has_html: true,
                has_rtf: true,
                text: Some("Item\tCount\nApples\t12".into()),
                html: Some("<table><tr><td>Item</td><td>Count</td></tr></table>".into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Text(
                    "Item\tCount\nApples\t12".into()
                ))
            );
        }

        #[test]
        fn finder_file_copy_with_icon_thumbnail_prefers_existing_files() {
            let temp = tempfile::NamedTempFile::new().unwrap();
            let path = temp.path().to_path_buf();
            let mock = MockClipboard {
                formats: vec!["public.file-url".into(), "public.tiff".into()],
                has_files: true,
                has_image: true,
                files: Some(vec![path.to_string_lossy().into_owned()]),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Files(vec![path]))
            );
        }

        #[test]
        fn non_existent_uri_list_falls_through_to_browser_image() {
            let mock = MockClipboard {
                formats: vec!["text/uri-list".into(), "image/png".into()],
                has_files: true,
                has_image: true,
                files: Some(vec!["https://example.com/image.png".into()]),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn linux_webp_buffer_fallback_captures_when_png_absent() {
            let webp_bytes = b"RIFF\x24\x00\x00\x00WEBPVP8 \x18\x00\x00\x00".to_vec();
            let mut buffers = HashMap::new();
            buffers.insert("image/webp".to_owned(), webp_bytes.clone());
            let mock = MockClipboard {
                formats: vec!["image/webp".into(), "text/html".into()],
                has_html: true,
                html: Some(r#"<img src="https://example.com/anim.webp">"#.into()),
                buffers,
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: webp_bytes,
                    extension: "webp",
                }))
            );
        }

        #[test]
        fn html_data_uri_image_fallback_decodes_embedded_png() {
            let encoded = base64::engine::general_purpose::STANDARD.encode(SAMPLE_PNG);
            let mock = MockClipboard {
                formats: vec!["text/html".into()],
                has_html: true,
                html: Some(format!(r#"<img src="data:image/png;base64,{encoded}">"#)),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn staged_promised_image_succeeds_on_retry() {
            let mock = MockClipboard {
                formats: vec!["image/png".into()],
                has_image: true,
                image_png: Some(SAMPLE_PNG.to_vec()),
                image_delay_reads: AtomicUsize::new(2),
                ..Default::default()
            };
            assert_eq!(
                capture_with_retries(&mock, Duration::ZERO),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn oversized_image_returns_clear_error() {
            let mock = MockClipboard {
                formats: vec!["image/png".into()],
                has_image: true,
                image_png: Some(vec![0_u8; MAX_CLIPBOARD_IMAGE_BYTES + 1]),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Error {
                    item_kind: SyncItemKind::Image,
                    reason: "图片超过 32 MiB 同步限制".into(),
                }
            );
        }

        #[test]
        fn windows_registered_png_buffer_fallback_works_when_get_image_fails() {
            let mut buffers = HashMap::new();
            buffers.insert("PNG".to_owned(), SAMPLE_PNG.to_vec());
            let mock = MockClipboard {
                formats: vec!["HTML Format".into(), "CF_DIBV5".into(), "PNG".into()],
                has_image: true,
                has_html: true,
                html: Some(r#"<img src="https://example.com/pic.png">"#.into()),
                image_png: None,
                buffers,
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn windows_cf_html_header_with_alt_text_still_prefers_image() {
            let cf_html = concat!(
                "Version:0.9\r\n",
                "StartHTML:00000105\r\n",
                "EndHTML:00000232\r\n",
                "StartFragment:00000141\r\n",
                "EndFragment:00000196\r\n",
                "<html><body>\r\n",
                "<!--StartFragment-->",
                "<img src=\"https://example.com/chart.png\" alt=\"Quarterly Revenue Chart\">",
                "<!--EndFragment-->\r\n",
                "</body></html>"
            );
            assert!(html_looks_image_only(cf_html));

            let mock = MockClipboard {
                formats: vec![
                    "HTML Format".into(),
                    "CF_UNICODETEXT".into(),
                    "CF_DIBV5".into(),
                ],
                has_image: true,
                has_html: true,
                has_text: true,
                html: Some(cf_html.into()),
                text: Some("Quarterly Revenue Chart".into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn jpeg_buffer_is_normalized_to_png() {
            let jpeg_bytes = RustImageData::from_bytes(SAMPLE_PNG)
                .unwrap()
                .to_jpeg()
                .unwrap()
                .get_bytes()
                .to_vec();
            let mut buffers = HashMap::new();
            buffers.insert("image/jpeg".to_owned(), jpeg_bytes);
            let mock = MockClipboard {
                formats: vec!["image/jpeg".into()],
                buffers,
                ..Default::default()
            };
            let CaptureReadResult::Captured(CapturedPayload::Image(captured)) =
                capture_from_reader(&mock)
            else {
                panic!("expected captured image");
            };
            assert_eq!(captured.extension, "png");
            assert!(captured.bytes.starts_with(PNG_SIGNATURE));
        }

        #[test]
        fn unreadable_advertised_image_returns_error_after_retries() {
            let mock = MockClipboard {
                formats: vec!["image/png".into()],
                has_image: true,
                image_png: None,
                ..Default::default()
            };
            assert_eq!(
                capture_with_retries(&mock, Duration::ZERO),
                CaptureReadResult::Error {
                    item_kind: SyncItemKind::Image,
                    reason: "捕获图片失败：未能读取剪贴板图像数据".into(),
                }
            );
        }

        #[test]
        fn staged_clipboard_image_detection_matches_only_single_staged_file() {
            assert!(is_staged_clipboard_image(&[PathBuf::from(
                "/tmp/clipit-image-abc123.png"
            )]));
            assert!(!is_staged_clipboard_image(&[PathBuf::from(
                "/tmp/vacation.png"
            )]));
            assert!(!is_staged_clipboard_image(&[
                PathBuf::from("/tmp/clipit-image-1.png"),
                PathBuf::from("/tmp/clipit-image-2.png"),
            ]));
        }

        #[test]
        fn pending_sync_retries_with_exponential_backoff_until_all_peers_recover() {
            let now = Instant::now();
            let peer_a = Uuid::new_v4();
            let peer_b = Uuid::new_v4();
            let paired = HashSet::from([peer_a, peer_b]);
            let mut pending = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "sync after reconnect".into(),
                },
                now,
            );

            // Peer A delivered, Peer B temporarily disconnected -> schedule first retry (1s).
            pending.delivered.insert(peer_a);
            assert!(pending.schedule_next(&paired, now));
            assert_eq!(pending.attempt, 1);
            assert_eq!(
                pending.next_retry_at.duration_since(now),
                Duration::from_secs(1)
            );

            // Peer B still offline -> schedule second retry (2s exponential backoff).
            let t1 = now + Duration::from_secs(1);
            assert!(pending.schedule_next(&paired, t1));
            assert_eq!(pending.attempt, 2);
            assert_eq!(
                pending.next_retry_at.duration_since(t1),
                Duration::from_secs(2)
            );

            // Peer B reconnects and receives the pending event -> done.
            pending.delivered.insert(peer_b);
            assert!(!pending.schedule_next(&paired, t1 + Duration::from_secs(2)));
        }

        #[test]
        fn pending_sync_stops_after_max_attempts_or_ttl() {
            let start = Instant::now();
            let paired = HashSet::from([Uuid::new_v4()]);
            let mut pending = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "bounded retry".into(),
                },
                start,
            );
            for expected_attempt in 1..SYNC_MAX_ATTEMPTS {
                assert!(pending.schedule_next(&paired, start));
                assert_eq!(pending.attempt, expected_attempt);
            }
            assert!(!pending.schedule_next(&paired, start));

            let mut expired = PendingSync::new(
                LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "expired".into(),
                },
                start,
            );
            assert!(!expired.schedule_next(&paired, start + SYNC_RETRY_TTL));
        }

        #[test]
        fn permanent_rejection_is_distinguished_from_transient_network_errors() {
            assert!(is_permanent_rejection(&anyhow::anyhow!(
                "接收端拒绝文字剪贴板同步: 未开启文字同步或设备尚未配对"
            )));
            assert!(!is_permanent_rejection(&anyhow::anyhow!(
                "连接 192.168.1.20:42490 超时"
            )));
        }

        #[test]
        fn formats_outgoing_sync_outcomes_for_success_failure_and_partial() {
            assert_eq!(
                outgoing_sync_outcome("文本", &["Mac".into()], &[]),
                (true, "已同步文本至 Mac".into())
            );
            assert_eq!(
                outgoing_sync_outcome("图片", &["Mac".into()], &[]),
                (true, "已同步图片至 Mac".into())
            );
            assert_eq!(
                outgoing_sync_outcome("2 个文件", &["Mac".into(), "PC".into()], &[]),
                (true, "已同步2 个文件至 2 台设备".into())
            );
            assert_eq!(
                outgoing_sync_outcome("文本", &[], &["PC".into()]),
                (false, "同步文本至 PC 失败".into())
            );
            assert_eq!(
                outgoing_sync_outcome("3 个文件", &["Mac".into()], &["PC".into()]),
                (false, "同步3 个文件部分失败（1 成功，1 失败）".into())
            );
        }

        async fn spawn_mock_clipboard_peer(
            peer_id: Uuid,
            name: &'static str,
            online: Arc<std::sync::atomic::AtomicBool>,
            probe_count: Arc<std::sync::atomic::AtomicUsize>,
            delivered_tx: mpsc::UnboundedSender<String>,
        ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
            use std::sync::atomic::Ordering;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    if !online.load(Ordering::SeqCst) {
                        drop(stream);
                        continue;
                    }
                    let Ok(len) = stream.read_u32().await else {
                        continue;
                    };
                    let mut buf = vec![0_u8; len as usize];
                    if stream.read_exact(&mut buf).await.is_err() {
                        continue;
                    }
                    let Ok(request) = serde_json::from_slice::<crate::protocol::Request>(&buf)
                    else {
                        continue;
                    };
                    match request {
                        crate::protocol::Request::Ping(_) => {
                            probe_count.fetch_add(1, Ordering::SeqCst);
                            let pong = serde_json::to_vec(&crate::protocol::Pong {
                                ok: true,
                                message: "pong".into(),
                                receiver_id: Some(peer_id),
                                name: Some(name.into()),
                                emoji: Some("💻".into()),
                                platform: crate::protocol::Platform::Other,
                                process_id: None,
                                paired: Some(true),
                                clipboard_sync: Some(true),
                            })
                            .unwrap();
                            let _ = stream.write_u32(pong.len() as u32).await;
                            let _ = stream.write_all(&pong).await;
                        }
                        crate::protocol::Request::ClipboardText(msg) => {
                            let _ = delivered_tx.send(msg.text);
                            let resp = serde_json::to_vec(&crate::protocol::Response {
                                ok: true,
                                message: "ok".into(),
                                files: 0,
                                bytes: 0,
                                missing_chunks: Vec::new(),
                                elapsed_micros: 0,
                            })
                            .unwrap();
                            let _ = stream.write_u32(resp.len() as u32).await;
                            let _ = stream.write_all(&resp).await;
                        }
                        _ => {}
                    }
                }
            });
            (addr, handle)
        }

        fn make_test_config(root: &std::path::Path) -> AppConfig {
            let paired_devices =
                crate::config::PairedDevices::load(root.join("paired-devices.json")).unwrap();
            let trusted_devices =
                crate::config::TrustedDevices::load(root.join("trusted-devices.json")).unwrap();
            let settings = crate::config::Settings {
                device_name: "Sender".into(),
                clipboard_sync: true,
                ..crate::config::Settings::default()
            };
            let config = AppConfig {
                config_dir: root.to_path_buf(),
                identity: crate::config::Identity {
                    id: Uuid::new_v4(),
                    name: "Sender".into(),
                    emoji: "📋".into(),
                    transfer_port: 42_490,
                },
                download_dir: root.join("downloads"),
                settings: settings.clone(),
                trusted_devices,
                paired_devices,
            };
            std::fs::write(
                root.join("settings.json"),
                serde_json::to_vec_pretty(&settings).unwrap(),
            )
            .unwrap();
            config
        }

        #[tokio::test]
        async fn clipboard_sync_delivers_to_online_peer_without_waiting_for_offline_peer() {
            use std::sync::atomic::{AtomicBool, AtomicUsize};
            use tokio::net::TcpListener;

            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-mixed-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let online_id = Uuid::new_v4();
            let offline_id = Uuid::new_v4();
            let (delivered_tx, mut delivered_rx) = mpsc::unbounded_channel();
            let (online_addr, online_server) = spawn_mock_clipboard_peer(
                online_id,
                "Online Mac",
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicUsize::new(0)),
                delivered_tx,
            )
            .await;

            // Half-open blackhole listener stalls probe for the full 900ms PROBE_TIMEOUT.
            let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let offline_addr = blackhole.local_addr().unwrap();
            let offline_server = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = blackhole.accept().await {
                    held.push(stream);
                }
            });

            let mut online_dev =
                crate::config::PairedDevice::new(online_id, "Online Mac".into(), "💻".into());
            online_dev.addr = Some(online_addr);
            config.paired_devices.add(online_dev).unwrap();

            let mut offline_dev =
                crate::config::PairedDevice::new(offline_id, "Offline PC".into(), "🖥️".into());
            offline_dev.addr = Some(offline_addr);
            config.paired_devices.add(offline_dev).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            let started = Instant::now();
            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "fast delivery".into(),
                })
                .unwrap();

            let received = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .expect("online peer must receive clipboard payload within 500ms")
                .unwrap();
            let elapsed = started.elapsed();

            assert_eq!(received, "fast delivery");
            assert!(
                elapsed < Duration::from_millis(500),
                "online peer delivery stalled behind offline peer: {elapsed:?}"
            );

            drop(event_tx);
            loop_handle.abort();
            online_server.abort();
            offline_server.abort();
            let _ = std::fs::remove_dir_all(root);
        }

        #[tokio::test]
        async fn pending_sync_retry_excludes_already_delivered_peers_from_reprobing() {
            use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

            let _udp_guard = crate::discovery::tests::UDP_DISCOVERY_TEST_LOCK
                .lock()
                .await;
            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-retry-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let peer_a_id = Uuid::new_v4();
            let peer_b_id = Uuid::new_v4();
            let peer_a_probes = Arc::new(AtomicUsize::new(0));
            let peer_b_probes = Arc::new(AtomicUsize::new(0));
            let peer_b_online = Arc::new(AtomicBool::new(false));
            let (tx_a, mut rx_a) = mpsc::unbounded_channel();
            let (tx_b, mut rx_b) = mpsc::unbounded_channel();

            let (addr_a, server_a) = spawn_mock_clipboard_peer(
                peer_a_id,
                "Peer A",
                Arc::new(AtomicBool::new(true)),
                Arc::clone(&peer_a_probes),
                tx_a,
            )
            .await;
            let (addr_b, server_b) = spawn_mock_clipboard_peer(
                peer_b_id,
                "Peer B",
                Arc::clone(&peer_b_online),
                Arc::clone(&peer_b_probes),
                tx_b,
            )
            .await;

            let mut dev_a =
                crate::config::PairedDevice::new(peer_a_id, "Peer A".into(), "💻".into());
            dev_a.addr = Some(addr_a);
            config.paired_devices.add(dev_a).unwrap();

            let mut dev_b =
                crate::config::PairedDevice::new(peer_b_id, "Peer B".into(), "🖥️".into());
            dev_b.addr = Some(addr_b);
            config.paired_devices.add(dev_b).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "retry payload".into(),
                })
                .unwrap();

            // Peer A receives immediately on attempt 0.
            let got_a = tokio::time::timeout(Duration::from_millis(500), rx_a.recv())
                .await
                .expect("Peer A should receive immediately")
                .unwrap();
            assert_eq!(got_a, "retry payload");
            assert_eq!(peer_a_probes.load(Ordering::SeqCst), 1);

            // Bring Peer B online so PendingSync retry 1 delivers to Peer B.
            peer_b_online.store(true, Ordering::SeqCst);
            let got_b = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
                .await
                .expect("Peer B should receive on PendingSync retry")
                .unwrap();
            assert_eq!(got_b, "retry payload");

            assert_eq!(
                peer_a_probes.load(Ordering::SeqCst),
                1,
                "already-delivered Peer A must not be re-probed on PendingSync retries"
            );
            assert!(peer_b_probes.load(Ordering::SeqCst) >= 1);

            drop(event_tx);
            loop_handle.abort();
            server_a.abort();
            server_b.abort();
            let _ = std::fs::remove_dir_all(root);
        }

        #[tokio::test]
        async fn newer_clipboard_event_cancels_inflight_fallback_discovery() {
            use std::sync::atomic::{AtomicBool, AtomicUsize};
            use tokio::net::TcpListener;

            let root =
                std::env::temp_dir().join(format!("clip-it-clipboard-cancel-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let config = make_test_config(&root);

            let online_id = Uuid::new_v4();
            let offline_id = Uuid::new_v4();
            let (delivered_tx, mut delivered_rx) = mpsc::unbounded_channel();
            let (online_addr, online_server) = spawn_mock_clipboard_peer(
                online_id,
                "Online Mac",
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicUsize::new(0)),
                delivered_tx,
            )
            .await;

            let blackhole = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let offline_addr = blackhole.local_addr().unwrap();
            let offline_server = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((stream, _)) = blackhole.accept().await {
                    held.push(stream);
                }
            });

            let mut online_dev =
                crate::config::PairedDevice::new(online_id, "Online Mac".into(), "💻".into());
            online_dev.addr = Some(online_addr);
            config.paired_devices.add(online_dev).unwrap();

            let mut offline_dev =
                crate::config::PairedDevice::new(offline_id, "Offline PC".into(), "🖥️".into());
            offline_dev.addr = Some(offline_addr);
            config.paired_devices.add(offline_dev).unwrap();

            let (event_tx, event_rx) = mpsc::unbounded_channel();
            let loop_handle =
                tokio::spawn(run_sync_loop(config, event_rx, FeedbackReporter::default()));

            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "first copy".into(),
                })
                .unwrap();
            let first = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first, "first copy");

            // While the offline peer's 900ms probe is still in flight, send a newer copy.
            let second_started = Instant::now();
            event_tx
                .send(LocalClipboardEvent::Text {
                    event_id: Uuid::new_v4(),
                    text: "second copy".into(),
                })
                .unwrap();
            let second = tokio::time::timeout(Duration::from_millis(500), delivered_rx.recv())
                .await
                .expect("newer clipboard copy should supersede in-flight offline discovery")
                .unwrap();
            assert_eq!(second, "second copy");
            assert!(
                second_started.elapsed() < Duration::from_millis(500),
                "newer copy was blocked by previous offline discovery: {:?}",
                second_started.elapsed()
            );

            drop(event_tx);
            loop_handle.abort();
            online_server.abort();
            offline_server.abort();
            let _ = std::fs::remove_dir_all(root);
        }

        #[test]
        fn apply_image_file_returns_native_mode_when_set_image_succeeds() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("clipit-image-ok.png");
            fs::write(&path, SAMPLE_PNG).unwrap();
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let mut fell_back = false;

            let mode = apply_image_file_with(
                &state,
                &path,
                |_| Ok(()),
                |_| {
                    fell_back = true;
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(mode, ImageApplyMode::NativeImage);
            assert!(!fell_back);
        }

        #[test]
        fn apply_image_file_falls_back_to_set_files_when_set_image_fails() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("clipit-image-fallback.png");
            fs::write(&path, SAMPLE_PNG).unwrap();
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let mut fallback_paths = Vec::new();

            let mode = apply_image_file_with(
                &state,
                &path,
                |_| Err(anyhow::anyhow!("clipboard backend rejected bitmap")),
                |paths| {
                    fallback_paths = paths.to_vec();
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(mode, ImageApplyMode::FileFallback);
            assert_eq!(fallback_paths, vec![path]);
        }

        #[test]
        fn apply_image_file_falls_back_to_set_files_for_unreadable_image_format() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("clipit-image-svg.svg");
            fs::write(&path, b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").unwrap();
            let state = Arc::new(Mutex::new(ClipboardState::default()));
            let mut set_image_called = false;
            let mut fallback_paths = Vec::new();

            let mode = apply_image_file_with(
                &state,
                &path,
                |_| {
                    set_image_called = true;
                    Ok(())
                },
                |paths| {
                    fallback_paths = paths.to_vec();
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(mode, ImageApplyMode::FileFallback);
            assert!(!set_image_called);
            assert_eq!(fallback_paths, vec![path]);
        }

        #[test]
        fn prune_staged_images_removes_expired_files_and_preserves_recent_and_subdirs() {
            let temp = tempfile::tempdir().unwrap();
            let expired = temp.path().join("clipit-image-expired.png");
            let fresh = temp.path().join("clipit-image-fresh.png");
            let unrelated = temp.path().join("other-file.png");
            let incoming_dir = temp.path().join("incoming");
            let staged_named_dir = temp.path().join("clipit-image-subdir");
            fs::write(&expired, b"old").unwrap();
            fs::write(&fresh, b"new").unwrap();
            fs::write(&unrelated, b"keep").unwrap();
            fs::create_dir_all(&incoming_dir).unwrap();
            fs::create_dir_all(&staged_named_dir).unwrap();

            // Simulate `now` being 20 minutes after `expired` was written, while `fresh`
            // is only 1 minute old (by checking with a synthetic `now` relative to fresh's mtime).
            let base_mtime = fs::metadata(&expired).unwrap().modified().unwrap();
            // Make `expired` appear old by shifting `now` forward for a first pass?
            // Instead, set `expired` mtime back using std::fs::File::set_modified (stable since Rust 1.75).
            let old_time = base_mtime - Duration::from_secs(20 * 60);
            fs::OpenOptions::new()
                .write(true)
                .open(&expired)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&unrelated)
                .unwrap()
                .set_modified(old_time)
                .unwrap();

            prune_staged_images_in(temp.path(), base_mtime, Duration::from_secs(10 * 60));

            assert!(!expired.exists(), "expired staged image must be removed");
            assert!(fresh.exists(), "fresh staged image must be preserved");
            assert!(unrelated.exists(), "non-staged file must be preserved");
            assert!(incoming_dir.is_dir(), "incoming subdir must be preserved");
            assert!(
                staged_named_dir.is_dir(),
                "directories must never be removed by file pruning"
            );
        }

        #[test]
        fn screenshot_tool_filename_with_spaces_still_prefers_image() {
            for companion_text in [
                "Screenshot 2026-12-28 at 23.04.26.png",
                "截屏2026-12-28 23.04.26.png",
                "CleanShot 2026-12-28 at 23.04.26@2x.png",
                r"C:\Users\Alice\Documents\WeChat Files\wxid_123\Temp\shot 1.png",
                "/var/folders/ab/cd/T/Screenshot 1.png",
            ] {
                let mock = MockClipboard {
                    formats: vec!["public.tiff".into(), "public.utf8-plain-text".into()],
                    has_image: true,
                    has_text: true,
                    text: Some(companion_text.into()),
                    image_png: Some(SAMPLE_PNG.to_vec()),
                    ..Default::default()
                };
                assert_eq!(
                    capture_from_reader(&mock),
                    CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                        bytes: SAMPLE_PNG.to_vec(),
                        extension: "png",
                    })),
                    "expected screenshot image for companion text: {companion_text}"
                );
            }

            // Prose sentences ending with an image filename must still be treated as text.
            let prose_mock = MockClipboard {
                formats: vec!["text/plain".into(), "image/png".into()],
                has_image: true,
                has_text: true,
                text: Some("Please check this out, it is chart.png".into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&prose_mock),
                CaptureReadResult::Captured(CapturedPayload::Text(
                    "Please check this out, it is chart.png".into()
                ))
            );
        }

        #[test]
        fn html_with_head_style_and_nbsp_around_img_still_prefers_image() {
            let html = concat!(
                "<html><head><title>Screenshot</title><style>body{margin:0;}</style></head>",
                "<body><!-- comment -->&nbsp;<img src=\"file:///tmp/shot.png\" alt=\"Shot\">&nbsp;</body></html>"
            );
            assert!(html_looks_image_only(html));

            let mock = MockClipboard {
                formats: vec!["HTML Format".into(), "CF_UNICODETEXT".into(), "PNG".into()],
                has_image: true,
                has_html: true,
                has_text: true,
                html: Some(html.into()),
                text: Some("Shot".into()),
                image_png: Some(SAMPLE_PNG.to_vec()),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn delayed_empty_then_image_screenshot_capture_succeeds_on_retry() {
            struct DelayedEmptyClipboard {
                calls: AtomicUsize,
            }

            impl ClipboardReader for DelayedEmptyClipboard {
                fn available_formats(&self) -> Vec<String> {
                    if self.calls.load(Ordering::SeqCst) >= 2 {
                        vec!["image/png".into()]
                    } else {
                        Vec::new()
                    }
                }

                fn has(&self, format: ContentFormat) -> bool {
                    if matches!(format, ContentFormat::Image) {
                        let current = self.calls.fetch_add(1, Ordering::SeqCst);
                        current >= 1
                    } else {
                        false
                    }
                }

                fn get_files(&self) -> Option<Vec<String>> {
                    None
                }

                fn get_text(&self) -> Option<String> {
                    None
                }

                fn get_html(&self) -> Option<String> {
                    None
                }

                fn get_image_png(&self) -> Option<Vec<u8>> {
                    Some(SAMPLE_PNG.to_vec())
                }

                fn get_buffer(&self, _format: &str) -> Option<Vec<u8>> {
                    None
                }
            }

            let reader = DelayedEmptyClipboard {
                calls: AtomicUsize::new(0),
            };
            assert_eq!(
                capture_with_retries(&reader, Duration::ZERO),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn delayed_promised_image_beyond_three_attempts_succeeds_on_retry() {
            let mock = MockClipboard {
                formats: vec!["image/png".into()],
                has_image: true,
                image_png: Some(SAMPLE_PNG.to_vec()),
                image_delay_reads: AtomicUsize::new(5),
                ..Default::default()
            };
            assert_eq!(
                capture_with_retries(&mock, Duration::ZERO),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn locked_files_read_returns_transient_failure_and_retries() {
            let temp = tempfile::NamedTempFile::new().unwrap();
            let path = temp.path().to_path_buf();

            struct LockedFilesClipboard {
                remaining_failures: AtomicUsize,
                path: PathBuf,
            }

            impl ClipboardReader for LockedFilesClipboard {
                fn available_formats(&self) -> Vec<String> {
                    Vec::new()
                }

                fn has(&self, format: ContentFormat) -> bool {
                    matches!(format, ContentFormat::Files)
                }

                fn get_files(&self) -> Option<Vec<String>> {
                    if self.remaining_failures.load(Ordering::SeqCst) > 0 {
                        self.remaining_failures.fetch_sub(1, Ordering::SeqCst);
                        return None;
                    }
                    Some(vec![self.path.to_string_lossy().into_owned()])
                }

                fn get_text(&self) -> Option<String> {
                    None
                }

                fn get_html(&self) -> Option<String> {
                    None
                }

                fn get_image_png(&self) -> Option<Vec<u8>> {
                    None
                }

                fn get_buffer(&self, _format: &str) -> Option<Vec<u8>> {
                    None
                }
            }

            let reader = LockedFilesClipboard {
                remaining_failures: AtomicUsize::new(2),
                path: path.clone(),
            };
            assert_eq!(
                capture_with_retries(&reader, Duration::ZERO),
                CaptureReadResult::Captured(CapturedPayload::Files(vec![path]))
            );
        }

        #[test]
        fn dib_to_bmp_wraps_info_bitfields_and_v5_headers() {
            // 1x1 32bpp BI_RGB BITMAPINFOHEADER (40 bytes) + 4 pixel bytes.
            let mut dib_v1 = vec![0_u8; 44];
            dib_v1[0..4].copy_from_slice(&40_u32.to_le_bytes());
            dib_v1[4..8].copy_from_slice(&1_i32.to_le_bytes());
            dib_v1[8..12].copy_from_slice(&1_i32.to_le_bytes());
            dib_v1[12..14].copy_from_slice(&1_u16.to_le_bytes());
            dib_v1[14..16].copy_from_slice(&32_u16.to_le_bytes());
            let bmp_v1 = dib_to_bmp(&dib_v1).expect("valid BITMAPINFOHEADER DIB");
            assert_eq!(&bmp_v1[0..2], b"BM");
            assert_eq!(u32::from_le_bytes(bmp_v1[2..6].try_into().unwrap()), 58);
            assert_eq!(u32::from_le_bytes(bmp_v1[10..14].try_into().unwrap()), 54);

            // 1x1 32bpp BI_BITFIELDS BITMAPINFOHEADER (40 + 12 mask bytes) + 4 pixel bytes.
            let mut dib_bf = vec![0_u8; 56];
            dib_bf[0..4].copy_from_slice(&40_u32.to_le_bytes());
            dib_bf[14..16].copy_from_slice(&32_u16.to_le_bytes());
            dib_bf[16..20].copy_from_slice(&3_u32.to_le_bytes());
            let bmp_bf = dib_to_bmp(&dib_bf).expect("valid BI_BITFIELDS DIB");
            assert_eq!(u32::from_le_bytes(bmp_bf[10..14].try_into().unwrap()), 66);

            // 1x1 32bpp BITMAPV5HEADER (124 bytes, masks inside header) + 4 pixel bytes.
            let mut dib_v5 = vec![0_u8; 128];
            dib_v5[0..4].copy_from_slice(&124_u32.to_le_bytes());
            dib_v5[14..16].copy_from_slice(&32_u16.to_le_bytes());
            dib_v5[16..20].copy_from_slice(&3_u32.to_le_bytes());
            let bmp_v5 = dib_to_bmp(&dib_v5).expect("valid BITMAPV5HEADER DIB");
            assert_eq!(u32::from_le_bytes(bmp_v5[2..6].try_into().unwrap()), 142);
            assert_eq!(u32::from_le_bytes(bmp_v5[10..14].try_into().unwrap()), 138);

            // Headerless CF_DIB buffer should be normalized to a valid BM-prefixed BMP or PNG.
            let normalized = normalize_image_bytes(dib_v1, "bmp").unwrap().unwrap();
            assert!(
                normalized.extension == "png" || normalized.bytes.starts_with(b"BM"),
                "expected PNG or BM-prefixed BMP, got ext={}",
                normalized.extension
            );
        }

        #[test]
        fn html_local_file_uri_image_fallback_reads_temp_screenshot() {
            let temp = tempfile::tempdir().unwrap();
            let img_path = temp.path().join("wechat_screenshot.png");
            fs::write(&img_path, SAMPLE_PNG).unwrap();
            let file_url = url::Url::from_file_path(&img_path).unwrap().to_string();

            let mock = MockClipboard {
                formats: vec!["HTML Format".into()],
                has_html: true,
                html: Some(format!(
                    r#"<html><body><img src="{file_url}"></body></html>"#
                )),
                ..Default::default()
            };
            assert_eq!(
                capture_from_reader(&mock),
                CaptureReadResult::Captured(CapturedPayload::Image(CapturedImage {
                    bytes: SAMPLE_PNG.to_vec(),
                    extension: "png",
                }))
            );
        }

        #[test]
        fn clipboard_path_trims_control_chars_and_handles_uppercase_file_scheme() {
            #[cfg(windows)]
            {
                assert_eq!(
                    clipboard_path("FILE:///C:/tmp/shot%201.png\r\n".into()),
                    Some(PathBuf::from(r"C:\tmp\shot 1.png"))
                );
                assert_eq!(
                    clipboard_path("C:\\tmp\\shot.png\0".into()),
                    Some(PathBuf::from(r"C:\tmp\shot.png"))
                );
            }
            #[cfg(not(windows))]
            {
                assert_eq!(
                    clipboard_path("FILE:///tmp/shot%201.png\r\n".into()),
                    Some(PathBuf::from("/tmp/shot 1.png"))
                );
                assert_eq!(
                    clipboard_path("/tmp/shot.png\0".into()),
                    Some(PathBuf::from("/tmp/shot.png"))
                );
            }
        }

        #[test]
        fn drain_newer_event_does_not_clobber_valid_event_with_capture_failed() {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let image_path = PathBuf::from("/tmp/clipit-image-test.png");
            tx.send(LocalClipboardEvent::CaptureFailed {
                item_kind: SyncItemKind::Image,
                reason: "transient".into(),
            })
            .unwrap();

            let kept = drain_newer_event(
                LocalClipboardEvent::Image {
                    path: image_path.clone(),
                },
                &mut rx,
            );
            assert!(matches!(
                kept,
                LocalClipboardEvent::Image { path } if path == image_path
            ));
        }

        #[test]
        fn retry_clipboard_write_recovers_from_transient_contention() {
            let attempts = AtomicUsize::new(0);
            let result = retry_clipboard_write(|| {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    anyhow::bail!("clipboard busy");
                }
                Ok(())
            });
            assert!(result.is_ok());
            assert_eq!(attempts.load(Ordering::SeqCst), 3);
        }
    }
}

#[derive(Clone, Default)]
pub struct ClipboardBridge {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    state: std::sync::Arc<std::sync::Mutex<desktop::ClipboardState>>,
}

impl ClipboardBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_text(&self, text: &str) -> Result<()> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_text(self, text);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = text;
            bail!("当前平台不支持剪贴板同步")
        }
    }

    pub fn apply_files(&self, paths: &[PathBuf]) -> Result<()> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_files(self, paths);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = paths;
            bail!("当前平台不支持剪贴板同步")
        }
    }

    pub fn apply_image_file(&self, path: &Path) -> Result<ImageApplyMode> {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        return desktop::apply_image_file(self, path);
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = path;
            bail!("当前平台不支持剪贴板同步")
        }
    }
}

pub fn start(config: AppConfig, bridge: ClipboardBridge, feedback: FeedbackReporter) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    return desktop::start(config, bridge, feedback);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (config, bridge, feedback);
        bail!("当前平台不支持剪贴板同步")
    }
}
