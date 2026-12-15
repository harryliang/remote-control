<div align="center">
  <img src="apps/remote-control/assets/icon.svg" width="84" alt="Remote Control" />
  <h1>Remote Control</h1>
  <p><a href="README.md">简体中文</a> · <strong>English</strong></p>
  <p>
    <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20%7C%20macOS%2013%2B%20(Beta)%20%7C%20Linux%20(Beta)%20%7C%20Android%2010%2B%20%7C%20iOS%2016%2B%20(Beta)-475569?style=flat-square" alt="Platform" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-AGPL--3.0-64748b?style=flat-square" alt="License" /></a>
  </p>
  <p><strong>Open-source, account-free cross-platform remote desktop, terminal &amp; AI Agent control tool</strong></p>
  <p>Rust &amp; iroh · Windows / macOS / Linux Cross-Control · 144 fps / 4:4:4 · Two-Way File Transfer · Virtual &amp; Privacy Display · Xbox Gamepad · Self-hosted relay</p>
  <p>
    <a href="https://github.com/Peteroooooooo/remote-control/releases/latest"><strong>Download (GitHub)</strong></a> ·
    <a href="https://cnb.cool/peteroooooooo/remote-control/-/releases"><strong>CNB Mirror</strong></a>
  </p>
  <p>
    <a href="https://peteroooooooo.github.io/remote-control/?lang=en"><strong>Live Demo →</strong></a>
  </p>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/lobby-devices-en-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/images/lobby-devices-en-light.png" />
    <img src="docs/images/lobby-devices-en.png" width="800" alt="Remote Control Lobby" />
  </picture>
</div>

> [!IMPORTANT]
> **Updating & Compatibility**: Major releases are **not guaranteed to stay backward-compatible**. When upgrading across major versions, please **update all Windows / macOS / Linux desktops, Android / iOS devices, and self-hosted `rc-relay` servers together** — mixing old and new versions may cause connection failures or mid-session disconnects.

---

## Key Highlights

- **High-FPS Cross-Platform Desktop**: Windows, macOS (Beta), and Linux (Beta, X11 / Wayland & headless) can all host and control—up to 144 fps, 4:4:4 crisp text, lossless audio, two-way file clipboard, and cross-monitor window pulling. Windows hosts also support virtual screens, per-monitor scaling, pop-out windows, game mouse, and lock-screen control.
- **Two-Way File & Text Transfer**: Send files, folders, and text across Windows, macOS, Linux, Android, and iOS with resumable transfers, offline queued delivery, accept/decline prompts, custom save folders, and live lock-screen/permission revocation.
- **Privacy Screen**: One click hides the remote screen and locks local input against onlookers, with optional auto-enable on connect and auto-lock on disconnect (Windows and macOS hosts).
- **Mobile & Tablet PC Hub**: Both Android and iOS (Beta) control Windows, macOS, and Linux with a live desktop & window hub, Trackpad / Direct-Touch modes, floating keyboard, and external mouse/keyboard. Android adds native multitouch and virtual gamepads ([Android Guide](docs/guides/android.en.md)); iOS adds Picture-in-Picture and Apple Pencil ([iOS Guide](docs/guides/ios.en.md)).
- **Xbox Gamepad**: Windows hosts support physical controller passthrough and Android on-screen virtual gamepads (up to 4 slots with rumble).
- **Native AI Agent & CLI**: One-click Skill install lets Claude Code and Codex run commands, transfer files, capture screenshots, and drive desktop apps across devices.
- **Lightweight & Account-Free**: One ~28 MB portable Windows exe, a native macOS app ([macOS Guide](docs/guides/macos.md)), and Linux desktop/headless `.deb` & `.tar.gz` packages—no sign-in required, with custom themes and QR pairing.
- **Steady on Weak Networks**: End-to-end encrypted over QUIC with dynamic loss recovery; when direct connections fail, self-host `rc-relay` with automatic multi-relay failover and built-in Network Diagnostics.

---

## Comparison

