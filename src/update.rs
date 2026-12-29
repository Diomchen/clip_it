mod sources;

use sources::{GITHUB, Source};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant},
};

#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MANIFEST_URL: &str =
    "https://github.com/Diomchen/clip_it/releases/latest/download/update-manifest.json";
const SIGNATURE_URL: &str =
    "https://github.com/Diomchen/clip_it/releases/latest/download/update-manifest.sig";
const RELEASE_PREFIX: &str = "https://github.com/Diomchen/clip_it/releases/download/";
const USER_AGENT: &str = concat!("ClipIt/", env!("CARGO_PKG_VERSION"));
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 4096;
const MAX_UPDATE_BYTES: u64 = 512 * 1024 * 1024;

// The matching private key lives only in the GitHub Actions
// UPDATE_SIGNING_PRIVATE_KEY secret and is never stored in the repository.
const UPDATE_PUBLIC_KEY: [u8; 32] = [
    0x1d, 0xbc, 0x1e, 0x1f, 0xa4, 0x07, 0x59, 0x8f, 0x29, 0xc8, 0xc5, 0xf4, 0xd5, 0x5a, 0xae, 0x13,
    0x42, 0x5d, 0x14, 0xc9, 0x49, 0x55, 0xac, 0xd9, 0x6c, 0x4f, 0x12, 0x52, 0xdc, 0xa6, 0xc9, 0xe8,
];

#[derive(Clone, Debug, Deserialize)]
struct UpdateManifest {
    schema: u32,
    version: String,
    artifacts: BTreeMap<String, UpdateArtifact>,
}

#[derive(Clone, Debug, Deserialize)]
struct UpdateArtifact {
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub version: Version,
    artifact: UpdateArtifact,
    source: Source,
}

pub fn check_for_update() -> Result<Option<UpdateInfo>> {
    let agent = sources::agent()?;
    let current = Version::parse(env!("CARGO_PKG_VERSION")).context("当前版本号无效")?;
    sources::check(sources::mirrors(), |source| {
        // One budget per pair, including redirects. Reuse connections but never
        // pair a manifest from one source with a signature from another.
        let deadline = Instant::now() + Duration::from_secs(12);
        check_release(
            source,
            &current,
            platform_artifact_key,
            &UPDATE_PUBLIC_KEY,
            |url, limit| {
                let response = source.get(&agent, url, Some(deadline))?;
                read_small(response.into_reader(), limit)
            },
        )
    })
}

fn read_small(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        bail!("远端响应超过大小限制");
    }
    Ok(bytes)
}

fn check_release(
    source: Source,
    current: &Version,
    platform: fn() -> Result<&'static str>,
    public_key: &[u8; 32],
    fetch: impl Fn(&str, usize) -> Result<Vec<u8>>,
) -> Result<Option<UpdateInfo>> {
    let manifest_bytes = fetch(MANIFEST_URL, MAX_MANIFEST_BYTES).context("下载更新清单失败")?;
    let signature = fetch(SIGNATURE_URL, MAX_SIGNATURE_BYTES).context("下载更新签名失败")?;
    verify_manifest_with_key(&manifest_bytes, &signature, public_key)?;
    let manifest: UpdateManifest =
        serde_json::from_slice(&manifest_bytes).context("更新清单格式无效")?;
    if manifest.schema != 1 {
        bail!("不支持的更新清单版本 {}", manifest.schema);
    }
    let version = Version::parse(&manifest.version).context("更新版本号无效")?;
    if &version <= current {
        return Ok(None);
    }
    let key = platform()?;
    let artifact = manifest
        .artifacts
        .get(key)
        .with_context(|| format!("更新清单缺少当前平台安装包 {key}"))?
        .clone();
    validate_artifact(&artifact)?;
    if !artifact
        .url
        .starts_with(&format!("{RELEASE_PREFIX}v{version}/"))
    {
        bail!("安装包地址与更新版本不一致");
    }
    Ok(Some(UpdateInfo {
        version,
        artifact,
        source,
    }))
}

