# ClipIt

ClipIt 是一个用 Rust 编写的轻量局域网文件传输工具。发送入口位于 Windows
资源管理器或 macOS Finder 的文件右键菜单；设备选择界面使用仅绑定
`127.0.0.1` 的临时网页，因此不需要打包 Chromium、Electron 或大型 GUI 框架。

> 当前是可运行的 MVP，定位为可信私有局域网工具。文件内容不加密，以降低 CPU、
> 协议和程序体积开销；请勿在公共 Wi-Fi、访客网络或不可信局域网中使用。
> BLAKE3 在这里用于发现传输损坏，不提供身份认证或防窃听能力。

## 特性

- 单个 Rust 可执行文件，release 配置启用 LTO、strip 和体积优化。
- 文件和目录递归传输，32 MiB 分块、4 条并发流，不把完整文件读入内存。
- UDP 组播与局域网广播自动发现设备；TCP 并行发送缺失分块。
- 接收端持久化 `.clipit-resume.json`，重试时只补缺失分块；每块通过 BLAKE3
  校验后再完成原子改名。
- 拒绝绝对路径、`..`、Windows 盘符和反斜线等不安全远端路径。
- Windows 11 原生顶层右键菜单写入当前用户注册表，无需管理员权限。
- macOS 使用当前用户的 Finder 快速操作，无需系统扩展。
- 未信任设备发送前在仅绑定本机的网页中确认，可选择仅本次或永久允许。
- 支持可信设备白名单，以及确认、仅可信设备、全部接受三种接收策略。
- Windows 系统托盘 / macOS 菜单栏显示运行状态，可重启服务、修改设置和开机启动。
- 可选：复制文件或目录时自动传给已配对的在线设备。不监听键鼠，不传文本或内存截图。
- 发送页内置二维码：同一 Wi-Fi 的手机用浏览器扫码即可逐个下载或流式打包
  ZIP（stored 不压缩），无需安装任何 App；链接含会话令牌，会话结束即失效。
- 中文设置和发送面板，显示本机接收状态、对端可达性和配对状态，支持按 IP 地址查找。
- 每台设备可自定义 Emoji 节点图标和显示名称，并通过局域网发现同步展示。
- 托盘自动检查 GitHub Release；更新清单经 Ed25519 验签，安装包再校验
  SHA-256 和大小后自动替换并重启。

## 与 Synergy 3 / LocalSend 共存

ClipIt 没有调用或修改它们的进程、配置、剪贴板、服务发现或端口：

| 功能 | ClipIt |
|---|---:|
| 设备发现 | UDP 组播 `239.255.42.89:42489` + 局域网广播 |
| 文件传输 | TCP `0.0.0.0:42490` |
| 本地选择页 | 随机 `127.0.0.1` 临时端口 |
| 手机扫码分享 | 本机局域网 IP 的随机临时端口（仅本次发送会话有效，令牌保护） |
| 配置目录 | 系统配置目录下的 `clip-it/` |

手机扫码分享会自动优先选择私有网段（RFC1918）网卡地址，避免 VPN/TUN 虚拟
网卡劫持二维码链接；如自动探测仍不正确，可用环境变量 `CLIP_IT_PHONE_IP`
指定二维码中使用的本机 IP。首次使用时若系统防火墙弹出询问，请允许 ClipIt
在专用网络中通信。

LocalSend 通常使用 `53317`，Synergy 通常使用 `24800`；ClipIt 不占用这些端口。

## 构建

```powershell
cargo build --release
```

生成的程序位于 `target/release/clip-it.exe`（Windows）或
`target/release/clip-it`（macOS）。正式安装右键菜单前，请先把它复制到不会移动
的用户程序目录，因为菜单会记录当前可执行文件的绝对路径。

### 安装包

macOS 在本机生成 DMG（默认生成当前 CPU 架构）：

```bash
./scripts/package-macos.sh
```

生成的 `dist/ClipIt-<版本>-macos-<架构>.dmg` 内含 `ClipIt.app` 和应用程序目录
快捷方式，同时生成供自动更新使用的 App ZIP。把应用拖到 Applications 后双击，
程序会自动安装 Finder 右键快速操作、启用登录启动并进入菜单栏，无需执行终端命令。