| | Remote Control | RustDesk | Sunshine / Apollo + Moonlight | UU Remote | ToDesk / Sunlogin |
| --- | --- | --- | --- | --- | --- |
| **Platforms** | Win + macOS / Linux (Beta); Android + iOS (Beta, controller only) | All platforms (incl. Web) | All platforms (Apollo host is Win-only) | All platforms | All platforms |
| **Account & Pricing** | No account · Open-source & free | No account · Open-source (Pro paid) | No account · Open-source & free | Login required · Closed-source (VIP for high quality) | Account required · Closed-source (paid tiers) |
| **Connection** | Direct first · No free public relay (self-hostable) | Direct first · Free public relays or self-hosted | LAN / own VPN (no relay) | Built-in commercial relays | Built-in relays; Sunlogin adds wake hardware |
| **Video & Audio** | Up to 144 fps · 4:4:4 · Lossless audio (no HDR / mic) | Up to 120 fps · 4:4:4 · AV1 | 120+ fps · 4:4:4 · AV1 & True HDR | Free: 30 fps (with mic); VIP: 4K 144 fps / HDR | Free: 1080p 30 fps; Paid: 4K 144 Hz / HDR |
| **Displays & Privacy** | Privacy Screen + window pulling; virtual screens & scaling Win-only | Virtual display + Privacy Mode + multi-monitor | Apollo auto virtual displays (with HDR) | Free privacy screen; VIP virtual & secondary displays | Virtual display & privacy screen (mostly paid) |
| **Mobile UX** | PC Hub + Trackpad/Touch + floating keyboard; Android adds virtual pad, iOS adds PiP & Pencil | Full-screen + trackpad | Full-screen; Artemis adds trackpad/touch | Full-screen + game overlay (VIP cloud keymaps) | Full-screen + trackpad / Bluetooth KB & mouse |
| **Gamepad** | Xbox 360 + rumble (Win host only) | No | Multi-gamepad (incl. PS gyro) + virtual pad | Free physical & virtual gamepad | Gamepad mapping (mostly paid) |
| **AI / CLI** | Native CLI + remote GUI control, one-click Claude Code / Codex | No official CLI (third-party MCPs exist) | No | Free `uuyc-cli` (devices & shell, no GUI control) | No official CLI |

> Note: Based on public information as of December 2026. PRs and Issues to correct anything outdated are welcome.

**When is another tool a better fit?**

- Need **mobile hosting / web client**, or a **notarized, out-of-the-box commercial macOS / Linux suite** → **RustDesk** or commercial tools.
- Primary goal is **AAA game streaming** (true HDR, AV1, PlayStation gyro) → **Sunshine / Apollo + Moonlight / Artemis**.
- Want **zero network or relay setup** with built-in public relays, cloud game keymaps, or wake hardware → **UU Remote, ToDesk, or Sunlogin**.

---

## Current Limitations

