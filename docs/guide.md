# ClipIt 使用指南

[返回产品首页](../README.md) · [下载桌面版](https://github.com/Diomchen/clip_it/releases) · [从源码构建](development.md)

日常传文件不需要终端。首次启动会安装当前用户的右键菜单，启用登录启动，并在 Windows 系统托盘或 macOS 菜单栏启动接收服务。你可以在菜单里查看状态、打开接收目录、重启服务、检查更新或关闭登录启动。手动关闭后，下次打开应用不会把它重新开启。

## 设置与接收权限

在托盘或菜单栏打开「设置」，可以修改设备名称、图标、传输端口、接收策略和自动发送开关。设备名称和图标会展示给同一局域网内的其他 ClipIt 用户。

| 接收策略 | 未信任设备发来文件时 | 适合的场景 |
| --- | --- | --- |
| 未知设备需确认（默认） | 弹出确认页，可拒绝、仅允许这次或始终允许 | 日常使用 |
| 仅接收可信设备的文件 | 直接拒绝 | 预先添加好可信设备的常用电脑 |
| 自动接收所有设备的文件 | 不询问，直接接收 | 仅适用于完全受控的私有网络 |

**配对和信任是两件事。** 配对用于复制文件时自动发送，需要对方确认。接收信任用于跳过逐次确认。两种传输方式都遵守接收策略。设备 UUID 和名称由对方自行声明，不能作为密码学身份证明；传输内容未加密。

- 配对有效期为 7 天。双方在线且互认时会续期；到期后需要重新配对。断开时会通知在线的对端，对方离线时也可以移除本机记录。
- 自动发送只处理文件和文件夹，包括保存到磁盘的图片。符号链接和特殊文件会跳过。接收成功后，文件会写入接收目录，并放进接收端的系统剪贴板以供粘贴。
- 托盘管理的服务会自动应用更改。改名、换图标或调整接收策略不会打断已确认的传输；更换端口或切换自动发送时会重启服务，请等传输完成再保存。手动运行的 `serve` 需要自行重启。

## 连接排查

| 现象 | 建议操作 |
| --- | --- |
| 一直显示「等待文件服务」 | 退出旧版托盘和多余的 `serve` 进程。端口暂时被占用时服务会重试；持续冲突时在设置里换一个空闲的 TCP 端口。查看配置目录下的 `service.log` 了解详情。 |
| 本机可接收，附近没有设备 | 确认双方网络可互访，允许 ClipIt 通过专用网络防火墙。检查路由器的访客隔离以及 VPN。尝试输入对方设置页显示的 `IPv4:端口` 直连。 |
| 重启或更换 Wi-Fi 后找不到已配对设备 | ClipIt 会核对缓存地址对应的设备 UUID。如果地址变了且广播不可用，用「按 IP 地址查找」输入新地址。 |
| 右键能发，复制文件却没反应 | 在双方分别检查配对状态和自动发送开关。若显示「对方未配对」，重新配对。若接收端使用仅可信模式，先将发送端加入可信列表。 |
| 手机扫码后打不开 | 打开发送页并保持分享，确认手机和电脑在同一局域网。检查防火墙是否允许手机访问分享端口；多网卡电脑可用 `CLIP_IT_PHONE_IP` 指定本机局域网地址。 |
| 手机没有「下载全部文件（ZIP）」按钮 | 手机分享采用流式 ZIP32，不压缩。文件大小、条目数或归档偏移超过格式限制时，只提供单文件下载。 |

两台电脑建议使用相同版本。升级会保留设备 ID、接收策略、信任与有效配对。旧版 v4 接收端可以经广播发现后手动发送；按 IP 查找、核验缓存地址和自动发送需要双方都支持新版探测。

## 网络和目录

ClipIt 使用独立的发现标识、进程和端口，可与 Synergy 3、LocalSend 共存。首次运行时，如系统询问网络访问权限，只在可信的专用网络中放行。

| 用途 | 默认地址或位置 |
| --- | --- |
| 设备发现 | UDP 组播 `239.255.42.89:42489` 和局域网广播 |
| 文件接收 | TCP `0.0.0.0:42490`，可在设置中修改 |
| 托盘单实例检查 | `127.0.0.1:42491`，不用对局域网开放 |
| 发送、设置、接收确认页 | `127.0.0.1` 随机端口，只允许本机访问 |
| 手机下载页 | 本机局域网 IP 的随机端口；链接中含本次分享的令牌 |
| 配置目录 | 系统配置目录下的 `clip-it/`，包括 `settings.json`、`identity.json`、`paired-devices.json`、`trusted-devices.json` |
| 接收目录 | 系统下载目录下的 `ClipIt/Incoming-<传输 ID>/` |

手机分享会优先选择私有网段地址。测试或便携运行时，可以通过环境变量 `CLIP_IT_CONFIG_DIR` 和 `CLIP_IT_DOWNLOAD_DIR` 覆盖配置目录和接收目录。不要公开分享令牌、配置文件或未经脱敏的日志。

## 命令行

以下示例假设 `clip-it` 已在 `PATH` 中。也可以使用程序的完整路径：macOS 为 `/Applications/ClipIt.app/Contents/MacOS/clip-it`，Windows 可在程序所在目录使用 `./clip-it.exe`。

### 发现和发送

```powershell
clip-it devices
clip-it send --device MY-MAC .\video.mp4 .\photos
clip-it send --to 192.168.1.20:42490 .\video.mp4
clip-it pick .\photos
```

`devices` 会列出名称、地址和 UUID。`--device` 接受名称或 UUID，`--to` 跳过自动发现。`pick` 打开与右键菜单相同的发送页。

桌面端把文件划分为 32 MiB 的块，用 4 条并行流发送，逐块做 BLAKE3 校验。接收端拒绝绝对路径、`..`、Windows 盘符和反斜线等不安全路径；先写临时文件，完成后再原子改名。校验用于发现传输损坏，不提供加密或身份认证。

中断后保留接收目录中的 `.clipit-resume.json` 和 `.clipit-part` 文件，重新执行原来的发送命令即可补传。相对路径、文件大小或修改时间变化时会建立新的传输会话。

### 接收和信任

前台接收适合不运行托盘的场景。下面三条命令任选一条，不要与已占用相同端口的托盘服务同时启动。

```powershell
clip-it serve
clip-it serve --receive-policy trusted-only
clip-it serve --receive-policy accept-all
```

在接收端管理可信设备。添加前先核对对方的 UUID；`clear` 会移除所有信任记录。

```powershell
clip-it trust list
clip-it trust add 550e8400-e29b-41d4-a716-446655440000 --name MY-PC
clip-it trust remove 550e8400-e29b-41d4-a716-446655440000
clip-it trust clear
```

### 桌面集成

```powershell
clip-it configure
clip-it startup status
clip-it startup install
clip-it startup remove
clip-it integrate install
clip-it integrate remove
```

`configure` 打开设置，`startup` 管理登录启动，`integrate` 安装或移除 Windows 右键菜单和 macOS Finder 快速操作。Windows 11 的菜单通过当前用户的 `IExplorerCommand` 注册，不需要管理员权限；macOS 不需要系统扩展。移动程序后应重新注册菜单。

### 更新

托盘会在启动时检查 GitHub Release。有新版本时，点「安装更新」即可下载并替换应用。也可以在终端执行：

```powershell
clip-it update check
clip-it update install
```

更新时先验证发布清单的 Ed25519 签名，只接受本项目 GitHub Release 的下载地址，再核对文件大小和 SHA-256。Windows 更新独立 EXE，macOS 替换整个 `ClipIt.app`。替换失败会保留或恢复原应用。

### 局域网测速

```powershell
clip-it benchmark --device MY-PC --size-gib 4 --streams 4
clip-it benchmark --to 192.168.1.20:42490 --size-gib 16 --streams 8
```

基准命令只测内存到内存的 TCP 吞吐，不写磁盘。测试矩阵、调优建议与记录方式见 [10/25 GbE 吞吐基准](benchmarks.md)。