Windows 可在 PowerShell 中运行 `./scripts/package-windows.ps1`，生成独立 EXE、ZIP
和 SHA-256 校验文件。所有安装包都在 `dist/` 下；未配置代码签名的构建为未签名
版本，macOS 首次启动时需要右键应用并选择“打开”。配置平台证书后，打包脚本会在
归档前签名并验证应用或 EXE。

## GitHub CI/CD

`.github/workflows/release.yml` 会在 PR 上执行格式检查，在 Linux、Windows、macOS 原生运行测试与 Clippy，并在 Linux 上使用 Chrome 验证文件传输面板。推送到
`main` 或手动触发时构建 Windows x86_64 EXE/ZIP 和 macOS arm64+x86_64 通用
DMG/App ZIP，并保存为 Actions artifacts。推送与 `Cargo.toml` 版本对应的标签会生成
Ed25519 签名更新清单并自动创建 GitHub Release：

```bash
git tag v0.7.0
git push origin v0.7.0
```

无 Apple 证书也能构建 ad-hoc 签名的 DMG。若需要公开分发时的 Developer ID
签名和 Apple 公证，请在仓库 Actions secrets 中配置：

- `MACOS_CERTIFICATE_BASE64`：Developer ID Application `.p12` 的 Base64 内容
- `MACOS_CERTIFICATE_PASSWORD`：`.p12` 密码
- `MACOS_SIGN_IDENTITY`：完整签名身份，例如 `Developer ID Application: ...`
- `APPLE_ID`、`APPLE_APP_PASSWORD`、`APPLE_TEAM_ID`：Apple 公证凭据

Windows Authenticode 签名使用：

- `WINDOWS_CERTIFICATE_BASE64`：代码签名 `.pfx` 的 Base64 内容
- `WINDOWS_CERTIFICATE_PASSWORD`：`.pfx` 密码

标签发布还要求 `UPDATE_SIGNING_PRIVATE_KEY` 为 Ed25519 PKCS#8 PEM。客户端只内置
对应公钥；私钥不得提交到仓库。本仓库的专用私钥已配置为 GitHub Actions Secret。

## 使用

首次启动 `clip-it` 或双击 `ClipIt.app` 会自动安装文件右键菜单、启用登录启动，
进入托盘/菜单栏模式并启动后台接收服务。菜单中可以查看状态、打开接收目录、
重启服务、修改设置和配置登录启动。手动关闭登录启动后，下次打开应用不会自动重新启用。

需要在终端以前台方式运行时使用：

```powershell
clip-it serve
```

无人值守设备可只允许可信列表，或显式恢复旧版的全部接收行为：

```powershell
clip-it serve --receive-policy trusted-only
clip-it serve --receive-policy accept-all
```

设置页仅绑定 `127.0.0.1`，可从托盘打开，也可以运行：

```powershell
clip-it configure
clip-it startup install
clip-it startup remove
clip-it startup status
```

从托盘打开设置，可修改图标、设备名、文件端口、接收策略和复制文件同步开关。
通过托盘或 `configure` 保存后，托盘管理的服务会自动应用设置。改名、换图标或调整接收策略
不会中断已经确认的传输；更换端口或切换自动发送时会重启服务，请等传输完成后再保存。
如果是手动运行的前台 `serve`，需要自行重启。

### 重启后无法传输时

1. 两台电脑都更新到同一版本，退出旧托盘和手动运行的 `serve`，只启动一份应用。
   升级沿用设备 ID、接收策略、信任与有效配对；保存设置时会丢弃旧版已废弃的字段。
   旧版 v4 对端只能通过广播发现后手动发送，按 IP 查找和自动发送需要双方都升级。
2. 托盘「本机可接收」只表示本机进程通过了文件协议检查，不等于对方已上线。
   端口临时被占用时服务会自动重试；子进程退出后托盘会自动拉起。若持续等待，
   检查端口占用，或在设置中换一个未使用的 TCP 端口，并检查配置目录的 `service.log`。
3. 打开设置或右键发送，查看「附近设备」。如果看不到对方，用「按 IP 地址查找」输入
   对方设置页显示的地址和端口。已配对设备会尝试上次的地址，并核对设备 UUID；
   如 IP 已变更且广播不可用，需重新输入地址。检查两台机器的防火墙和访客网络隔离。
4. 右键发送不要求配对。若仅复制文件不生效，检查双方的开关、配对和接收策略。
   配对到期或仅有一方保存配对时，在设置页重新配对即可。