pub fn install_latest(config_dir: &Path, parent_pid: Option<u32>) -> Result<String> {
    let update = check_for_update()?.context("当前已是最新版本")?;
    install(config_dir, &update, parent_pid)
}

pub fn install(config_dir: &Path, update: &UpdateInfo, parent_pid: Option<u32>) -> Result<String> {
    let target_version = update.version.to_string();
    cleanup_old_updates_keeping(config_dir, Some(&target_version));
    let update_dir = config_dir.join("updates").join(&target_version);
    fs::create_dir_all(&update_dir).context("创建更新暂存目录失败")?;
    let destination = update_dir.join(validate_artifact(&update.artifact)?);
    let agent = sources::agent()?;
    download_artifact(update, &destination, sources::mirrors(), |source| {
        // The installer can be large. Retain the socket timeouts without the
        // short overall deadline used for metadata.
        Ok(source
            .get(&agent, &update.artifact.url, None)?
            .into_reader())
    })?;
    stage_install(&destination, &update_dir, parent_pid)?;
    Ok(target_version)
}

pub fn cleanup_old_updates(config_dir: &Path) {
    cleanup_old_updates_keeping(config_dir, None);
}

fn cleanup_old_updates_keeping(config_dir: &Path, keep_version: Option<&str>) {
    let updates_dir = config_dir.join("updates");
    let current_exe = std::env::current_exe().ok();
    cleanup_updates_dir(
        &updates_dir,
        env!("CARGO_PKG_VERSION"),
        keep_version,
        current_exe.as_deref(),
    );
}

fn cleanup_updates_dir(
    updates_dir: &Path,
    current_version: &str,
    keep_version: Option<&str>,
    current_exe: Option<&Path>,
) {
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return;
    };
    let canonical_exe = current_exe.map(|exe| fs::canonicalize(exe).unwrap_or_else(|_| exe.into()));
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == current_version || keep_version.is_some_and(|keep| name_str == keep) {
            continue;
        }
        if let Some(exe) = canonical_exe.as_deref() {
            let canonical_entry = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if exe.starts_with(&canonical_entry) {
                continue;
            }
        }
        if let Ok(meta) = entry.file_type() {
            if meta.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn verify_manifest_with_key(
    manifest: &[u8],
    signature_text: &[u8],
    public_key: &[u8; 32],
) -> Result<()> {
    let encoded = std::str::from_utf8(signature_text)
        .context("更新签名不是 UTF-8")?
        .trim();
    let signature_bytes = STANDARD.decode(encoded).context("更新签名编码无效")?;
    let signature = Signature::from_slice(&signature_bytes).context("更新签名长度无效")?;
    let verifying_key = VerifyingKey::from_bytes(public_key).context("更新公钥无效")?;
    verifying_key
        .verify(manifest, &signature)
        .context("更新清单签名验证失败")
}

fn validate_artifact(artifact: &UpdateArtifact) -> Result<&str> {
    let (tag, filename) = artifact
        .url
        .strip_prefix(RELEASE_PREFIX)
        .and_then(|path| path.split_once('/'))
        .context("更新下载地址不受信任")?;
    let safe_segment = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'+'))
    };
    if !tag.starts_with('v') || !safe_segment(tag) || !safe_segment(filename) {
        bail!("更新安装包路径无效");
    }
    if artifact.size == 0 || artifact.size > MAX_UPDATE_BYTES {
        bail!("更新安装包大小无效");
    }
    if artifact.sha256.len() != 64 || !artifact.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("更新安装包 SHA-256 无效");
    }
    Ok(filename)
}

