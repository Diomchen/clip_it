# 构建与发布 ClipIt

[返回产品首页](../README.md) · [使用指南与命令行](guide.md) · [性能测试](benchmarks.md)

只想使用 ClipIt？请直接[下载安装包](https://github.com/Diomchen/clip_it/releases)。下面的步骤用于本地开发、测试和发布。

## 本地构建

使用 Rust stable 和 Cargo。桌面程序使用系统默认浏览器展示嵌入的面板，不捆绑 Electron 或 Chromium。发布构建启用 LTO 和符号剥离。

```sh
cargo build --locked
cargo build --release --locked
```

发布程序位于 `target/release/clip-it.exe`（Windows）或 `target/release/clip-it`（macOS、Linux）。Windows 和 macOS 的右键菜单会记录可执行文件的绝对路径，正式注册前请将程序放到固定位置。

## 验证

```sh
cargo fmt --all -- --check
cargo test --locked --all-targets --all-features
cargo clippy --locked --all-targets --all-features -- -D warnings
```

[恢复测试](../tests/recovery.rs)覆盖端口冲突、设备地址复用、托盘退出、关闭自动发送、端口变更和传输期间修改设置。

[面板测试](../scripts/check-panels.cjs)使用本机 Chrome、Node.js 和 `playwright-core`。完成 debug 构建后运行：

```sh
cargo build --locked
node scripts/check-panels.cjs
```

依赖的安装示例见 [CI 工作流](../.github/workflows/release.yml)。测试进程使用临时目录，以 `CLIP_IT_LOOPBACK_ONLY=1` 隔离局域网，设置 `CLIP_IT_NO_BROWSER=1` 将地址交给测试浏览器。需要检查桌面和手机布局时，可将 `CLIP_IT_SCREENSHOTS` 设为输出目录。发布截图前应替换分享二维码、令牌和真实设备信息。

## 本地打包

输出目录默认为 `dist/`。配置平台证书后，打包脚本会在归档前签名并验证应用或 EXE。

### macOS

在 Mac 上使用 [package-macos.sh](../scripts/package-macos.sh) 生成 DMG 和用于自动更新的 App ZIP。默认只构建当前 CPU 架构：

```bash
./scripts/package-macos.sh
```

如需同时支持 Apple Silicon 和 Intel，安装两个 Rust 目标并构建通用包：

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin
MACOS_TARGETS="aarch64-apple-darwin x86_64-apple-darwin" ./scripts/package-macos.sh
```

没有 Apple 证书时使用 ad-hoc 签名，不代表已完成 Apple 公证。生成的 `ClipIt-<版本>-macos-<架构>.dmg` 包含 `ClipIt.app` 和「应用程序」目录的快捷方式。

### Windows

在 Windows 上使用 PowerShell 执行 [package-windows.ps1](../scripts/package-windows.ps1)，生成独立的 x86_64 EXE、ZIP 和 SHA-256 校验文件：

```powershell
./scripts/package-windows.ps1
```

未配置证书的 EXE 不带 Authenticode 签名。

### Ubuntu Linux（x86_64）

在 Ubuntu x86_64 上使用 [package-linux.sh](../scripts/package-linux.sh) 生成 `.deb` 和便携式 `.tar.gz`。构建托盘和 AppIndicator 后端前先安装系统开发包：

```bash
sudo apt install libgtk-3-dev libxdo-dev libappindicator3-dev
./scripts/package-linux.sh
```

脚本会构建 `x86_64-unknown-linux-gnu` 发布版本，并生成：

- `dist/ClipIt-<版本>-linux-x86_64.deb`：安装到 `/usr/bin/clip-it`，依赖 Ubuntu 的 `libc6`、OpenSSL、GTK 3、libxdo、AppIndicator 运行库以及 `xdg-utils`；
- `dist/ClipIt-<版本>-linux-x86_64.tar.gz`：解压即可运行的便携包；
- 两个包各自对应的 `.sha256` 校验文件。

Linux 桌面版与 Windows/macOS 保持相同的默认使用方式：在 GNOME/KDE 等有图形会话时，直接运行 `clip-it` 会启动托盘、后台接收服务、文件管理器集成和登录自启动；在终端或 SSH 中没有图形会话时，会自动退回同一个接收服务的无界面模式。`clip-it serve` 始终是无界面模式，`clip-it --tray` 用于显式启动托盘。

Ubuntu GNOME 的 AppIndicator 扩展不是程序本身能随 `.deb` 安装的系统组件，需要在目标系统启用：

```bash
sudo apt install gnome-shell-extension-appindicator
gnome-extensions enable appindicatorsupport@rgcjonas.gmail.com
```

Linux 集成使用 XDG Autostart 和 Nautilus Scripts：右键菜单位于 `Scripts → 使用 ClipIt 发送`，不会安装 Nautilus 版本绑定的原生扩展，因此跨 Ubuntu 版本更稳定。剪贴板自动发送（纯文本、剪贴板图片、文件和文件夹）在 X11 和 Wayland 会话中都使用 `clipboard-rs`（启用其 `image` feature）；没有可用剪贴板会话时只禁用该项，不影响普通收发。

## GitHub Actions

[CI and packages](../.github/workflows/release.yml) 根据触发方式决定执行范围：

| 触发方式 | 运行内容 |
| --- | --- |
| Pull Request | Rust 格式检查，Linux、Windows、macOS 原生测试与 Clippy，以及 Linux 上的 Chrome 面板测试 |
| 推送 `main` 或手动运行 | 上述检查通过后构建 Windows x86_64、macOS 通用包和 Ubuntu Linux x86_64 包，保存为 Actions artifacts |
| 推送 `v*` 标签 | 额外核对 `Cargo.toml` 版本，构建三平台安装包、生成并签名更新清单，创建 GitHub Release |

macOS 检查和打包默认使用 `macos-26-intel`。如果该队列长时间拿不到构建机，可在仓库 **Settings → Secrets and variables → Actions → Variables** 中将 `MACOS_USE_ARM64` 设为 `true`，重新运行整个工作流，改用 `macos-26`。删除变量即可恢复默认值。两种构建机都要生成并校验同时含 `arm64` 和 `x86_64` 的通用程序。

发布前先确认版本号、`Cargo.lock`、测试结果和要发布的提交。标签必须与 `Cargo.toml` 的 `version` 完全匹配，前面加 `v`。下面的命令仅用于**尚未发布的新版本**，推送标签会触发公开发布流程。

```bash
VERSION=$(awk -F '"' '/^version *=/ {print $2; exit}' Cargo.toml)
git tag -a "v$VERSION" -m "ClipIt v$VERSION"
git push origin "refs/tags/v$VERSION"
```

### 签名配置

在仓库的 GitHub Actions Secrets 中配置凭据。不要将证书、私钥或密码写入仓库。

| 用途 | Secrets |
| --- | --- |
| 更新清单签名（标签发布必需） | `UPDATE_SIGNING_PRIVATE_KEY`，Ed25519 PKCS#8 PEM 格式。客户端只内置对应公钥。 |
| Apple Developer ID 签名 | `MACOS_CERTIFICATE_BASE64`（`.p12`）、`MACOS_CERTIFICATE_PASSWORD`、`MACOS_SIGN_IDENTITY` |
| Apple 公证 | `APPLE_ID`、`APPLE_APP_PASSWORD`、`APPLE_TEAM_ID`，需同时配置签名身份 |
| Windows Authenticode | `WINDOWS_CERTIFICATE_BASE64`（`.pfx`）、`WINDOWS_CERTIFICATE_PASSWORD` |

[清单生成脚本](../scripts/generate-update-manifest.py)按安装包文件名查找 Windows EXE 和 macOS 通用 App ZIP。修改打包命名时，需同步检查脚本和[客户端更新逻辑](../src/update.rs)。
