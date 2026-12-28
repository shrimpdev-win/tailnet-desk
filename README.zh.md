<div align="center">

<img src="ui/assets/icon.svg" width="84" alt="TailnetDesk" />

# TailnetDesk

控制同一 Tailscale 网络中的 Windows 电脑，并按你的工作方式自由排布多台显示器。

[![Download — shrimpdev.win](https://img.shields.io/badge/Download-shrimpdev.win-087f75)](https://shrimpdev.win/zh/programs/tailnet-desk/)
[![Checks](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml/badge.svg)](https://github.com/shrimpdev-win/tailnet-desk/actions/workflows/check.yml)
[![License — GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-365a92)](LICENSE)
[![Version — 1.4.0](https://img.shields.io/badge/Version-1.4.0-365a92)](https://shrimpdev.win/zh/programs/tailnet-desk/)
![Stack — Tauri 2 · Rust](https://img.shields.io/badge/Stack-Tauri_2_%C2%B7_Rust-485260)
![Platform — Windows 10/11 x64](https://img.shields.io/badge/Platform-Windows_10%2F11_x64-485260)
![Languages — KO · EN · ZH · JA](https://img.shields.io/badge/Languages-KO_%C2%B7_EN_%C2%B7_ZH_%C2%B7_JA-485260)

**[官方网站与 Windows 安装包下载 (shrimpdev.win)](https://shrimpdev.win/zh/programs/tailnet-desk/)**

[English](README.md) | [한국어](README.ko.md) | [日本語](README.ja.md) | **简体中文**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/tailnet-desk-launcher-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/tailnet-desk-launcher-light.png" />
  <img src="docs/screenshots/tailnet-desk-launcher-light.png" alt="显示同一 tailnet 中电脑与连接状态的 TailnetDesk 启动界面" />
</picture>

</div>

## 1.4.0 新功能

- **跨屏拖动。** 可在远程电脑的多台显示器之间直接拖动窗口和桌面图标。全屏或放大显示时，显示器栏会为 Windows 任务栏留出空间。
- **连接后直接粘贴图片。** 无需先复制文本。复制时不再自动显示方向徽章，仍可在 **剪贴板** 菜单中查看最近一次传输的详情。
- **按 Tailscale 标签限制连接。** 可逐个注册标签并单独启用或停用。受信任的电脑也必须符合标签条件。
- **低内存下的画面传输。** 宿主机内存不足时会降低帧率，必要时暂停传输。内存恢复且连接仍有效时，查看器会请求最新画面。

## 下载与安装

请从官方网站选择所需语言，获取 Windows 10/11 x64 安装程序。

[English](https://shrimpdev.win/en/programs/tailnet-desk/) · [한국어](https://shrimpdev.win/ko/programs/tailnet-desk/) · [简体中文](https://shrimpdev.win/zh/programs/tailnet-desk/) · [日本語](https://shrimpdev.win/ja/programs/tailnet-desk/)

1. 在两台电脑上安装 Tailscale 和 TailnetDesk，并登录同一个 tailnet。
2. 在**宿主机**（被控电脑）打开 **设置 → 远程接收安全** 并开启 **允许远程**（默认关闭）。如有需要，可开启 **防火墙规则**，由应用通过 Windows 防火墙 COM 接口针对 Tailscale 网段与宿主端口自动配置规则。
3. 在**查看端**（当前使用的电脑）选择目标电脑。首次连接时，请先核对宿主机显示的 **本机安全指纹**（SHA-256）再信任。TailnetDesk 会在首次使用时固定该指纹（TOFU），若后续发生变化会立即中止连接。
4. 在宿主机上批准连接请求。如需无人值守访问，宿主机所有者也可预先设置无人值守 PIN（或离线 OTP），或签发有时效的 **一次性访问代码**。可随时从应用内或宿主机系统托盘结束会话；关闭允许远程即可阻止新连接。

**如需限制连接**，请在本机的**设置 → 设备管理**中逐个注册已分配给对方电脑的 Tailscale 标签（例如 `tag:office`）。启用允许规则后，只有至少匹配其中一条的电脑才会出现在本机的列表中并可双向连接。阻止规则优先。筛选期间，无法验证标签信息的电脑不能连接。停用全部规则不会删除已注册的标签。

即使标签匹配，设备的拒绝传入、连接锁定、审批、PIN 和仅查看规则仍然有效。需要管理员权限时，可通过 Windows 用户帐户控制（UAC）单独批准此次操作。此设置不会分配 Tailscale 标签，也不会改变其他电脑看到的网络设备列表。

## 将活动窗口移到其他显示器

1. 在查看器按 **F8** 查找远程电脑的活动窗口，即使该窗口位于当前未显示的显示器上也能找到。
2. 核对窗口标题后点击目标显示器；按 **Enter** 可直接把其他屏幕的窗口移到当前正在观看的显示器。也可使用数字键或方向键选择，按 **Esc** 取消。
3. 窗口移动后，查看器会留在当前画面。点击 **查看** 可切过去跟随，只要窗口和显示器配置未变化，点击 **撤销** 即可还原位置。

要单独移动聊天窗口，请先点击该窗口，再按 **F8**。应用主窗口会留在原位。菜单、工具窗口以及阻止操作主窗口的对话框不支持移动。

也可以从顶部工具栏或显示器菜单打开 **移动窗口**，无需额外开启另一块屏幕的视频流。拖动标题栏的常规操作照常工作。查找其他显示器上的窗口需要两台电脑都更新到支持版本。仅查看会话、安全桌面、高权限应用以及限制捕获的窗口不在支持范围内。

## 自由排布多台显示器

可将选定的显示器分离为独立窗口，并通过边缘吸附对齐。若想留在同一个查看器中，可选择 **分屏查看** 模板，例如一大屏配右侧上下两屏、上一屏配下三列，或 2×2 网格。

拖动分隔线调整各区域大小。将 **显示器徽章** 拖到分隔线上可插入两块屏幕之间，拖到另一块面板中央可互换位置；蓝色指示线与预览会显示落点。双击徽章可与主区域互换。右键或更多菜单中也可将已分离的屏幕 **重新合并**。

在布局编辑中点击 **完成** 或按 **Enter** 会保留排布并关闭编辑框；点击 **结束分屏** 则在当前窗口中仅保留活动显示器。无论如何调整顺序，显示器编号始终跟随对应屏幕。以 **上次** 方式重连时，若显示器配置已发生变化，查看器会以默认布局打开并显示简短提示。

![支持拖动显示器徽章交换位置并调节分隔线的分屏查看器](docs/screenshots/tailnet-desk-viewer-split.png)

- **打开与移动工具栏。** 将光标移到折叠位置附近出现的箭头上，或按 **Ctrl+Alt+Home**。拖动电脑名称或空白处即可调整位置；分离出来的性能指标数字可拖到屏幕任意一侧。
- **自定义工具栏** 会列出所有命令，即使处于隐藏状态也能直接点击执行；点击眼睛图标可控制显示或隐藏。打开底部的 **快捷键**，选择命令并按下按键或组合键后保存，该设置会作用于本机连接的所有远程电脑（被 Windows 优先截获的组合键可能不会传到查看器）。
- 选择 **收起显示器栏** 后，可从左侧手柄重新展开。上下拖动两侧的手柄即可调整位置。展开时可拖动显示器栏的“更多”按钮或快捷操作的设置按钮。位置按电脑分别保存。
- **仅点击时打开** 同时适用于顶部工具栏、快捷操作和显示器栏。启用后，需点击箭头才能展开，悬停不再生效。顶部工具栏与快捷操作共用 **背景透明度** 设置，该设置也适用于性能指标读数。
- **重新打开快捷操作。** 将光标移到屏幕边缘上次保存的位置。若停靠栏已隐藏，可使用工具栏的快捷操作按钮或按 **Ctrl+Alt+Q**。
- **按电脑自定义快捷操作。** 按 **Ctrl+Alt+Space → 编辑** 修改个人操作的快捷键、名称、顺序或图标。若与通用查看器快捷键冲突，通用快捷键优先。通过 **选择文件** 可导入不超过 5 MiB、宽高各不超过 4096px 的静态 PNG、JPEG、WebP 或 ICO，查看器仅在本地保存 64×64 PNG 副本。
- **无物理显示器也能使用。** 可在无头宿主机上单独安装 MttVDD 虚拟显示器驱动以提供虚拟桌面。
- 支持浅色与深色模式，并可在简体中文、英语、韩语、日语之间切换。

## 共享文本、图片与文件

启用剪贴板同步后，文本和图片支持双向共享。在资源管理器中复制文件时，应用会抑制附带的文本与图片格式，防止本机文件路径泄漏到共享剪贴板。

左下角的 **文件管理** 在你挑选文件或操作远程桌面时会保持打开。标签页以远程电脑视角命名，标题旁的箭头指示实际传输方向。

- **已接收** 显示远程电脑从本机收到的文件。点击 **发送文件**，或直接将文件从资源管理器拖到文件管理面板或查看器中即可传输。
- **已发送** 显示远程电脑发送到本机的文件。点击 **选择文件** 会在远程桌面弹出选择框，选中单个文件后即传回本机（需双方支持）。点击文件夹图标可打开本机接收文件夹。

两个标签页都仅展示当前会话记录。单个常规文件最高支持 **10 GiB**，通过独立 TLS 1.3 连接传输；应用会拒绝符号链接与重解析点，并在校验 SHA-256 一致后保存。

**授予控制权限后，查看端可直接发送文件或通过远程文件选择器取回文件，无需逐次弹窗批准。** Windows 服务接收的文件默认保存在已登录用户“下载”目录下的 `TailnetDesk` 文件夹中，且绝不会自动运行。仅需共享画面时请使用 **仅查看** 模式。

## 宿主机与服务设置

默认策略为 **每次确认**。若需在最多 24 小时内免重复认证，请按以下步骤设置：

1. 在宿主机启用允许远程，并选择 **设置 → 远程接收安全 → 保持认证 24 小时 → 允许**。
2. 在查看端的连接对话框中勾选 **保持认证 24 小时**。
3. 若为人工批准模式，宿主机批准弹窗中也需勾选 **允许此设备保持认证 24 小时**。无人值守连接仅在 PIN 或 OTP 验证成功后才会保存授权；**一次性访问代码** 绝不会保存 24 小时授权。

在 Windows 锁屏与登录界面，仍需输入无人值守凭证（PIN 或 OTP）。若在此处勾选 **保持认证 24 小时**，请在同一次连接中于 15 分钟内完成 Windows 登录，授权即会为该登录账户从登记时刻起保存或续期 24 小时；若登录前连接断开，则需重新认证才能保存。

重启或使用已记住授权重连不会延长原到期时间。在已解锁桌面上续期时，请选择 **重新验证** 并在输入 PIN 或 OTP 时勾选保持认证。以仅查看方式批准的授权无法升级为控制权限。

宿主机可在 **设置 → 设备管理** 中按设备撤销授权；在 Windows 服务宿主模式下，撤销特定授权会同时断开正在使用它的会话。切回每次确认、关闭允许远程或更改/移除 PIN 均会清除全部已保存授权。在查看端忘记本地记录不会中断当前已建立的连接。

Windows 服务会为活动控制台运行 LocalSystem 工作进程，配置无人值守后即可在重启后继续连接。安装 Windows 服务后，已授权控制会话的 UAC 远程操作默认开启，可随时在 **设置 → 远程接收安全 → UAC 安全桌面远程控制** 中开关。关闭后，每当出现 UAC 提示框便会遮蔽画面并暂停输入。仅查看会话、剪贴板同步与文件传输在安全桌面上始终保持拦截。

**启用可选 Windows 策略前请先评估影响范围。** 安装时启用可选的 **Ctrl+Alt+Del** 策略（`SoftwareSASGeneration`）后，Session 0 的 Windows 服务可代表已授权控制会话发送该组合键，但同时也会允许本机上的所有服务（包括其他应用的服务）请求该按键序列。

![宿主机远程访问、身份验证与安全设置界面](docs/screenshots/tailnet-desk-settings.png)

![按电脑分组的安全记录](docs/screenshots/tailnet-desk-security-log.png)

会话期间 TailnetDesk 会阻止显示器休眠，并在空闲或睡眠恢复后尝试自动恢复画面。宿主机需保持唤醒并连接到 Tailscale。

宿主机内存不足时会降低画面发送频率，内存几乎耗尽时会暂停发送画面。这些措施无法保证进程不被系统终止。内存恢复后，如果连接仍然有效，查看器会请求最新画面。画面停止更新时，请勿反复点击。最小化查看器会释放部分用于处理画面的内存，还原窗口时会请求新的画面。

## 防滥用与隐私保护

请仅在你本人拥有或已获明确控制授权的电脑上使用 TailnetDesk。保持宿主机用户知情并尊重其断开连接的决定，切勿秘密安装或用于监控。

- TailnetDesk 通过 Tailscale 使用 TLS 1.3 加密通信，不收集任何遥测数据，也不运营外部中继服务器。视网络环境而定，加密流量可能经由 [Tailscale 官方 DERP 中继服务器](https://tailscale.com/docs/reference/derp-servers) 转发。
- 设置、已信任指纹、快捷操作与加密安全记录均仅保存在本机。已存储的宿主身份凭据、TOTP 密钥与安全记录受 Windows DPAPI 保护；发布版构建会在 WebView2 初始化前移除 `WEBVIEW2_*` 覆盖环境变量。请仅与受信任的设备共享剪贴板。
- 权限模型与私密漏洞报告方式请参阅 [安全策略](SECURITY.md)。

## 从源码构建

在 Windows x64 上安装 Rust 1.92+（MSVC 工具链）、Visual Studio C++ 生成工具、Windows SDK、WebView2、Node.js 22+ 与 npm，以及用于策略检查的 Python 3.11+，然后在仓库根目录执行：

```powershell
npm ci --ignore-scripts
cargo test --workspace --locked
npm run build
```

`npm run build` 会编译服务并在 `target/release/bundle/nsis/` 中生成并保留原始 NSIS 安装包，随后封装并校验最终安装包输出至 `target/release/bundle/modern/`。若仅校验现有构建产物而不重新构建，请运行 `npm run build -- -VerifyOnly`。完整校验流程见 [贡献指南](CONTRIBUTING.md)，版本更新说明见 [变更日志](CHANGELOG.md)。

## 许可证

Copyright © 2026 shrimpdev.

[GNU GPL-3.0-only](LICENSE) · [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
