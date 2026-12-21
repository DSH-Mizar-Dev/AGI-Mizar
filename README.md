<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="crates/agi-app/icons/icon-dark.png">
  <img src="crates/agi-app/icons/icon.png" width="128" alt="AGI Mizar 的图标">
</picture>

# AGI Mizar

**一台电脑，三个编码 Agent，手机替你看着。**

DSH、Claude Code、Codex 都在这一台机器上干活；会话、审批和进度在手机上。

<p>
  <img alt="状态：0.2.1 已发布" src="https://img.shields.io/badge/%E7%8A%B6%E6%80%81-0.2.1%20%E5%B7%B2%E5%8F%91%E5%B8%83-E8A33D?style=flat-square&labelColor=1C2033">
  <img alt="macOS 12 及以上" src="https://img.shields.io/badge/macOS-12%2B-4D6BFE?style=flat-square&logo=apple&logoColor=white&labelColor=1C2033">
  <img alt="Windows 10 与 11" src="https://img.shields.io/badge/Windows-10%2F11-4D6BFE?style=flat-square&labelColor=1C2033">
  <a href="LICENSE"><img alt="许可证 GPL-3.0" src="https://img.shields.io/badge/%E8%AE%B8%E5%8F%AF%E8%AF%81-GPL--3.0-4D6BFE?style=flat-square&labelColor=1C2033"></a>
  <a href="https://github.com/DSH-Mizar-Dev/AGI-Mizar/stargazers"><img alt="GitHub Star 数" src="https://img.shields.io/github/stars/DSH-Mizar-Dev/AGI-Mizar?style=flat-square&logo=github&label=Star&color=4D6BFE&labelColor=1C2033"></a>
</p>

