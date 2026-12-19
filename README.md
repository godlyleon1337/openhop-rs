<p align="center">
  <img src="docs/icon.png" width="112" alt="openhop-rs emblem">
</p>

<h1 align="center">openhop-rs</h1>

<p align="center">
  <b>Keep OpenCode going when the free usage limit hits.</b><br>
  A tiny native Rust rewrite of <a href="https://openhop.cfd">openhop</a> — fixed and better.<br>
  <sub>by <a href="https://github.com/godlyleon1337">@godlyleon1337</a></sub>
</p>

<p align="center">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-native-f2b318?labelColor=1f2125">
  <img alt="Windows 10/11" src="https://img.shields.io/badge/Windows-10%20%2F%2011-3ed6a0?labelColor=1f2125">
  <img alt="Binary size" src="https://img.shields.io/badge/binary-1.04%20MB-3ed6a0?labelColor=1f2125">
  <img alt="Memory" src="https://img.shields.io/badge/RAM-~9%20MB%20resident-e8b662?labelColor=1f2125">
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-e8b662?labelColor=1f2125">
</p>

![openhop-rs desktop window](docs/screenshot.png)

**openhop-rs** sits quietly in your Windows tray and keeps
[OpenCode](https://opencode.ai/) going when the free-tier limit arrives:

1. **Watches** OpenCode's log for the free-limit message.
2. **Hops** to a fresh internet address through Cloudflare WARP.
3. **Hands off** the work to a fresh chat — carrying over your request, the last
   summary, recent transcript and the full final assistant output (up to 24,000 chars).
4. **Continues** automatically and verifies the reply arrived through SQLite.
5. **Tests** each new exit IP in a hidden archived chat before you lose a turn.

It listens on a fail-closed local proxy (`127.0.0.1:41987` by default) so OpenCode
never silently leaks your real IP.

> The desktop window is titled **DeepSeek Heaven** (the working title). The public
> repository ships a neutral ring-and-infinity emblem.

---

## Why Rust?

This is a from-scratch native rewrite of the Python app: one small executable, no
interpreter, no WebView and no bundled SQLite. Measured on one Windows 11 machine at
125% display scaling; the Python column is from an earlier recorded run of the
Python build.

| | Python `openhop.exe` (recorded) | `openhop-rs` (measured) |
|---|---|---|
| Single binary | 19.1 MB PyInstaller bundle | **1.04 MB** (~18× smaller) |
| Tray + guard + keeper + proxy | ~149 MB across three Python processes | **9.3 MB** working set (2.3 MB private), one process |
| Window open | + ~111 MB child process + WebView2 | **+11.5 MB** (2.0 MB private) — **~21 MB total** |
| Runtime dependencies | CPython, pywebview/.NET, WebView2, psutil, pystray, Pillow, bundled SQLite | none — raw Win32/GDI FFI + system `winsqlite3.dll` |
| Startup | Python bundle extraction | listening on the proxy port in **~1.3 s** |
| Idle CPU | — | **0–0.3%** of one core; window 0% when static or closed |
| Animated orb | — | 25 fps, **~1.3–1.6%** of one core while visible, 0% otherwise |

The whole supervisor stack (proxy, guard, keeper, tray) is threads in one process;
the window draws with plain GDI and only repaints the 130 px orb slice while the
protected orb is animating.

## Features

- **Fail-closed proxy** on `127.0.0.1` — leak checks and WARP repair in the background.
- **WARP /64 rotation** when the limit appears, with exit-IP probing in a hidden
  archived chat.
- **Chat handoff** that keeps the original request, compaction summary, recent
  transcript, tool/sub-agent lines, the last reasoning thought and the complete
  final assistant output (up to 24,000 chars).
- **Native "Observatory" window** — night-sky GDI UI, animated protected orb, hi-res
  toggle sprites, tray icon, embedded badge; no WebView, no console window (the exe
  is a GUI-subsystem binary).
- **Automation toggles** — auto-rotate on usage limit, open a new chat at the limit,
  Tor fallback when WARP runs out, test each new IP first, start with Windows.

## Build from source

Prebuilt binaries are not published here — build it yourself.

**Requirements:** Windows 10/11 x64, a stable [Rust](https://rustup.rs/) toolchain,
[OpenCode](https://opencode.ai/) installed, and Cloudflare WARP for the default mode.
Assets are committed, so no Python is needed for a plain build.

```powershell
cargo build --release
python embed_icon.py target\release\openhop-rs.exe   # optional: embed assets\icon.ico (needs pywin32)
```

The result is `target\release\openhop-rs.exe`.

### Run

```powershell
openhop-rs.exe                            # tray + window (default port 41987)
openhop-rs.exe --tray --port 41988        # supervisor only (tray)
openhop-rs.exe --window --port 41988      # window, attached to the running supervisor
openhop-rs.exe --lane [opencode args...]  # run the OpenCode CLI through the local proxy
```

- `--port <n>` — local proxy port (default `41987`).
- `--upstream <host:port>` — upstream SOCKS5 (default `127.0.0.1:40000`, WARP).
- `OPENHOP_RS_DATA`, `OPENHOP_RS_PORT`, `OPENHOP_RS_UPSTREAM` — env overrides.
- Data lives in `%LOCALAPPDATA%\openhop-rs\`. On first run the settings file is
  copied from `%LOCALAPPDATA%\openhop\app_settings.json` when present; otherwise
  defaults are used.
- To route the CLI through it, point your `opencode` wrapper/shim at
  `openhop-rs.exe --lane` (the original openhop setup already wires this up).

### Regenerating assets (optional)

Needs Python with Pillow, Chrome or Edge (for SVG rendering), and pywin32 for icon
embedding:

```powershell
pip install pillow pywin32
python build_assets.py
cargo build --release
python embed_icon.py target\release\openhop-rs.exe
```

`build_assets.py` renders `assets/mark.svg`, `assets/glyph.svg` and the toggle SVGs
with headless Chrome/Edge and writes the raw `.bgra` files embedded into the binary
via `include_bytes!`, plus PNG/ICO copies. `assets/badge-source.png` is the neutral
app/tray badge.

## Project layout

| Path | Role |
|---|---|
| `src/main.rs` | Entry point and CLI modes (`--tray`, `--window`, `--lane`, `--guard`, `--keeper`, `--proxy`) |
| `src/proxy.rs` | Fail-closed local HTTP proxy and upstream dialing |
| `src/guard.rs` | OpenCode log watcher, limit detection, rotation and handoff orchestration |
| `src/keeper.rs` | WARP supervision, reconnects, leak repair, heartbeats |
| `src/oc.rs` | OpenCode session/SQLite/log handling, handoff text builder, continue checks |
| `src/probe.rs` | Hidden archived IP-test chat |
| `src/sqlite.rs` | FFI to the system `winsqlite3.dll` |
| `src/ui.rs` | Win32/GDI window, tray icon, animated orb, toggles, back-buffered rendering |
| `src/tor.rs`, `src/warp.rs` | Tor fallback process control and WARP CLI integration |
| `src/net.rs`, `src/pacing.rs` | Sockets/SOCKS5 helpers and pacing |
| `src/util.rs`, `src/win.rs` | Config paths, logging, Win32 helpers |
| `build_assets.py`, `tools/emblem_data.py`, `embed_icon.py` | Asset pipeline and PE icon embedding |

## Scope & status

- Live-tested on Windows 11 with OpenCode Desktop/CLI and Cloudflare WARP: proxy
  startup, `newip` IP rotation, a synthetic free-limit wall → rotate → probe → new
  chat → continue, live CLI round-trips through the proxy, and the tray/window UI.
- Not yet exercised end-to-end: a natural (non-synthetic) free-limit exhaustion, and
  the Tor / custom-proxy / VPN paths (implemented, not live-tested).
- Compared with the Python app, the UI does not include the open-OpenCode /
  repair-service buttons or an auto-updater.
- Windows only (Win32/GDI).

## Credits & license

- Original **openhop** — [openhop.cfd](https://openhop.cfd); based on
  [Opencode Unlimited](https://github.com/ShadowySphinX/Opencode-Unlimited-Limit-Bypass-)
  by **Avatar (ShadowySphinX)**.
- Rust rewrite, rendering and UI — **@godlyleon1337**.

[MIT](LICENSE) © 2026 Avatar (ShadowySphinX); modifications © 2026 openhop
(https://openhop.cfd); Rust rewrite © 2026 @godlyleon1337.

**Disclaimer:** This is an independent, unofficial project. It is not affiliated
with or endorsed by DeepSeek, OpenCode, or Cloudflare. All trademarks belong to
their respective owners. Use at your own risk and follow the terms of the services
you use.