fn download_artifact<R: Read>(
    update: &UpdateInfo,
    destination: &Path,
    backups: &[Source],
    fetch: impl Fn(Source) -> Result<R>,
) -> Result<()> {
    let artifact = &update.artifact;
    validate_artifact(artifact)?;
    let directory = destination.parent().context("更新暂存目录无效")?;
    // Allow an interrupted installation to reuse a previously verified file,
    // but never trust the staging directory or cached size on its own.
    if fs::symlink_metadata(destination).is_ok_and(|m| m.is_file() && m.len() == artifact.size)
        && sha256_file(destination)?.eq_ignore_ascii_case(&artifact.sha256)
    {
        return Ok(());
    }
    let mut failures = Vec::new();
    let candidates = std::iter::once(update.source).chain(
        std::iter::once(GITHUB)
            .chain(backups.iter().copied())
            .filter(|&s| s != update.source),
    );
    for source in candidates {
        // A failed attempt cannot leave partial bytes for the next source or
        // overwrite an existing installer. Only persist after both checks pass.
        let mut temp =
            tempfile::NamedTempFile::new_in(directory).context("创建更新临时文件失败")?;
        let result = (|| -> Result<()> {
            let mut reader = fetch(source)?.take(artifact.size + 1);
            let copied = std::io::copy(&mut reader, &mut temp).context("读取更新安装包失败")?;
            temp.flush()?;
            if copied != artifact.size {
                bail!("更新安装包大小与签名清单不一致");
            }
            if !sha256_file(temp.path())?.eq_ignore_ascii_case(&artifact.sha256) {
                bail!("更新安装包 SHA-256 校验失败");
            }
            Ok(())
        })();
        if let Err(error) = result {
            failures.push(format!("{}: {error:#}", source.0));
            continue;
        }
        temp.persist(destination).context("保存更新安装包失败")?;
        return Ok(());
    }
    bail!("所有更新源下载失败：{}", failures.join("；"))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let length = file.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(target_os = "windows")]
fn platform_artifact_key() -> Result<&'static str> {
    if cfg!(target_arch = "x86_64") {
        Ok("windows-x86_64-exe")
    } else {
        bail!("当前 Windows 架构尚不支持自动更新")
    }
}

#[cfg(target_os = "macos")]
fn platform_artifact_key() -> Result<&'static str> {
    Ok("macos-universal-zip")
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_artifact_key() -> Result<&'static str> {
    bail!("当前平台尚不支持自动更新")
}

