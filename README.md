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
  <img alt="Binary size" src="https://img.shields.io/badge/binary-1.06%20MB-3ed6a0?labelColor=1f2125">
  <img alt="Memory" src="https://img.shields.io/badge/RAM-~10%20MB%20resident-e8b662?labelColor=1f2125">
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-e8b662?labelColor=1f2125">
</p>

![openhop-rs desktop window](docs/screenshot.png)

**openhop-rs** sits quietly in your Windows tray and keeps
[OpenCode](https://opencode.ai/) going when the free-tier limit arrives:

1. **Watches** OpenCode's log for the free-limit message.
2. **Pauses** new OpenCode requests — the local proxy answers `503` for OpenCode
   hosts while in-flight responses drain, and the optional `opencode-warp.exe` helper
   is moved to a fresh exit — while it **hops** to a fresh internet address through
   Cloudflare WARP.
3. **Continues** the waiting chat in place once the new IP is live (sends one
   `continue` and verifies it arrived through SQLite). A chat is only resumed while
   its latest SQLite message is still the free-limit idle row. An optional *Open a
   new chat at the limit* mode carries the work over to a fresh chat with a full
   context handoff.
4. **Checks** each new exit IP with a zero-quota reachability check before sending
   any `continue`; the old hidden IP-test chat is retired.
5. **Shows** an estimated free-limit meter in the window (`FREE LIMIT · EST.`) and
   native tray alerts when a rotation is imminent, happening and done.

It listens on a fail-closed local proxy (`127.0.0.1:41987` by default) so OpenCode
never silently leaks your real IP. The usage meter is an honest local estimate —
OpenCode does not expose a quota figure: it counts free-model assistant calls in
OpenCode's SQLite DB since the current IP/rotation started against a capacity
estimate calibrated from observed walls (450 calls until the first observation).
The pause window is short and lifts automatically as soon as the new IP is applied.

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
| Single binary | 19.1 MB PyInstaller bundle | **1.06 MB** (~18× smaller) |
| Tray + guard + keeper + proxy | ~149 MB across three Python processes | **10.2 MB** working set (2.7 MB private), one process |
| Window open | + ~111 MB child process + WebView2 | **+13.1 MB** (2.4 MB private) — **~23 MB total** |
| Runtime dependencies | CPython, pywebview/.NET, WebView2, psutil, pystray, Pillow, bundled SQLite | none — raw Win32/GDI FFI + system `winsqlite3.dll` |
| Startup | Python bundle extraction | listening on the proxy port in **~1.3 s** |
| Idle CPU | — | **0–0.3%** of one core; window 0% when static or closed |
| Animated orb | — | 25 fps, **~1.3–1.6%** of one core while visible, 0% otherwise |

The whole supervisor stack (proxy, guard, keeper, tray) is threads in one process;
the window draws with plain GDI and only repaints the 130 px orb slice while the
protected orb is animating.

## Features

- **Fail-closed proxy** on `127.0.0.1` — leak checks and WARP repair in the background.
- **Rotation pause gate** — while the guard is rotating to a new IP, new OpenCode
  requests get `503` from the proxy (already-streaming responses finish on their
  own), and the optional `opencode-warp.exe` helper (used by the OpenCode-WARP
  plugin on `127.0.0.1:8118`) is moved to a fresh exit. The gate lifts once the new
  IP is applied, and a detached watchdog clears a stale gate if the guard dies
  mid-rotation. The window shows `ROTATING` / `Changing IP — OpenCode paused` and
  the tray icon turns amber.
- **Native alerts** — tray toasts for *Rotating IP now*, *Free limit reached*,
  *New IP live* and *Rotation ended*.
- **Free-limit estimate meter** — `FREE LIMIT · EST. ~N% used · calls / ~cap calls`
  in the hero card, computed from OpenCode's SQLite DB for the current IP/rotation
  and re-calibrated whenever a real wall is observed.
- **WARP /64 rotation** when the limit appears, followed by a zero-quota
  reachability check on the new exit before any chat is resumed.
- **Continue recovery** — sends one `continue` in the waiting chat once the new IP
  is live and verifies it arrived through SQLite. A chat is only resumed when its
  latest SQLite message is still a free-limit idle row, and the guard is the single
  owner of rotation/continue (companion plugins stay passive). Repeated walls are
  bounded (10 failed hops, then a 5-minute rotation backoff). Optional *Open a new
  chat at the limit* mode hands off to a fresh chat with the original request,
  compaction summary, recent transcript, tool/sub-agent lines, last reasoning thought
  and the complete final assistant output (up to 24,000 chars).
- **Native "Observatory" window** — night-sky GDI UI, animated protected orb, usage
  meter, hi-res toggle sprites, tray icon, embedded badge; no WebView, no console
  window (the exe is a GUI-subsystem binary).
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
| `src/guard.rs` | OpenCode log watcher, limit detection, rotation gate, notifications and continue/handoff orchestration |
| `src/helper.rs` | Optional OpenCode-WARP helper control: rotate exit, detached resume watchdog |
| `src/keeper.rs` | WARP supervision, reconnects, leak repair, heartbeats |
| `src/oc.rs` | OpenCode session/SQLite/log handling, handoff text builder, continue checks |
| `src/probe.rs` | Legacy hidden IP-test chat identifiers (probe retired; guard uses a zero-quota reachability check) |
| `src/sqlite.rs` | FFI to the system `winsqlite3.dll` |
| `src/ui.rs` | Win32/GDI window, tray icon, animated orb, toggles, back-buffered rendering |
| `src/tor.rs`, `src/warp.rs` | Tor fallback process control and WARP CLI integration |
| `src/net.rs`, `src/pacing.rs` | Sockets/SOCKS5 helpers and pacing |
| `src/util.rs`, `src/win.rs` | Config paths, logging, Win32 helpers |
| `build_assets.py`, `tools/emblem_data.py`, `embed_icon.py` | Asset pipeline and PE icon embedding |

## Scope & status

- Live-tested on Windows 11 with OpenCode Desktop/CLI and Cloudflare WARP: proxy
  startup, `newip` IP rotation, a natural free-limit wall → WARP `/64` rotation →
  zero-quota reachability check → one same-chat `continue` → active assistant
  messages verified in SQLite, the rotation pause gate (proxy `503` for new
  requests while in-flight streams drain, gate lifted when the new IP applied),
  duplicate-resume filtering, repeated-wall backoff, the estimated usage meter,
  tray alerts, live CLI round-trips through the proxy, and the tray/window UI.
- Not yet exercised live: the Tor / custom-proxy / VPN paths (implemented) and the
  optional new-chat handoff path on a live wall.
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