- **Platforms & Beta**: No Windows ARM64 or web client yet; mobile devices can only control computers, not be controlled. macOS, Linux, and iOS are currently in Beta—macOS and Linux do not yet support virtual displays, gamepads, or auto-updates (Linux desktop also lacks Privacy Screen and relies on system FFmpeg / PipeWire or X11 libraries), and iOS requires sideloading.
- **No free public relay**: Relies on direct connections and basic NAT hole-punching; on strict corporate or campus networks, try [EasyTier](https://github.com/EasyTier/EasyTier) first or self-host `rc-relay`.
- **Video & peripherals**: No true HDR, AV1 encoding, or USB / printer redirection; gamepad support emulates Xbox 360 on Windows hosts only (no PS gyro or cloud KB/M game profiles).
- **Audio & sessions**: Audio streams one way from the remote computer (no mic passthrough); only one controller can connect at a time, and Wake-on-LAN is not supported.

---

## Network Performance & Self-Hosted Relay

| Network Environment | Connection Method |
| --- | --- |
| Same LAN / Wi-Fi | Direct LAN (1–5 ms) |
| Both IPv6 / Either public IP / Home broadband | Direct / NAT hole-punching |
| [EasyTier](https://github.com/EasyTier/EasyTier) / Tailscale / virtual LAN | Direct over virtual adapter |
| Strict symmetric NAT on both sides | **Try EasyTier first; self-host relay if still blocked** |
| Firewall blocks all UDP | **Self-hosted relay required** (auto TCP fallback) |

> [!TIP]
> **Recommended order for complex networks: Built-in P2P → [EasyTier](https://github.com/EasyTier/EasyTier) → Self-hosted Relay**
> Public nodes only exchange addresses for hole-punching and never relay video or input. If direct connection fails, try [EasyTier](https://github.com/EasyTier/EasyTier) first; if still blocked, deploy a self-hosted `rc-relay`.

Desktop nodes prefer UDP port `47820` so paired devices can reconnect at a stable LAN or VPN address. If the port is unavailable, the OS assigns a free port. This does not fix the router's public NAT port.

- **Weak-network & cross-border optimization**: Runs end-to-end over QUIC with congestion control and dynamic FEC to stay smooth and low-latency over mobile hotspots and unstable links.
- **UDP fast path & multi-relay failover**: `rc-relay` prefers `7843/UDP` (auto-falling back to TCP when blocked) and supports multiple relays with automatic best-route selection and failover.
- **Network Diagnostics**: Run **Settings → Network Diagnostics** or `remote-control doctor` to check IPv6, firewall, and relay reachability in one click.

---

## Quick Start

### 1. Remote Desktop (Windows / macOS / Linux)

- **Windows**: Download `remote-control.exe` from [GitHub Releases](https://github.com/Peteroooooooo/remote-control/releases/latest) or [CNB](https://cnb.cool/peteroooooooo/remote-control/-/releases) and run it directly.
- **macOS (Beta, macOS 13+)**: Download the `arm64` or `x86_64` `.zip` from [GitHub Releases](https://github.com/Peteroooooooo/remote-control/releases/latest) and move `Remote Control.app` to `/Applications`; for Gatekeeper bypass, permissions, and keymaps, see the [macOS Guide (Chinese)](docs/guides/macos.md).
- **Linux (Beta, amd64 / arm64)**: Download `.deb` or `.tar.gz` packages from [GitHub Releases](https://github.com/Peteroooooooo/remote-control/releases/latest) in either `desktop` (X11 / Wayland Portal GUI host & viewer, built on Ubuntu 24.04) or `headless` (terminal / `exec` / `cp` service only, built on Ubuntu 22.04/24.04) flavors.

Computers on the same LAN appear automatically—click **Control** to connect. Across networks, copy the host's connection code (or QR code) and press `Ctrl+V` / `⌘V` on the controller. Click **Remember** and mark frequent devices as **My Devices** for prompt-free access; virtual displays, per-monitor scaling, pop-out windows (Windows hosts only), window pulling, and Privacy Screen are all in the toolbar menus.

### 2. Control a Computer from Your Phone / Tablet (Android & iOS Beta)

Both mobile apps control **Windows, macOS, and Linux** hosts (automatically switching to Mac keymaps and shortcuts on Mac hosts) and exchange files, photos, and text both ways:

- **Android**: Install `remote-control.apk` (~7.4 MB, Android 10+, arm64) for LAN discovery, offline QR scan, PC Hub, Trackpad / Direct-Touch modes, external game mouse, and virtual gamepads—see the [Android Guide](docs/guides/android.en.md).
- **iOS / iPadOS (Beta, iOS 16+)**: Sideload the unsigned IPA from GitHub Actions for PC Hub, live Picture-in-Picture (PiP), Apple Pencil, and iPad external keyboard & mouse—see the [iOS Guide](docs/guides/ios.en.md).

<p align="center">
  <img src="docs/images/android-hub-en.png" width="760" alt="Android PC Hub" />
</p>

### 3. Background Service & Auto-Start

- **Windows**: Enable in **Settings → Background Service → Install** (admin) for boot auto-start, background presence, and lock-screen / sign-in / UAC control (lock-screen applies to **My Devices** only). Config lives in `%APPDATA%\remote-control`.
- **macOS (Beta)**: No system daemon—enable **Start at Login** in Settings to install a per-user LaunchAgent that runs hidden in the menu bar. Data lives in `~/Library/Application Support/remote-control`; pre-login (FileVault), sign-out login window, and lock-screen capture are not supported.
- **Linux (Beta)**: Supports windowless hosting via `remote-control host` or `systemd --user`; headless servers can install the `headless` package for remote shell and file transfers.

### 4. AI Agent & CLI

Install via **Settings → AI Integration → AI Skills → Install** on the controller so Claude Code / Codex can write code, troubleshoot, or drive desktop apps (**My Devices** run without prompts). Windows, macOS, and Linux hosts all support `shell`, `exec`, and `cp` (`windows` is supported on Windows and macOS); screenshots (`shot`), UI Automation (`ui`), and locked/headless GUI execution are Windows-host only. For safety, even with the Windows background service installed, commands run as a standard user by default and only elevate when `--admin` is passed (disable elevation on a host with `remote-control set ai-admin off`). Every call is logged locally for auditing.

On Windows the exe is not added to PATH; pass its full path on the CLI (in PowerShell: `& "D:\path\remote-control.exe" devices`):

```powershell
remote-control devices                                  # List online devices (supports --json)
remote-control shell laptop                             # Interactive remote shell (Win: PowerShell / Mac: zsh)
remote-control exec laptop "git status"                 # Run a command (--shell / --stdin / --detach / --timeout)
remote-control cp .\src laptop:Desktop --exclude target # Copy files/folders (with excludes; reverse to download)
remote-control windows laptop --filter Notepad --wait 5 # List windows or wait for one to appear
remote-control shot laptop                              # Capture screenshot (Win host only; JPEG by default)
remote-control ui tree laptop --hwnd 12345              # Inspect UI tree and drive apps (Win host only)
```

<details>
<summary>All CLI commands</summary>

| Command | What it does |
|---|---|
| `remote-control` | Open the lobby window |
| `devices` | List devices and online status (`--json`) |
| `view <device>` | Open a remote desktop session window directly |
| `code` | Print a one-time connection code `rc1…` (`--json`); add `--batch` on a controller to issue a reusable batch enrollment code (`--ttl` / `--max-devices` / `--revoke`) |
| `shell <device>` | Interactive remote shell (PowerShell on Windows, login shell / zsh on macOS) |
| `exec <device> "<command>"` | Run a remote command (`--shell`, `--stdin`, `-f`, `--timeout`, `--detach`; `--admin` Windows only) |
| `cp <from> <to>` | Copy files/folders (`--exclude`, `--max-size`, `device:path` for remote side) |
| `windows <device>` | List remote windows (`--filter`, `--wait`, `--json`) |
| `shot <device> [out]` | Capture remote screen (Windows host only; JPEG by default; `--hwnd`, `--monitor`, `--region`, `--vdisplay`, `--format`) |
| `ui <action> <device>` | Drive remote GUI (Windows host only; `tree` / `invoke` / `set-value` / `click` / `type` / `key` / `scroll` / `focus`) |
| `vdisplay <action>` | Manage local virtual displays and driver (Windows only; `status` / `install` / `uninstall` / `add` / `list` / `close`) |
| `deploy --config <file>` | Provision settings and install the service from `deploy.toml` (Windows only) |
| `set <setting> <value> …` | Change settings, see [section 6](#6-command-line-setup--batch-deployment-windows-hosts-only) |
| `install-service` / `uninstall-service` | Install / remove background service (Windows only, admin) |
| `service-status` | Show background service status (Windows only) |
| `doctor` | Diagnose IPv6, firewall, TUN, and relays |
| `update` | Check for and install updates (`--check` / `-y`; automatic self-replace on Windows only) |
| `id` / `host` | Print device ID / stay online headless |

</details>

### 5. Deploy a Private Relay (Required When P2P Fails)

```yaml
services:
  rc-relay:
    image: ghcr.io/peteroooooooo/rc-relay:latest
    container_name: rc-relay
    restart: unless-stopped
    network_mode: host
    volumes:
      - rc-relay:/var/lib/rc-relay

volumes:
  rc-relay:
```

1. Open `7843/TCP`, `7843/UDP` (relay & UDP fast path), and `7842/UDP` (NAT hole-punching) in your firewall / cloud security group.
2. Copy the relay code `rcr1…` from `docker logs rc-relay` or `docker exec -it rc-relay ui` into **Settings → Private Relays** (or include it in `deploy.toml` / `set relay` for batch deployment).
3. For Raspberry Pi / home broadband setups see [Home Broadband Relay Guide](docs/guides/home-relay.en.md); for custom domains & TLS see [apps/rc-relay/README.en.md](apps/rc-relay/README.en.md).

   [docs/images/relay-tui.png]

### 6. Command-Line Setup & Batch Deployment (Windows Hosts Only)

Supports zero-prompt batch enrollment, remote config / relay updates, and one-click fleet upgrades for Windows hosts.

- **GUI (share to run on target PCs)**: Enable the Fleet panel on your controller with `remote-control set fleet on`, then export `deploy.toml` (or copy the PowerShell command) and run it on target PCs to install the service and auto-enroll with zero prompts on either side.
- **CLI deployment**:

```powershell
# Controller: issue a reusable batch code rcb1… (default 24h / 50 devices; revoke anytime with --revoke)
remote-control code --batch

# Host: configure and install the background service (omit relay rcr1… on LAN-only setups)
remote-control set relay rcr1… public off host-only on allow <batch-code>
remote-control install-service
```

> Batch enrollment is **one-way** (the controller can connect, change config, and upgrade without prompts; hosts cannot control the controller). Exclude `%APPDATA%\remote-control\device.key` when capturing golden OS images.

<details>
<summary>All <code>set</code> options &amp; batch <code>deploy.bat</code> template</summary>

| Setting | Value | In the window / Notes |
|---|---|---|
| `relay` | relay code `rcr1…` | Private Relays (repeatable, auto-selects best route) |
| `allow` | `rcb1…` / `rc1…` / 64-char device ID | Recommend `rcb1…` batch code (auto-adds to controller across LAN/WAN); device ID only enables local auto-accept |
| `revoke` | device ID or `rc1…` code | Revoke controller authorization and disconnect active sessions |
| `public` / `lan` | `on` / `off` | Public Relay Assist / LAN Discovery |
| `name` | name (`""` for computer name) | Device Name |
| `language` | `auto` / `zh` / `en` | Language |
| `boot` / `lock` / `awake` | `on` / `off` | Auto-start / Lock-screen / Keep awake (service) |
| `host-only` | `on` / `off` | Host Only (hides controller UI) |
| `fleet` | `on` / `off` | Show / hide Fleet & remote-config UI in Settings |
| `ai-admin` | `on` / `off` | Allow AI / CLI `--admin` elevation (on by default, requires service) |

Place `deploy.bat` next to `remote-control.exe` (**Run as administrator**):

```bat
@echo off
"%~dp0remote-control.exe" set relay rcr1… public off host-only on allow <batch-code>
"%~dp0remote-control.exe" install-service
pause
```

</details>

---

## Updating & License

- **Windows & Android**: Check **Settings → Check for Updates** or run `remote-control update` to upgrade manually (GitHub + CNB mirrors).
- **macOS, Linux & iOS (Beta)**: macOS and Linux do not yet have auto-update or CNB mirror sync—download updates manually from [GitHub Releases](https://github.com/Peteroooooooo/remote-control/releases) (upgrade Linux `.deb` via your package manager); iOS requires re-sideloading the updated IPA.
- Licensed under AGPL-3.0, see [LICENSE](LICENSE). Community: [GitHub Discussions](https://github.com/Peteroooooooo/remote-control/discussions) · [QQ Group](https://qm.qq.com/q/lFZXQWzKuW) · [Telegram](https://t.me/+ajbWIp_ct8kwNzc0).

## Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org).

- **Committers and reviewers**: [Peteroooooooo](https://github.com/Peteroooooooo)
- **Approvers**: [Peteroooooooo](https://github.com/Peteroooooooo)
- **Privacy policy**: This program will not transfer any information to other networked systems unless specifically requested by the user or the person installing or operating it.
