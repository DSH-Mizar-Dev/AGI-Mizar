<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="crates/agi-app/icons/icon-dark.png">
  <img src="crates/agi-app/icons/icon.png" width="128" alt="AGI Mizar icon">
</picture>

# AGI Mizar

**One computer, three coding agents, and a phone that watches them.**

DSH, Claude Code and Codex all work on this one machine; the sessions, approvals and progress live on your phone.

<p>
  <img alt="Status: 0.2.1 released" src="https://img.shields.io/badge/%E7%8A%B6%E6%80%81-0.2.1%20%E5%B7%B2%E5%8F%91%E5%B8%83-E8A33D?style=flat-square&labelColor=1C2033">
  <img alt="macOS 12 or later" src="https://img.shields.io/badge/macOS-12%2B-4D6BFE?style=flat-square&logo=apple&logoColor=white&labelColor=1C2033">
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%2F11-4D6BFE?style=flat-square&labelColor=1C2033">
  <a href="LICENSE"><img alt="License GPL-3.0" src="https://img.shields.io/badge/%E8%AE%B8%E5%8F%AF%E8%AF%81-GPL--3.0-4D6BFE?style=flat-square&labelColor=1C2033"></a>
  <a href="https://github.com/DSH-Mizar-Dev/AGI-Mizar/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/DSH-Mizar-Dev/AGI-Mizar?style=flat-square&logo=github&label=Star&color=4D6BFE&labelColor=1C2033"></a>
</p>

