<h1 align="center">
  <img src="docs/images/cover.png" width="100%" alt="ClipIt · 右键发到电脑，扫码存到手机。">
</h1>

<p align="center">
  <strong>Windows、Mac 和 Ubuntu Linux 在局域网内直接互传文件。</strong><br>
  不用账号或网盘，整个文件夹也能传。手机扫码下载，无需安装 App。
</p>

<p align="center">
  <a href="https://github.com/Diomchen/clip_it/releases/latest"><img src="docs/images/download.png" width="264" alt="下载 ClipIt（Windows、macOS、Ubuntu Linux）"></a>
</p>

<p align="center">
  <a href="#快速开始">快速开始</a> · <a href="#发到手机">手机扫码</a> · <a href="#跨电脑复制粘贴">复制粘贴</a> · <a href="#常见问题">常见问题</a>
</p>

![在 MacBook Air 上选中书房 PC，准备发送四个文件。右侧是手机扫码后看到的下载页。](docs/images/transfer.png)

**看黄线，就知道文件会发给谁。** 图里选中的是「书房 PC」，灰色虚线表示「客厅 Mac mini」已离线。点选电脑只会切换目标，点 **发送文件** 才会开始传输。如果目标掉线，ClipIt 不会改发给别的电脑。

## 快速开始