[开始之前](#start) · [三步连上](#pair) · [能干什么](#features) · [连接](#connect) · [托盘与后台](#tray) · [隐私](#privacy) · [开发](#dev) · [许可](#license)

<sub>[English](README.en.md)</sub>

</div>

<table>
  <tr>
    <td align="center"><img src="media/desktop-home.png" width="300" alt="主页：三个 Agent 的运行状态，以及这段时间的会话数、消息数、token 用量"></td>
    <td align="center"><img src="media/desktop-agents.png" width="300" alt="Claude Code 的最近会话：电脑上已经有的会话直接读进来，标着「只读」"></td>
    <td align="center"><img src="media/desktop-devices.png" width="222" alt="设备与连接：桌面端和手机端都在同一个账户下"></td>
  </tr>
  <tr>
    <td align="center"><sub>主页是账本</sub></td>
    <td align="center"><sub>已有的会话直接读进来</sub></td>
    <td align="center"><sub>手机就在同一个账户下</sub></td>
  </tr>
</table>

<p align="center"><sub>摄于 macOS；Windows 上是同一份界面代码。</sub></p>

<br>

<a id="start"></a>

## 开始之前

**电脑干活，手机看着。** 桌面端是宿主，手机是遥控器。

- **电脑**：macOS 12 或 Windows 10/11。macOS 的通用包（Apple 芯片与 Intel 都跑）和 Windows 安装包都在 [Releases](https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases)。
- **手机**：iPhone / iPad 需要 iOS 26 及以上，Android 8.0 及以上。App 不在应用商店里，走内测分发。
- **引擎**：用哪个装哪个 —— DSH 要装 `dsh-mizar` 插件，Claude Code 和 Codex 要本机已经装好它们的 CLI。一个都不装，窗口也能开，只是里面没有会话。

<a id="pair"></a>

## 三步连上

1. 装上 AGI Mizar，打开它。
2. 在「Agent」页接上你的引擎：插件一条命令装好，Claude Code 和 Codex 直接认本机已有的。
3. 手机和电脑登录同一个账户 —— 手机上登录后，这台电脑就出现在列表里，点它就连上。

**就这些。** 不用填 token、不用填地址、不用改文件，也没有二维码要扫。

账户只负责让两台设备互相找到；真正的对话不经过它。

<a id="features"></a>

## 能干什么

**三个 Agent，一套界面。** 它们各有各的接法：

| 引擎 | 怎么接 | 你得到什么 |
|---|---|---|
| **DSH** | 装 `dsh-mizar` 插件并重启 DSH | DSH 自己拨回环连进来，会话、工具调用、审批全都在 |
| **Claude Code** | 本机已有 `claude` CLI 即可 | 读它的 transcript、靠 hooks 观察并应答审批 |
| **Codex** | 本机已有 Codex CLI 即可 | 驱动 `codex app-server`，审批走它自己的请求 |

**主页是账本，不是聊天记录。** 会话内容只在你和 Agent 之间 —— 主页只统计这段时间跑了多少轮、用了多少 token、哪些工作区在动。想看对话，去手机上。

**手机能做的事，和你在窗口里点是等价的。** 发消息、打断、允许一次、拒绝，走的都是本地那一套 API，不存在「手机上只能看」的功能降级。

<a id="connect"></a>

## 连接

```mermaid
flowchart LR
  P["手机"] ---|"同一个局域网"| M["电脑 · AGI Mizar"]
  P ---|"不在同一个网络"| R["中继"] --- M
  M --- E["DSH / Claude Code / Codex"]
```

**中继是「不在同一个网络也能连」的兜底，不是首选。** 同一个 Wi-Fi 下手机直接连电脑，不经过任何服务器；换到蜂窝网络才走中继。两条路都存着，断了会自己换。

**桌面端不开任何对外端口。** 所有连接都是出去的：DSH 插件拨回环进来，中继是一条出站 WebSocket。电脑上不需要放行任何入站端口。

**中继可以自建。** 在「设置 → 服务器」里选自定义、填地址和访问码，那台服务器就是你的；[DSH-Mizar-Relay](https://github.com/DSH-Mizar-Dev/DSH-Mizar-Relay) 是同一套服务端。自建模式不需要账户，手机改为从服务器上的电脑列表里选一台、输入电脑上显示的那串码。

<a id="tray"></a>

## 托盘与后台

**关掉窗口不等于退出。** 点关闭，窗口收起来，内核继续跑，手机照样连得上 —— 这是默认行为，不是漏掉的退出逻辑。

- 托盘图标（macOS 菜单栏、Windows 右下角）是真正的那扇门：打开窗口、看状态、退出。
- 「设置 → 启动与窗口」里可以让它开机自启，也可以改成关窗即退出。
- 托盘图标的深浅跟随系统主题。

<a id="privacy"></a>

## 隐私

- **对话留在本机。** 会话内容、文件、工具输出都在你的电脑上；中继只转发 WebSocket 帧，不存内容。
- **账户只做发现。** 它记录邮箱、用户名、密码哈希（或 Apple 登录的 subject）和登录过的设备，用来让手机找到这台电脑。
- **匿名数据默认共享，可以关。** 「设置 → 数据与隐私」里能关掉；上传前会在本机去掉账户、设备名、路径、邮箱和密钥。
- 没有统计 SDK、没有广告 SDK、没有第三方追踪。

<a id="repos"></a>

## 相关仓库

| | |
|---|---|
| 这个仓库 | 桌面端：内核、三个引擎的适配、手机侧服务端、Tauri 壳 |
| [DSH-Mizar](https://github.com/DSH-Mizar-Dev/DSH-Mizar) | DSH 插件：把 DSH 进程接到这里 |
| [DSH-Mizar-iOS](https://github.com/DSH-Mizar-Dev/DSH-Mizar-iOS) | iPhone / iPad App |
| [DSH-Mizar-Relay](https://github.com/DSH-Mizar-Dev/DSH-Mizar-Relay) | 中继服务器，也可以自己搭一套 |
| [Mizarllm](https://github.com/DSH-Mizar-Dev/Mizarllm) | 本轮是否完成的判官模型（可选） |

<a id="dev"></a>

<details>
<summary><b>开发</b></summary>

<br>

需要 Rust 1.90 以上；窗口用 Tauri 2，前端是 React。各平台的依赖与坑见 [`docs/windows.md`](docs/windows.md) 与 [`docs/linux.md`](docs/linux.md)。

```sh
cargo test                     # 内核与引擎的单元测试
cargo run -p agi-daemon        # 只跑内核，无窗口
cargo run -p agi-app           # 开窗口，会打印它加载的地址
scripts/dev-app.sh             # 同上，但包成带图标的 .app

cd ui && npm install && npm run build   # 改前端之后：内核在编译时嵌入 ui/dist
cd ui && npm run dev                    # 前端热更新，代理到 127.0.0.1:19392
```

Windows 上编译前要先准备 `crates/agi-app/resources/`（`tauri-build` 在编译期就校验），只想过编译可以用 `scripts\fetch-llama.ps1 -Stub`。

**目录**

| | |
|---|---|
| `agi-protocol` | 共享类型：领域模型、DSH Link v1 帧、本地 API 契约 |
| `agi-engine` `agi-engine-dsh` `agi-engine-codex` `agi-engine-claude` `agi-hook-shim` | 引擎适配：一个 trait、三种接法，外加 Claude Code hooks 用的无 GUI 小二进制 |
| `agi-mizar` `agi-peer` `agi-remote` `agi-lan` | 手机侧：配对、设备、Mizar v1 WebSocket；同账户远程 Agent 的出站客户端与 MCP/CLI 桥；局域网身份与发现 |
| `agi-platform` `agi-layout` `agi-computer-use` | 平台缝隙（home、PATH、打开 URL）、轮次完成度判断、computer use 接管 |
| `agi-core` `agi-boot` `agi-app` `agi-daemon` | 内核（状态聚合 + 本地 API）、启动序列、Tauri 壳、无窗口运行 |
| `ui/` | React 前端，构建产物在编译期嵌进内核 |
| `docs/` | [内核架构](docs/architecture.md)、[手机协议](docs/protocol-v1.md)、[打包与发布](docs/release.md) |

完整的模块说明在 [`docs/architecture.md`](docs/architecture.md)。

**设计上的三条硬规则**

1. **前端不走 Tauri IPC。** 内核是守护进程，本地 API 是 HTTP + WebSocket。前端可以在浏览器里跑，也可以被 CLI 用；Tauri 只负责开窗和把端口/令牌交给页面。
2. **DSH 插件拨进来，不是我们拨出去。** 桌面端监听 `/dsh`，插件是客户端。两边都不开对外端口。
3. **引擎只暴露人能做的事。** 读会话、读对话、发消息、打断、应答、切模型、切权限。其余能力走各自的逃生通道，不往 trait 上加方法。

**打包**

```sh
cargo install tauri-cli --version '^2' --locked   # 一次性
scripts/package.sh             # 当前平台
scripts/package.sh --universal # macOS：arm64 + x86_64
```

```powershell
scripts\package.ps1 -FetchLlama          # Windows，默认出 NSIS 安装包
scripts\package.ps1 -Bundles nsis,msi    # 额外出 MSI（需要 WiX，安装要管理员）
```

产物在 `target/release/bundle/`；签名、公证、自动更新与 CI 的完整流程见 [`docs/release.md`](docs/release.md)。

</details>

<a id="license"></a>

## 许可

本项目以 **GNU General Public License v3.0**（GPLv3，SPDX：`GPL-3.0-only`）发布，全文见 [LICENSE](LICENSE)。