### 自动更新

托盘/菜单栏启动后会在后台检查最新 GitHub Release。有新版本时，菜单中的“检查
更新”会变为“安装更新 vX.Y.Z”；点击后下载、验证、替换当前程序并自动重启。也可
在终端中检查或安装：

```powershell
clip-it update check
clip-it update install
```

更新流程先验证 Ed25519 签名清单，只接受本项目 GitHub Release 地址，再核对文件
大小和 SHA-256。Windows 更新独立 EXE，macOS 更新整个 `ClipIt.app`，替换失败会
保留或恢复原应用。

### 复制文件时自动发送

- 在设置页点击「配对」，另一台电脑需点击「允许配对」。连接有效期为 7 天，双方在线且
  互相确认时会续期。断开连接会同步到对方；对方离线时也可移除本机配对。
- 双方开启「复制文件时自动发送」后，复制普通文件或文件夹会自动发给**所有双向配对且在线的设备**。
  接收完成后可在 Finder 或资源管理器中粘贴。无需此功能时请关闭开关，改用右键发送。
- 同步只处理文件路径（包括图片文件），不读取剪贴板的文本或截图位图。
- 配对并不授予免确认权限。手动和自动传输都遵守接收策略；需要免确认时，先在接收端
  选择「始终允许此设备」。仅可信模式下请先将对方加入可信列表。

查看设备、直接发送：

```powershell
clip-it devices
clip-it send --device MY-MAC .\video.mp4 .\photos
# 或跳过发现
clip-it send --to 192.168.1.20:42490 .\video.mp4
```

相同文件中断后重新执行同一条发送命令，ClipIt 会使用稳定传输 ID 读取接收端断点
状态，并仅发送尚未完成的 32 MiB 分块。文件大小或修改时间变化时会自动建立新的
传输会话。

### 10/25 GbE 吞吐基准

基准命令只测试内存到内存的 TCP 吞吐，不写磁盘。10 GbE 建议使用 4 GiB 和 4 条流，
25 GbE 建议使用 16 GiB 和 8 条流：

```powershell
clip-it benchmark --device MY-PC --size-gib 4 --streams 4
clip-it benchmark --to 192.168.1.20:42490 --size-gib 16 --streams 8
```

完整测试矩阵、系统调优建议和结果记录方式见
[`docs/benchmarks.md`](docs/benchmarks.md)。

`devices` 输出包含设备 UUID。可以预先管理接收端的可信设备列表：

```powershell
clip-it trust list
clip-it trust add 550e8400-e29b-41d4-a716-446655440000 --name MY-PC
clip-it trust remove 550e8400-e29b-41d4-a716-446655440000
clip-it trust clear
```

也可以在接收确认页点击“始终允许此设备”。可信列表保存在配置目录的
`trusted-devices.json`。设备 UUID 和名称由发送端自行声明，未做密码学认证；该机制
用于避免可信局域网中的误发，不能防御主动伪装设备。

安装当前用户的右键菜单 / Finder 快速操作：

```powershell
clip-it integrate install
clip-it integrate remove
```

右键选择“使用 ClipIt 发送”后，默认浏览器会打开一个仅本机可访问的设备选择页。
接收文件保存在用户下载目录的 `ClipIt/Incoming-<随机ID>/` 中。

测试或便携运行时可通过 `CLIP_IT_CONFIG_DIR` 和 `CLIP_IT_DOWNLOAD_DIR` 覆盖配置、
接收目录；默认用户不需要设置它们。

如果组播被路由器或系统防火墙拦截，仍可通过 `--to IP:42490` 直接传输。首次运行
时需要允许系统防火墙放行专用网络上的 UDP `42489` 和 TCP `42490`。

## 验证

```powershell
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets --all-features -- -D warnings
```

浏览器测试需要本机 Chrome、Node.js 和 `playwright-core`（CI 的安装命令见 `.github/workflows/release.yml`）。
运行 `cargo build --locked` 后执行 `node scripts/check-panels.cjs`。测试进程使用临时目录，
设置 `CLIP_IT_LOOPBACK_ONLY=1` 隔离服务和设备发现，`CLIP_IT_NO_BROWSER=1` 将链接交给测试浏览器。
不要共享带令牌的控制页和下载页地址。
