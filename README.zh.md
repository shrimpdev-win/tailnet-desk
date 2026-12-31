<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

在同一 Tailscale 网络内选择可以连接的 Windows 电脑，并排查看和控制多个显示器。无需另注册 TailnetDesk 账号或自建中继服务器。

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/zh/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.4](https://img.shields.io/badge/Version-1.4.4-365a92)](https://shrimpdev.win/zh/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[官方网站与 Windows 安装包下载 (shrimpdev.win)](https://shrimpdev.win/zh/programs/tailnet-desk/)**

[English](README.md) | [한국어](README.ko.md) | [日本語](README.ja.md) | **简体中文**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/01-launcher-dark-zh.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/02-launcher-light-zh.png" />
  <img src="docs/screenshots/02-launcher-light-zh.png" alt="显示同一 Tailscale 网络中 Windows 电脑与连接状态的 TailnetDesk 1.4.4 启动界面" />
</picture>

</div>

## TailnetDesk 核心安全架构（6 层防护）

安装后，**远程访问默认关闭**。你可以选择允许谁连接以及使用何种认证方式。Windows 10/11 家庭版与专业版均可作为宿主机或查看端。

![连接指纹、离线 OTP、标签规则、设置锁、屏幕保护和文件发送确认六项安全功能概览](docs/screenshots/sec-card-summary-zh.png)

1. **仅限 Tailscale 的 TLS 1.3 与 TOFU 指纹固定。** 仅在已验证的 Tailscale IPv4 网段（`100.64.0.0/10`、`TCP 41730`）监听连接，拒绝局域网、公网、外部共享节点及子网路由访问。所有会话均采用 **TLS 1.3** 端到端加密，首次信任时固定宿主机 **SHA-256 安全指纹**（TOFU），一旦指纹变化会在认证前立即中止连接。
2. **离线 OTP 两步验证与仅查看一次性代码。** 支持每次人工审批、无人值守 **仅 PIN**、**PIN + OTP** 或 **仅 OTP** 四种方式。使用常见离线验证器 App 扫描二维码即可配置，不依赖外部认证服务器；还可签发用后即毁的期限型 **一次性访问代码**（支持锁定 **仅查看** 且永不保存 24 小时授权）。
3. **Tailscale 标签限制。** 在**设置 → 设备管理**中逐个添加所需标签，并单独启用或停用每条规则。启用允许规则后，只有至少匹配其中一条的电脑才会显示在列表中并可双向连接。阻止规则优先，已有的审批和认证规则仍然有效。
4. **设置锁与 Windows Hello 本人验证恢复。** 可用 PIN 或 OTP 锁定宿主机安全设置，并将远程会话中的设置修改权限细分为 **任意电脑 / 仅受信任电脑 / 受信任电脑 + OTP / 不允许** 四档。重置设置保护必须通过 **Windows Hello 或 Windows 密码确认机主本人身份**，且在远程会话已连接或处于重连宽限期时禁止重置。
5. **宿主机屏幕遮蔽与快捷键一键暂停共享。** 远程办公时可将宿主机物理显示器变黑防旁人偷窥（需宿主机预先开启允许），现场随时按 **`Ctrl+Alt+Shift+Esc`** 解除。按 **`Ctrl+Alt+Shift+P`** 可在不中断连接的前提下立即暂停画面、输入、剪贴板和文件传输，常驻横幅会在暂停未确认时立即提醒重试或一键断开。
6. **显式复制文件确认发送与按电脑分组的加密安全记录。** 自动剪贴板同步和 **`Ctrl+V`** 绝不会静默发送本地文件。必须通过 **剪贴板 → 发送已复制的文件** 核对目标电脑与文件名后再发送；折叠后的顶部工具栏也不暴露文件名或剪贴板文本。本地加密保存的 **安全记录** 支持 **按电脑** 或 **时间线** 查看，默认隐藏 IP 地址并支持一键阻止。

![离线 6 位 OTP 验证、二维码配置以及期限型仅查看一次性访问代码](docs/screenshots/sec-card-02-otp-auth-zh.png)

![在设置 → 设备管理中注册自己选择的 Tailscale 标签，并设置允许或阻止规则](docs/screenshots/sec-card-03-tag-access-zh.png)

## 多显示器工作空间与自适应流式传输

可将远程电脑最多 4 台显示器排布在同一个分屏查看器中，或分离为独立窗口并通过边缘吸附对齐。

![分屏面板与独立窗口间的跨屏直接拖动及可折叠显示器栏](docs/screenshots/card-01-multimonitor-zh.png)

- **跨显示器直接拖动窗口与图标。** 按住鼠标左键即可在同一台远程电脑的 **分屏查看** 面板之间，或 **独立查看器窗口** 之间直接拖动窗口和桌面图标。经过分隔线或黑边也不会松开拖动，且可保持 Windows 贴靠（Snap）开启。
- **可折叠分屏显示器栏与 1:1 无遮挡边缘。** 开启 **收起显示器栏** 后仅保留窄手柄，点击即可展开操作栏；在 **原始大小 1:1** 视图下分隔线不会遮挡远程窗口滚动条。
- **快速搜索（`Ctrl+Alt+Space`）。** 精简顶部工具栏后，可直接通过键盘搜索启动隐藏的本地查看器工具（**画质**、**缩放**、**文件管理**、**剪贴板**、**远程分辨率**、**4K 放大镜**、**移动窗口**），并用 **本地查看器** 标签与远程快捷操作清晰区分。
- **按电脑记住画质与最小化自动节能。** 为每台电脑记住合适的初始画质，**自动** 画质会随延迟平滑调节并在硬件编码较慢时自动回退至软件 H.264；当所有查看器窗口最小化时自动降低传输以节省性能与流量。
- **可分离的实时性能 HUD。** 将往返延迟（RTT）、查看器队列耗时、请求与接收帧率、视频接收速率从工具栏中拖出独立查看。

![按电脑保存画质配置、最小化自动节能与独立实时性能 HUD](docs/screenshots/card-02-adaptive-perf-zh.png)

### 日常效率工具

- **将活动窗口移到当前屏幕（`F8`）。** 无需开启另一块屏幕的视频流，按 **Enter** 即可将活动窗口移到当前屏幕（支持 **查看** 与 **撤销**）。可单独移动对话框而不移动其父窗口。通过 Windows 服务连接时，还可移动当前登录用户以管理员身份运行的应用。仅查看会话、安全桌面、其他用户的窗口及受捕获限制的窗口除外。
- **直观的分屏布局编辑。** 拖动分隔线调整大小，拖放 **显示器徽章** 插入或互换画面，双击与主面板交换，右键可 **重新合并**。
- **精细查看与专注模式。** 按需渲染的 **4K 放大镜**、一键放大单个分屏的 **聚焦**（`Ctrl+Alt+Z`），以及仅查看会话中也可用的穿透点击 **指针提示**。
- **个性化工具栏、快捷操作与虚拟显示器。** 在 **自定义工具栏** 中配置按钮与全局快捷键，通过 **`Ctrl+Alt+Space → 编辑`** 自定义单机快捷操作（支持 5 MiB、4096px 以内的静态 PNG/JPEG/WebP/ICO 并以 64×64 PNG 副本保存本地）。无物理显示器的宿主机可另行安装 **MttVDD** 虚拟显示器驱动，并支持浅色/深色/跟随系统主题与 4 种语言。

## 下载与安装

请前往官方网站选择对应语言，下载 Windows 10/11 x64 安装程序。*（Windows 安装包仅在 `shrimpdev.win` 官方页面提供，GitHub Releases 不附带二进制文件。）*

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 在两台电脑上安装 Tailscale 与 **TailnetDesk 1.4.4** 并登录同一个 tailnet。
2. 在**宿主机**（被控电脑）打开 **设置 → 远程接收安全 → 允许远程**（默认关闭）。如有需要，可开启 **防火墙规则** 通过 Windows 防火墙 COM 接口自动创建仅限 Tailscale 网段与宿主端口的规则。
3. 在**查看端**（当前电脑）选择目标电脑，首次连接时核对宿主机显示的 **SHA-256 安全指纹** 再信任。应用会固定首次指纹（TOFU），后续如有变动立即中止连接。
4. 在宿主机批准连接，或预先设置无人值守 PIN、离线 OTP、期限型一次性访问代码进行连接。

**如需按 Tailscale 标签限制访问**，请在本机的**设置 → 设备管理**中注册已分配给对方电脑的标签。停用所有规则会暂停筛选，已注册的标签仍会保留。这些规则不会更改 Tailscale 侧的标签设置。

### 1.4.4 的变化

- **更安全的默认设置。** **UAC 安全桌面远程控制** 与 **剪贴板自动同步** 现在默认关闭。已保存的设置会保留，需要时再开启即可。仅查看连接无法获取宿主机剪贴板，且当该会话的查看窗口不在前台时自动同步会停止。
- **宿主机加固。** 接收的文件会带上 Windows 的“来自 Internet”标记（Mark of the Web）；可选的 MttVDD 驱动改为在仅管理员可写的文件夹中准备；登录尝试限制、批准弹窗和登录前连接名额按电脑分别计算；服务管道与安装锁也不再会被其他本地进程抢占。请同时更新两台电脑。
- **日常使用更顺畅。** **移动窗口**（F8）可移动活动对话框，并可通过 Windows 服务移动以管理员身份运行的应用；被取消的连接请求，其批准窗口会立即关闭；画面更新缓慢时，硬件 H.264 仍保持每帧比特预算；**阻止窗口贴靠** 能更可靠地恢复 Windows 原有设置；先前被取消的传输也不会再取消新的图片粘贴。

## 剪贴板与安全文件传输

![Ctrl+Alt+Space 快速搜索本地查看器工具与剪贴板发送已复制文件确认弹窗](docs/screenshots/card-03-quick-search-clipboard-zh.png)

- **可控双向剪贴板同步（默认关闭）。** 开启 **剪贴板自动同步** 后，支持双向同步文本与图片；在资源管理器复制文件时会抑制附带的文本与图片格式，避免本机路径泄漏到共享剪贴板。仅查看连接无法获取宿主机剪贴板。
- **显式「发送已复制的文件」（杜绝静默 `Ctrl+V` 传输）。** 发送资源管理器中复制的最多 **8 个** 常规文件前，需在确认窗口核对目标电脑、数量、大小和精确文件名；确认前剪贴板变动将自动取消，并拒绝文件夹、符号链接、网络共享路径和伪装控制字符文件名。
- **注重隐私的折叠工具栏。** 折叠状态下仅展示传输进度与方向（**`复制 ↑`** / **`复制 ↓`**），绝不显示文件名或复制内容。
- **文件管理（`发送文件` / `获取文件`）。** 在左下角 **文件管理** 中可发送或从远程桌面选取取回单个最大 **10 GiB** 的常规文件，经独立 **TLS 1.3** 连接传输，拒绝符号链接和重解析点，保存前校验 **SHA-256** 且绝不自动运行。

> **权限说明：** 授予控制权限后，授权查看端可直接发送文件或通过远程选择器取回文件，无需逐个文件弹窗批准。Windows 服务接收的文件以非提权用户上下文保存至已登录用户“下载”目录下的 `TailnetDesk` 文件夹。无需操作时请使用 **仅查看** 模式。

## 宿主机保护、Windows 服务与低内存恢复

![支持 Ctrl+Alt+Shift+Esc 现场解除的宿主机物理黑屏遮蔽与 Ctrl+Alt+Shift+P 一键暂停共享](docs/screenshots/sec-card-05-privacy-curtain-zh.png)

![显式复制文件确认发送与默认隐藏 IP、支持一键阻止的按电脑加密安全记录](docs/screenshots/sec-card-06-transfer-audit-zh.png)

- **可选 24 小时保持认证。** 默认为 **每次确认**；若需记住设备固定 **24 小时**，需宿主机与查看端双方开启，且一次性访问代码永不保存 24 小时授权。Windows 锁屏与登录界面仍要求无人值守认证（PIN 或 OTP），随时可在 **设置 → 设备管理** 撤销授权。
- **自动锁屏与定时关闭远程接收。** 支持最后会话断开后自动锁定 Windows、定时 **自动关闭远程接收**，以及将指定电脑限制为 **仅查看**。
- **Windows 服务与 UAC 安全桌面隔离。** 原生 Rust Windows 服务支持重启后登录前无人值守连接，并提供 **UAC 安全桌面远程控制** 开关（默认关闭；关闭时弹出 UAC 会遮蔽画面并暂停输入）。仅查看会话、剪贴板同步和文件传输在安全桌面上始终保持拦截。
- **可选 `Ctrl+Alt+Del`（`SoftwareSASGeneration`）策略范围。** 安装时开启该策略后，Session 0 服务可代表授权控制会话发送 `SendSAS`，但本机其他应用的所有服务也会获得请求权限，启用前请评估范围。
- **显示恢复与低内存适应。** 会话期间防止显示器休眠，并在宿主机内存紧张时降低帧率或短暂暂停视频，待内存恢复后自动重新请求最新画面；最小化查看器会释放部分视频内存。

## 防滥用、隐私保护与诚实边界

仅在你本人拥有或获得明确控制授权的电脑上使用 TailnetDesk，请勿秘密安装或用于监控。

- **零外部账号 · 零自建中继 · 零遥测统计。** 仅在 Tailscale 上进行 **TLS 1.3** 加密通信，不收集使用数据。当受限 NAT 阻断直连时，已加密流量可能经由 [Tailscale 官方 DERP 中继服务器](https://tailscale.com/docs/reference/derp-servers) 转发。
- **纯本地加密存储与强化运行时。** 设置、信任指纹、TOTP 密钥与安全记录均仅保存在本机并由 **Windows DPAPI** 保护；发布版在 WebView2 启动前移除 `WEBVIEW2_*` 覆盖环境变量，更新检查仅支持手动触发。
- **诚实说明限制：**
  - **仅支持 Windows 10/11 x64**（家庭版与专业版均支持；不支持 macOS、Linux、移动端与网页端）。
  - 两台电脑均须安装并登录 **Tailscale**（TailnetDesk 为独立开源项目，与 Tailscale Inc. 无关联）。
  - **不传输音频**，专注办公、开发与远程管理（不建议用于高速游戏串流）。
  - 无头主机使用的 **MttVDD 虚拟显示器** 驱动需另行单独安装。
  - **代码签名状态：** 已计划申请 SignPath Foundation 免费开源代码签名（**`SignPath planned`**），当前安装包尚未完成签名。
- 完整权限模型与私密漏洞反馈方式请参阅 [SECURITY.md](SECURITY.md)。

## 从源码构建

在 Windows x64 上安装 rustup（MSVC）、Visual Studio C++ 生成工具、Windows SDK、WebView2、Node.js 22+ 与 npm，以及策略检查所需的 Python 3.11+。[rust-toolchain.toml](rust-toolchain.toml) 为本项目指定 Rust 1.101.0，最低支持版本仍为 1.92。在仓库根目录执行：

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build` 会在 `target/release/bundle/nsis/` 中保留原始 NSIS 安装包，并在 `target/release/bundle/modern/` 中封装验证最终安装包。仅校验现有产物请运行 `npm run build -- -VerifyOnly`。详见 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [CHANGELOG.md](CHANGELOG.md)。

## 许可证

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
