# ToyBox Smash

A locked, fullscreen 3D keyboard-smash playground for toddlers on Windows.

[![CI](https://github.com/Omar300HP/Toybox/actions/workflows/ci.yml/badge.svg)](https://github.com/Omar300HP/Toybox/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/Omar300HP/Toybox)](https://github.com/Omar300HP/Toybox/releases/latest)
[![Licence: MIT](https://img.shields.io/badge/licence-MIT-blue)](LICENSE)
![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%7C%2011-0078d4)

<p>
  <img src="docs/media/demo-girly.webp" alt="Girly mode: toys, letters and confetti popping as keys are pressed" width="49%">
  <img src="docs/media/demo-boys.webp" alt="Boys mode: toys, letters and confetti popping as keys are pressed" width="49%">
</p>

I built it for my toddler, who loves pressing keys. Every key press makes glossy 3D toys pop up, with floating letters and numbers, confetti, a marimba note and animal sounds. Quick presses build combos, and every 12th press of an unbroken streak sets off a big celebration. Meanwhile the keyboard is locked, so little hands stay in the game.

## Download

Get it from the **[latest release](https://github.com/Omar300HP/Toybox/releases/latest)** (64-bit Windows 10 or 11). Pick one:

| File | What it is |
|---|---|
| `ToyBoxSmash-Setup-x64.exe` | Installer, with a Start Menu entry and an optional Desktop shortcut |
| `ToyBoxSmash-portable-x64.exe` | A single file you can run from any folder |

**Windows may warn you.** The files are not code-signed, so SmartScreen may say "Windows protected your PC". Choose **More info**, then **Run anyway**. If you want to check your download first, compare its hash with the one in `SHA256SUMS.txt` on the release page:

```powershell
Get-FileHash .\ToyBoxSmash-Setup-x64.exe -Algorithm SHA256
```

## Quick start

1. Start the game. It opens on the **Home** screen, which is not locked.
2. Pick Girly or Boys mode, adjust the settings, and **change the password**.
3. Press **Start Playing**. The screen is now locked and every key makes toys pop.

> [!WARNING]
> The default password is `parent`. Change it on the Home screen before handing over the PC.

<p>
  <img src="docs/media/home.webp" alt="The Home screen with the Start Playing button and settings" width="32%">
  <img src="docs/media/play-girly.webp" alt="Playing in Girly mode" width="32%">
  <img src="docs/media/play-boys.webp" alt="Playing in Boys mode" width="32%">
</p>

## How to stop playing

- **Type your password at any time.** No box appears; you land back on Home.
- Or press **Ctrl+Alt+Shift+Q**, type the password in the box and press Enter. A password is always required.
- The box closes and play resumes after 3 wrong tries, **Esc**, or 12 seconds without typing.
- To close the game, use **Quit** in the top-right corner of the Home card.

## What is blocked, and what is not

While playing:

- Keys are swallowed, including Alt+Tab, the Windows key, Ctrl+Esc, Alt+F4 and Ctrl+Shift+Esc.
- The Sticky, Filter and Toggle Keys shortcuts are disabled, so their popups do not appear.
- The game stays on top and in front.
- The mouse can be kept on the game screen and hidden (both are settings).

**Ctrl+Alt+Del and Win+L always work.** No app can block them, and they are your way out. If you open Task Manager (or Task Slinger, when it replaces Task Manager) through Ctrl+Alt+Del, it is allowed above the game and you can type in it. The lock resumes when you close it.

This is a toy for keeping a toddler's key presses harmless, not a security product. Stay nearby.

## Settings

All on the Home screen:

- Girly or Boys mode
- Sound on/off and volume
- Show letters and numbers
- Hide mouse pointer
- Keep mouse on this screen
- Graphics: Smooth (4x MSAA) or Fast (for old PCs)
- Password: 4 to 16 letters or digits, not case-sensitive

## Forgot the password?

1. Press Ctrl+Alt+Del and open Task Manager.
2. End the game: `toybox_smash.exe` if installed, `ToyBoxSmash-portable-x64.exe` if portable.
3. Delete `%APPDATA%\ToddlerPlayground\config.json`.

The password is `parent` again (and the other settings return to their defaults).

## Privacy and the keyboard hook

A program that locks the keyboard should say what it does with it.

- The game uses a low-level Windows keyboard hook. It is installed while the game runs, but it **swallows keys only while playing** (including while the password box is open). On the Home screen it passes them on.
- To spot your password while playing, it remembers **the last 32 letters and digits** typed, in memory only.
- What is typed is **not written to disk**. The one exception is the opt-in developer flag `--test-log <path>`: with it, the code of every key pressed while locked is written to that file, **including your password**. It is off unless you start the game with it.
- The game has no networking code: no accounts, no telemetry, no update checks.
- Settings are stored on your PC in `%APPDATA%\ToddlerPlayground\config.json`. The password is stored there as a salted SHA-256 hash, not as text.
- If the game crashes, it adds the error details to `log.txt` in the same folder.

The code is in [`src/kiosk.rs`](src/kiosk.rs), [`src/unlock.rs`](src/unlock.rs) and [`src/testlog.rs`](src/testlog.rs).

---

## For developers

ToyBox Smash is written in Rust with winit, wgpu, egui and rodio. The full notes are in [docs/TECHNICAL.md](docs/TECHNICAL.md).

### Build

You need Rust on Windows.

```powershell
cargo build --release
```

The output is `target\release\toybox_smash.exe`. Models (`.glb`) and sounds (`.wav`) are embedded in the exe, so it runs from any folder. With the MSVC toolchain the C runtime is linked statically.

The installer needs Inno Setup 6:

```powershell
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" installer\ToyBoxSmash.iss
```

It creates `installer\dist\ToyBoxSmash-Setup-x64.exe`. Pushing a `v*` tag that matches the version in `Cargo.toml` builds and publishes a release.

### Command-line flags

| Flag | Meaning |
|---|---|
| `--play` | Start directly in locked Playing mode |
| `--config <path>` | Settings file (created with defaults if missing) |
| `--test-log <path>` | Append end-to-end test lines (records key codes, see above) |
| `--auto-exit <secs>` | Failsafe: release all locks and exit after this many seconds |
| `--selftest <dir>` | Offscreen render test: no window, no hooks |
| `--software-gpu` | Force the software renderer (WARP), to test weak machines |

### Tests

```powershell
cargo test
.\target\release\toybox_smash.exe --selftest selftest-out
powershell -ExecutionPolicy Bypass -File scripts\e2e_kiosk.ps1
```

- `cargo test` covers the pure logic.
- `--selftest` renders scripted scenes and writes captures, frame times and sample media.
- The end-to-end script **locks your keyboard and takes over the screen for about 3 minutes**. Do not touch the keyboard or mouse while it runs. Build the release exe first.

### Architecture

- `app.rs` owns the window and event loop and connects everything.
- `kiosk.rs` is the Win32 lock; `modes.rs` is the Home / Playing / Unlock state machine.
- `world.rs` and its helpers are a pure simulation with no GPU or Windows types.
- `render.rs` draws with wgpu, `ui.rs` with egui, and `audio.rs` plays sound through rodio.

### A winit gotcha

Keep winit's raw-input registration off (`event_loop.listen_device_events(DeviceEvents::Never)` in `src/app.rs`). With winit's default, Windows stops calling the `WH_KEYBOARD_LL` hook while the window is in the foreground, which silently disables the keyboard lock.

### Performance

Measured on an Intel UHD integrated GPU at 1920x1080: about 4.5 ms per frame in Smooth and 2.0 ms in Fast. If frames average more than 20 ms, the game lowers quality by itself: first 4x MSAA, then the 3D resolution. Software-renderer figures are in [docs/TECHNICAL.md](docs/TECHNICAL.md#performance).

## Licence

[MIT](LICENSE). Releases include `THIRD-PARTY-LICENSES.html` for the libraries and fonts used.