[Before you start](#start) · [Three steps](#pair) · [What it does](#features) · [Connections](#connect) · [Tray and background](#tray) · [Privacy](#privacy) · [Development](#dev) · [License](#license)

<sub>[简体中文](README.md)</sub>

</div>

<table>
  <tr>
    <td align="center"><img src="media/desktop-home.png" width="300" alt="Home: three agents and their state, plus turns, messages and token usage"></td>
    <td align="center"><img src="media/desktop-agents.png" width="300" alt="Claude Code recent sessions: sessions already on the machine are read in and marked read-only"></td>
    <td align="center"><img src="media/desktop-devices.png" width="222" alt="Devices & connections: desktop and phone on the same account"></td>
  </tr>
  <tr>
    <td align="center"><sub>The home page is a ledger</sub></td>
    <td align="center"><sub>Existing sessions are read in</sub></td>
    <td align="center"><sub>The phone is on the same account</sub></td>
  </tr>
</table>

<p align="center"><sub>Captured on macOS; Windows runs the same interface code.</sub></p>

<br>

<a id="start"></a>

## Before you start

**The computer works, the phone watches.** The desktop app is the host; the phone is the remote.

- **Computer**: macOS 12 or Windows 10/11. The universal macOS build (Apple silicon and Intel) and the Windows installer are on [Releases](https://github.com/DSH-Mizar-Dev/AGI-Mizar/releases).
- **Phone**: iPhone / iPad on iOS 26 or later, Android 8.0 or later. The app is not in any store — it ships through beta distribution.
- **Engines**: install the ones you use. DSH needs the `dsh-mizar` plugin; Claude Code and Codex need their CLIs already on the machine. With none of them the window still opens, just with no sessions in it.

<a id="pair"></a>

## Three steps

1. Install AGI Mizar and open it.
2. Add your engines on the Agents page — the plugin is one command, Claude Code and Codex are picked up from the machine.
3. Sign in to the same account on both. Once the phone signs in, this computer appears in the list; tap it.

**That's all.** No token, no address, no config file, and no QR code to scan.

The account exists only so the two devices can find each other; the conversation never goes through it.

<a id="features"></a>

## What it does

**Three agents, one window.** Each is reached its own way:

| Engine | How it is wired | What you get |
|---|---|---|
| **DSH** | Install the `dsh-mizar` plugin and restart DSH | DSH dials back over loopback; sessions, tool calls and approvals all present |
| **Claude Code** | A `claude` CLI already on the machine | Reads its transcripts, watches and answers approvals through hooks |
| **Codex** | A Codex CLI already on the machine | Drives `codex app-server`; approvals are its own requests |

**The home page is a ledger, not a chat log.** Conversation stays between you and the agent — the home page only counts: how many turns ran, how many tokens they used, which workspaces moved. To read the conversation, use the phone.

**What the phone can do is what the window can do.** Sending a message, interrupting, allowing once, rejecting — same local API. There is no feature tier that only exists on the phone.

<a id="connect"></a>

## Connections

```mermaid
flowchart LR
  P["Phone"] ---|"same LAN"| M["Computer · AGI Mizar"]
  P ---|"different network"| R["Relay"] --- M
  M --- E["DSH / Claude Code / Codex"]
```

**The relay is the fallback for "not on the same network", not the first choice.** On the same Wi-Fi the phone reaches the computer directly, with no server in between; only on cellular does it go through the relay. Both routes are stored, and reconnecting picks whichever answers.

**The desktop app opens no inbound port.** Every connection goes outward: the DSH plugin dials loopback, the relay is an outbound WebSocket. Nothing on the computer needs to be exposed.

**The relay can be self-hosted.** Under Settings → Server, pick a custom server and enter its address and access code; [DSH-Mizar-Relay](https://github.com/DSH-Mizar-Dev/DSH-Mizar-Relay) is the same server. Self-hosted mode needs no account — the phone instead picks a computer from the server's list and types the code that computer shows.

<a id="tray"></a>

## Tray and background

**Closing the window is not quitting.** Click close and the window tucks away while the kernel keeps running, so the phone still connects. That is the default, not a missing quit path.

- The tray icon (menu bar on macOS, notification area on Windows) is the real door: open the window, check status, quit.
- Settings → Startup & Window lets it start at login, or makes closing the window quit.
- The tray icon follows the system theme.

<a id="privacy"></a>

## Privacy

- **The conversation stays local.** Session content, files and tool output live on your computer; the relay forwards WebSocket frames and stores nothing.
- **The account is for discovery.** It holds an email, a username, a password hash (or the Apple sign-in subject) and the devices that signed in, so the phone can find this computer.
- **Anonymous usage data is shared by default and can be turned off.** Settings → Data & Privacy disables it; before upload the app strips accounts, device names, paths, emails and keys.
- No analytics SDK, no ad SDK, no third-party tracking.

<a id="repos"></a>

## Related repositories

| | |
|---|---|
| This repository | The desktop app: kernel, three engine adapters, phone-side server, Tauri shell |
| [DSH-Mizar](https://github.com/DSH-Mizar-Dev/DSH-Mizar) | The DSH plugin that attaches a DSH process here |
| [DSH-Mizar-iOS](https://github.com/DSH-Mizar-Dev/DSH-Mizar-iOS) | The iPhone / iPad app |
| [DSH-Mizar-Relay](https://github.com/DSH-Mizar-Dev/DSH-Mizar-Relay) | The relay server, or your own |
| [Mizarllm](https://github.com/DSH-Mizar-Dev/Mizarllm) | The judge model that decides whether a turn finished (optional) |

<a id="dev"></a>

<details>
<summary><b>Development</b></summary>

<br>

Rust 1.90 or later; the window is Tauri 2 with a React front end. Platform dependencies and pitfalls are in [`docs/windows.md`](docs/windows.md) and [`docs/linux.md`](docs/linux.md).

```sh
cargo test                     # kernel and engine unit tests
cargo run -p agi-daemon        # kernel only, no window
cargo run -p agi-app           # the window; it prints the address it loads
scripts/dev-app.sh             # same, bundled as a .app with an icon

cd ui && npm install && npm run build   # after front-end changes: embedded at compile time
cd ui && npm run dev                    # hot reload, proxied to 127.0.0.1:19392
```

On Windows prepare `crates/agi-app/resources/` before building (`tauri-build` validates it at compile time); `scripts\fetch-llama.ps1 -Stub` is enough to get past compilation.

**Layout**

| | |
|---|---|
| `agi-protocol` | Shared types: domain model, DSH Link v1 frames, local API contract |
| `agi-engine` `agi-engine-dsh` `agi-engine-codex` `agi-engine-claude` `agi-hook-shim` | Engine adapters: one trait, three wirings, plus the GUI-less binary Claude Code hooks call |
| `agi-mizar` `agi-peer` `agi-remote` `agi-lan` | Phone side: pairing, devices, Mizar v1 WebSocket; same-account remote agent client and MCP/CLI bridge; LAN identity and discovery |
| `agi-platform` `agi-layout` `agi-computer-use` | Platform seams (home, PATH, opening URLs), turn-completion gate, computer-use takeover |
| `agi-core` `agi-boot` `agi-app` `agi-daemon` | Kernel (state aggregation + local API), boot sequence, Tauri shell, headless runner |
| `ui/` | React front end, embedded into the kernel at compile time |
| `docs/` | [Kernel architecture](docs/architecture.md), [phone protocol](docs/protocol-v1.md), [packaging and release](docs/release.md) |

The full module-by-module explanation is in [`docs/architecture.md`](docs/architecture.md).

**Three hard rules**

1. **The front end does not use Tauri IPC.** The kernel is a daemon and its local API is HTTP + WebSocket. The page runs in a browser or under a CLI; Tauri only opens the window and hands it the port and token.
2. **The DSH plugin dials in, we never dial out.** The desktop listens on `/dsh` and the plugin is the client. Neither side opens an inbound port.
3. **Engines expose only what a person can do.** Read a session, read the conversation, send a message, interrupt, answer, switch model, switch permission. Everything else goes through its own escape hatch instead of growing the trait.

**Packaging**

```sh
cargo install tauri-cli --version '^2' --locked   # once
scripts/package.sh             # current platform
scripts/package.sh --universal # macOS: arm64 + x86_64
```

```powershell
scripts\package.ps1 -FetchLlama          # Windows, NSIS installer by default
scripts\package.ps1 -Bundles nsis,msi    # also MSI (needs WiX; per-machine install)
```

Artifacts land in `target/release/bundle/`; signing, notarization, the updater and CI are documented in [`docs/release.md`](docs/release.md).

</details>

<a id="license"></a>

## License

Released under the **GNU General Public License v3.0** (GPLv3, SPDX: `GPL-3.0-only`). See [LICENSE](LICENSE).