#[cfg(target_os = "windows")]
fn stage_install(artifact: &Path, update_dir: &Path, parent_pid: Option<u32>) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let executable = std::env::current_exe().context("无法确定当前程序路径")?;
    let script = update_dir.join("install-update.ps1");
    fs::write(
        &script,
        r#"param([int]$ParentPid,[int]$UpdaterPid,[string]$Source,[string]$Destination)
$ErrorActionPreference = 'Stop'
if ($ParentPid -gt 0) { Stop-Process -Id $ParentPid -Force -ErrorAction SilentlyContinue }
Get-Process -ErrorAction SilentlyContinue | ForEach-Object {
  try {
    if ($_.Id -ne $UpdaterPid -and $_.Path -ieq $Destination) {
      Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
    }
  } catch {}
}
Wait-Process -Id $UpdaterPid -ErrorAction SilentlyContinue
for ($attempt = 0; $attempt -lt 30; $attempt++) {
  try { Copy-Item -LiteralPath $Source -Destination $Destination -Force; break }
  catch { if ($attempt -eq 29) { throw }; Start-Sleep -Milliseconds 300 }
}
Start-Process -FilePath $Destination
Remove-Item -LiteralPath $Source -Force -ErrorAction SilentlyContinue
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
"#,
    )?;
    let mut command = Command::new("powershell.exe");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script)
        .arg("-ParentPid")
        .arg(parent_pid.unwrap_or(0).to_string())
        .arg("-UpdaterPid")
        .arg(std::process::id().to_string())
        .arg("-Source")
        .arg(artifact)
        .arg("-Destination")
        .arg(executable)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("启动 Windows 更新安装器失败")?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn stage_install(artifact: &Path, update_dir: &Path, parent_pid: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let executable = std::env::current_exe().context("无法确定当前程序路径")?;
    let bundle = executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .context("当前程序不在 ClipIt.app 中，无法自动替换")?
        .to_path_buf();
    let extracted = update_dir.join("extracted");
    if extracted.exists() {
        fs::remove_dir_all(&extracted).context("清理旧更新解压目录失败")?;
    }
    fs::create_dir_all(&extracted)?;
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(artifact)
        .arg(&extracted)
        .status()
        .context("解压 macOS 更新失败")?;
    if !status.success() {
        bail!("解压 macOS 更新失败");
    }
    let source = extracted.join("ClipIt.app");
    if !source.join("Contents/MacOS/clip-it").is_file()
        || !Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&source)
            .status()?
            .success()
    {
        bail!("macOS 更新包缺少有效的 ClipIt.app");
    }
    let script = update_dir.join("install-update.sh");
    fs::write(
        &script,
        r#"#!/bin/zsh
set -eu
parent_pid="$1"
updater_pid="$2"
source_app="$3"
destination_app="$4"
backup_app="${destination_app}.clipit-backup-$$"
[[ -w "${destination_app:h}" && ! -e "$backup_app" ]] || { echo '无法替换应用，请检查安装位置和权限' >&2; exit 1; }
printf R
exec 1>/dev/null
if [[ "$parent_pid" != "0" ]]; then kill "$parent_pid" 2>/dev/null || true; fi
while kill -0 "$updater_pid" 2>/dev/null; do sleep 0.2; done
mv "$destination_app" "$backup_app"
if ditto "$source_app" "$destination_app" && open "$destination_app"; then
  rm -rf "$backup_app"
else
  rm -rf "$destination_app"
  mv "$backup_app" "$destination_app"
  exit 1
fi
rm -rf "$(dirname "$source_app")"
rm -f "$0"
"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    let mut command = Command::new(&script);
    command
        .arg(parent_pid.unwrap_or(0).to_string())
        .arg(std::process::id().to_string())
        .arg(source)
        .arg(bundle)
        .stderr(fs::File::create(update_dir.join("install.log"))?);
    start_macos_installer(command)
}