在[最新版下载页](https://github.com/Diomchen/clip_it/releases/latest)的 **Assets** 中选择对应的文件：

- **Windows 11（x64）**：把 `.exe` 放到固定目录，双击运行。
- **macOS（Apple Silicon 和 Intel）**：打开 `.dmg`，将 ClipIt 拖到「应用程序」并打开。
- **Ubuntu Linux（x86_64）**：下载 `.deb` 后运行 `sudo apt install ./ClipIt-<版本>-linux-x86_64.deb`；也可以解压 `.tar.gz` 后直接运行 `./clip-it`。在 GNOME 桌面里会使用系统托盘、Nautilus 右键菜单和登录自启动；在终端/SSH 中则自动退回无界面接收服务。

Windows、macOS 和 Ubuntu Linux 电脑互传时，两台电脑都要打开 ClipIt，并在接收端的系统托盘或菜单栏里确认状态为 **本机可接收**。Ubuntu GNOME 如果看不到托盘图标，请安装并启用 AppIndicator 扩展后重新登录：`sudo apt install gnome-shell-extension-appindicator`，然后运行 `gnome-extensions enable appindicatorsupport@rgcjonas.gmail.com`。在没有图形会话的终端/SSH 中运行 `clip-it` 仍会正常启动接收服务；只发给手机时，在电脑上打开 ClipIt 即可。

> [!IMPORTANT]
> 文件在设备间直接传输，**内容未加密**。请只在可信的家庭或办公网络中使用，不要在公共 Wi-Fi 上分享文件。

### 发到另一台电脑

1. 选中照片、视频或整个文件夹，右键选择 **使用 ClipIt 发送**。在 Ubuntu Nautilus 里，这一项位于 **Scripts** 子菜单；在 Mac 的 Finder 里位于 **快速操作** 下。
2. 在设备图上选中对方，核对 **发送至** 下的名称，点 **发送文件**。只有一台附近电脑时会自动选中，右键发送无需配对。
3. 首次接收时，在另一台电脑上确认。传完后，从托盘或菜单栏点 **打开接收目录** 查看文件。

图上没看到想选的电脑？点 **附近设备** 查看完整列表，或[按 IP 地址查找](docs/guide.md#连接排查)。

<details>
<summary>看看对方会收到什么</summary>

确认页会列出发送设备、文件名和总大小。临时收一次，选「仅本次允许」；如果是自己的另一台电脑，可以选「始终允许此设备」。

<img src="docs/images/receive.png" width="550" alt="接收确认页：查看来自 MacBook Air 的四个文件，选择仅本次允许、始终允许此设备或拒绝。">

</details>

### 发到手机

在电脑上右键选择 **使用 ClipIt 发送**，点右上角的 **扫码下载**。用同一局域网内的手机扫码，在浏览器里点文件名即可单独保存，也可以点 **下载全部文件（ZIP）**。超出 ZIP 格式限制时，只能逐个下载。

**从手机传到电脑：** 从托盘或菜单栏选择 **手机传文件…**，用手机扫描页面上的二维码，在手机浏览器里选择文件并点 **上传到电脑**。上传的文件保存在电脑的 `ClipIt/Phone/` 文件夹。也可以在右键打开的发送页里扫码，同一个页面既能下载电脑文件，也能上传手机文件。命令行可用 `clip-it phone`；如需同时分享电脑文件，运行 `clip-it phone <文件或文件夹>`。

**同一网络中拿到链接的人也能下载或上传。** 分享期间保持发送页或手机传文件页开启。关掉二维码不会停止分享，用完请点 **结束分享**，让链接立即失效。

## 跨电脑复制粘贴

在 Mac 的 Finder 里复制文件，等传输完成，就能在 Windows 资源管理器里粘贴。反过来也一样。首次使用需要做两步设置：

![自动发送设置：在附近设备中点「配对」，再在两台电脑上打开「复制文件、图片或文字时自动发送」。](docs/images/pairing.png)

1. **配对两台电脑。** 从托盘或菜单栏打开 **设置**，在图上选中对方，点 **配对设备**，或在 **附近设备** 列表中点 **配对**。在另一台电脑上点 **允许配对**。
2. **两端都开启自动发送。** 在各自的设置页点图中的本机或右上角的齿轮，开启 **复制文件、图片或文字时自动发送**，点 **保存设置**。

- **想只发给一台电脑？** 用右键发送。自动发送会把复制的纯文本、剪贴板图片、文件和文件夹发给**所有已双向配对、在线且开启同步的电脑**。截屏或“复制图片”产生的位图会作为图片同步（单张 PNG 上限 16 MiB）；也可以把图片保存成文件后复制文件。两端都需要运行支持图片剪贴板的版本。
- **配对后还要确认？** 配对决定复制时发给谁，接收策略决定谁能免确认。只对你信任的电脑选择「始终允许此设备」。

## 常见问题

<details>
<summary>重启后显示「本机可接收」，为什么找不到另一台电脑？</summary>

「本机可接收」只表示这台电脑的接收服务正常。先确认两台电脑都打开了 ClipIt，并且没有连接会隔离设备的访客 Wi-Fi。

打开对方的「设置」，点右上角的齿轮查看本机地址。在自己的发送页点 **附近设备 → 按 IP 地址查找**，输入完整地址，例如 `192.168.1.26:42490`。已配对设备会记住验证过的地址，下次即使收不到广播也会尝试直连。

如果一直显示「等待文件服务」，请退出重复运行的旧版，或按[连接排查指南](docs/guide.md#连接排查)检查端口和防火墙。

</details>

<details>
<summary>大文件传到一半断网了，需要从头再传吗？</summary>

电脑互传时，保留接收端的临时文件，网络恢复后重新选择同一批文件发给同一台电脑。文件没变，ClipIt 只会补传未完成的分块。手机浏览器下载不适用这项功能。

</details>

<details>
<summary>收到的文件放在哪里？</summary>

默认在系统「下载」目录下的 `ClipIt/Incoming-…/` 文件夹里，手机上传的文件在 `ClipIt/Phone/` 里。也可以直接从托盘或菜单栏选择 **打开接收目录**。

</details>

<details>
<summary>能关掉自动发送和登录启动，只保留右键发送吗？</summary>

可以。在「设置」中关闭「复制文件、图片或文字时自动发送」并保存，再从托盘或菜单栏取消勾选「登录时自动启动」。之后，接收文件前记得打开 ClipIt。

</details>

---

[使用指南与命令行](docs/guide.md) · [构建与发布](docs/development.md) · [局域网测速](docs/benchmarks.md) · [版本记录](https://github.com/Diomchen/clip_it/releases) · [反馈问题](https://github.com/Diomchen/clip_it/issues)