#[cfg(target_os = "macos")]
fn start_macos_installer(mut command: Command) -> Result<()> {
    use std::os::{
        fd::OwnedFd,
        unix::{net::UnixStream, process::CommandExt},
    };

    // launchd cleans up the login agent's process group when the tray exits.
    // Keep the installer independent, and wait for the script itself (not just
    // spawn) to confirm that it actually started and can replace the bundle.
    let (mut ready, writer) = UnixStream::pair()?;
    ready.set_read_timeout(Some(Duration::from_secs(20)))?;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .context("启动 macOS 更新安装器失败")?;
    drop(command);
    let mut signal = [0];
    if ready.read_exact(&mut signal).is_err() || signal[0] != b'R' {
        let _ = child.kill();
        let _ = child.wait();
        bail!("macOS 更新安装器未就绪，请检查安装位置、权限和 install.log");
    }
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn stage_install(_artifact: &Path, _update_dir: &Path, _parent_pid: Option<u32>) -> Result<()> {
    bail!("当前平台尚不支持自动安装更新")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn accepts_valid_manifest_signature_and_rejects_tampering() {
        let signing = SigningKey::from_bytes(&[7_u8; 32]);
        let manifest = br#"{"schema":1,"version":"9.9.9","artifacts":{}}"#;
        let signature = STANDARD.encode(signing.sign(manifest).to_bytes());
        let public = signing.verifying_key().to_bytes();

        assert!(verify_manifest_with_key(manifest, signature.as_bytes(), &public).is_ok());
        assert!(verify_manifest_with_key(b"tampered", signature.as_bytes(), &public).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tray_must_not_exit_if_installer_dies_before_ready() {
        let mut command = Command::new("/bin/zsh");
        command.args(["-c", "exit 1"]);
        assert!(start_macos_installer(command).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn installer_acknowledges_from_its_own_process_group() {
        let mut command = Command::new("/bin/zsh");
        command.args([
            "-c",
            r#"[[ $(/bin/ps -p $$ -o pgid=) -eq $$ ]] && printf R"#,
        ]);
        start_macos_installer(command).unwrap();
    }

    const BACKUPS: &[Source] = &[Source("one"), Source("two"), Source("three")];

    fn signed_release(source: Source, version: &str, corrupt: bool) -> Result<Option<UpdateInfo>> {
        let signer = SigningKey::from_bytes(&[9; 32]);
        let bytes = serde_json::to_vec(&serde_json::json!({
            "schema": 1, "version": version, "artifacts": {
                "test": { "url":format!("{RELEASE_PREFIX}v{version}/app.zip"), "size":4,
                          "sha256":format!("{:x}", Sha256::digest(b"good")) }
            }
        }))?;
        let sig = signer.sign(if corrupt { b"wrong release" } else { &bytes });
        check_release(
            source,
            &Version::new(1, 0, 0),
            || Ok("test"),
            &signer.verifying_key().to_bytes(),
            |url, _| match url {
                MANIFEST_URL => Ok(bytes.clone()),
                SIGNATURE_URL => Ok(STANDARD.encode(sig.to_bytes()).into_bytes()),
                _ => panic!("unexpected metadata URL"),
            },
        )
    }

    #[test]
    fn origin_success_does_not_contact_mirrors_or_downgrade() {
        let result = sources::check(BACKUPS, |source| {
            assert_eq!(source, GITHUB);
            signed_release(source, "0.9.0", false)
        })
        .unwrap();
        assert!(result.is_none());
        assert!(sources::check(&[], |_| bail!("offline")).is_err());
    }

    #[test]
    fn unreachable_origin_uses_highest_verified_backup_not_stale_or_forged_data() {
        let update = sources::check(BACKUPS, |source| match source.0 {
            "github.com" => bail!("timeout"),
            "one" => signed_release(source, "1.10.0", false),
            "two" => signed_release(source, "99.0.0", true),
            _ => signed_release(source, "1.9.0", false),
        })
        .unwrap()
        .unwrap();
        assert_eq!(update.source, BACKUPS[0]);
        assert_eq!(update.version, Version::new(1, 10, 0));
        assert!(read_small(&b"12345"[..], 4).is_err());
    }

    #[test]
    fn signatures_from_different_sources_cannot_be_combined() {
        let signing = SigningKey::from_bytes(&[7; 32]);
        let bytes = br#"{"schema":1,"version":"1.0.0","artifacts":{}}"#;
        let result = sources::check(BACKUPS, |source| {
            check_release(
                source,
                &Version::new(1, 0, 0),
                || Ok("test"),
                &signing.verifying_key().to_bytes(),
                |url, _| match (source, url) {
                    (GITHUB, MANIFEST_URL) => Ok(bytes.to_vec()),
                    (GITHUB, _) => bail!("missing signature"),
                    (_, MANIFEST_URL) => Ok(b"mirror error page".to_vec()),
                    _ => Ok(STANDARD.encode(signing.sign(bytes).to_bytes()).into_bytes()),
                },
            )
        });
        let message = result.unwrap_err().to_string();
        assert!(message.contains("下载更新签名失败"));
        assert!(message.contains("签名验证失败"));
    }

    #[test]
    fn download_retries_network_size_and_hash_failures_and_rechecks_cache() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("app.zip");
        let update = signed_release(BACKUPS[1], "1.1.0", false).unwrap().unwrap();
        fs::write(&target, b"fake").unwrap();
        let attempts = std::cell::RefCell::new(Vec::new());
        download_artifact(&update, &target, BACKUPS, |source| {
            attempts.borrow_mut().push(source);
            match source.0 {
                "two" => bail!("offline"),
                "github.com" => Ok(&b"short"[..]),
                "one" => Ok(&b"fake"[..]),
                _ => Ok(&b"good"[..]),
            }
        })
        .unwrap();
        assert_eq!(
            *attempts.borrow(),
            [BACKUPS[1], GITHUB, BACKUPS[0], BACKUPS[2]]
        );
        assert_eq!(fs::read(&target).unwrap(), b"good");
        download_artifact(&update, &target, BACKUPS, |_| -> Result<&[u8]> {
            panic!("valid cache")
        })
        .unwrap();
        assert_eq!(temp.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn failed_download_never_replaces_existing_file_or_leaves_a_partial() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("app.zip");
        fs::write(&target, b"old").unwrap();
        let update = signed_release(GITHUB, "1.1.0", false).unwrap().unwrap();
        let result = download_artifact(&update, &target, BACKUPS, |_| Ok(&b"fake"[..]));
        assert!(result.unwrap_err().to_string().contains("SHA-256"));
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert_eq!(temp.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn rejects_untrusted_or_malformed_artifacts() {
        let mut artifact = UpdateArtifact {
            url: "https://example.com/update.exe".into(),
            sha256: "0".repeat(64),
            size: 1,
        };
        assert!(validate_artifact(&artifact).is_err());
        artifact.url = "https://github.com/Diomchen/clip_it/releases/download/v1/update.exe".into();
        assert!(validate_artifact(&artifact).is_ok());
        artifact.sha256 = "not-a-hash".into();
        assert!(validate_artifact(&artifact).is_err());
    }

    #[test]
    fn only_canonical_release_paths_can_be_forwarded_to_mirrors() {
        for path in [
            "../other/update.exe",
            "v1/..",
            "v1/a/b",
            "v1/a?token=s",
            "v1/a#b",
            "v1/%2e%2e",
            "v1/a\\b",
        ] {
            let artifact = UpdateArtifact {
                url: format!("https://github.com/Diomchen/clip_it/releases/download/{path}"),
                sha256: "0".repeat(64),
                size: 1,
            };
            assert!(validate_artifact(&artifact).is_err(), "{path}");
        }
    }

    #[test]
    fn cleanup_updates_dir_removes_stale_versions_and_preserves_current_keep_and_running_exe() {
        let temp = tempfile::tempdir().unwrap();
        let updates_dir = temp.path().join("updates");
        let old_dir = updates_dir.join("0.7.0");
        let current_dir = updates_dir.join("0.8.5");
        let staging_dir = updates_dir.join("0.9.0");
        let running_dir = updates_dir.join("0.8.4-running");
        let stray_file = updates_dir.join("stale.tmp");

        fs::create_dir_all(&old_dir).unwrap();
        fs::write(old_dir.join("ClipIt.zip"), b"old payload").unwrap();
        fs::create_dir_all(&current_dir).unwrap();
        fs::write(current_dir.join("install.log"), b"ok").unwrap();
        fs::create_dir_all(&staging_dir).unwrap();
        fs::write(staging_dir.join("ClipIt.zip"), b"staging").unwrap();
        fs::create_dir_all(running_dir.join("bin")).unwrap();
        let running_exe = running_dir.join("bin").join("clip-it");
        fs::write(&running_exe, b"binary").unwrap();
        fs::write(&stray_file, b"stray").unwrap();

        cleanup_updates_dir(&updates_dir, "0.8.5", Some("0.9.0"), Some(&running_exe));

        assert!(!old_dir.exists(), "old update dir should be removed");
        assert!(!stray_file.exists(), "stray file should be removed");
        assert!(current_dir.exists(), "current version dir must be kept");
        assert!(staging_dir.exists(), "active staging dir must be kept");
        assert!(
            running_exe.exists(),
            "directory containing current executable must never be removed"
        );
    }
}
