# ToyBox Smash - Technical Documentation

## 1. Overview

ToyBox Smash is a native Windows 10/11 (x64) keyboard-smash game for toddlers, written in Rust. One borderless fullscreen winit window shows a 3D scene (wgpu) with an egui UI on top. While playing, a low-level keyboard hook swallows every key so the child cannot leave the game. The parent unlocks by typing a password.

The release build is one exe (`toybox_smash.exe`). The 16 glTF models (`.glb`) and 12 sound clips (`.wav`) are embedded with `include_bytes!` (`src/assets.rs`), so the exe does not read an assets folder and works from any directory. The release profile uses `opt-level` 3, thin LTO, one codegen unit, strip and `panic=abort`. Build with `cargo build --release` (default host toolchain); output is `target\release\toybox_smash.exe`. With the MSVC toolchain, `.cargo/config.toml` links the C runtime statically.

## 2. What it does

Modes (`src/modes.rs`, pure state machine):

| Mode | Description |
|---|---|
| `Home` | Unlocked egui settings screen in the same fullscreen window |
| `Playing` | Locked; keys make toys, sounds and letters |
| `UnlockPrompt` | Locked; masked password box ("Grown-ups only") |

Transitions:

| From | To | Trigger |
|---|---|---|
| `Home` | `Playing` | Start Playing button (or `--play` at startup) |
| `Playing` | `Home` | The password typed at any time (invisible, no box) |
| `Playing` | `UnlockPrompt` | Ctrl+Alt+Shift+Q. This only *opens* the box; a password is always required to reach Home |
| `UnlockPrompt` | `Home` | Correct password |
| `UnlockPrompt` | `Playing` | Esc, 12 s without input, or 3 wrong attempts. A wrong answer shakes the card |

**Settings** (Home screen, saved to `config.json`): Girly or Boys mode (8 toys each, own colors and sounds), sound on/off and volume, show letters and numbers, hide mouse pointer, keep mouse on this screen, graphics Smooth (4x MSAA) or Fast, parent password (4-16 ASCII letters/digits, not case-sensitive). The default password is `parent` and Home shows a warning while it is unchanged.

**Play:** every key press spawns a toy (bounce, squash/stretch, confetti), a big floating letter or digit, a pentatonic marimba note and, rate limited, the toy's animal sound. Rapid presses raise "heat" (bigger bursts); every 12th press of an unbroken streak (gap under 1 s) triggers a mega celebration with lower gravity. Mouse clicks also spawn toys (screen point mapped to the ground plane).

**What is blocked while locked:** every key event, including Alt+Tab, Win key, Ctrl+Esc, Alt+F4, Ctrl+Shift+Esc; the Sticky/Filter/Toggle Keys hotkeys (the Sticky Keys popup); keyboard menu mode (Alt, F10, Alt+Space, Ctrl+Esc via `WM_SYSCOMMAND`). Ctrl+Alt+Del and Win+L cannot be blocked by any program; they are the parent's guaranteed way out.

**Focus guard and parent tools:** the window is kept topmost and in the foreground (re-checked every 250 ms and whenever focus is lost). Task Manager (and Task Slinger, when it replaces Task Manager) opened through Ctrl+Alt+Del is allowed above the game; keys pass through to it, and the lock resumes when it closes. Ctrl+Shift+Esc stays blocked so a child can't open it.

**Forgot password:** Ctrl+Alt+Del, Task Manager, end `toybox_smash.exe` (or `ToyBoxSmash-portable-x64.exe` for the portable download), delete `%APPDATA%\ToddlerPlayground\config.json` (password returns to `parent`).

## 3. How it works, per subsystem

### 3.1 Entry point and CLI (`src/main.rs`)

| Flag | Meaning |
|---|---|
| `--play` | Start locked |
| `--config <path>` | Settings file (created with defaults if missing) |
| `--test-log <path>` | Append E2E test lines (see 3.12) |
| `--auto-exit <secs>` | Failsafe: release locks and exit |
| `--selftest <dir>` | Offscreen test, no window, no hooks |
| `--software-gpu` | Force the WARP software renderer, no GPU; used to test weak machines |

Unknown flags show an error box and exit with code 2. A panic hook releases all locks first (`kiosk::emergency_release`), then appends the panic to `%APPDATA%\ToddlerPlayground\log.txt`.

### 3.2 Application (`src/app.rs`)

One winit event loop, one window, no nested message loops. Entering Playing: the hook swallows keys, Sticky/Filter/Toggle hotkeys are disabled, the window is made topmost and foreground, the cursor is confined/hidden per settings. A focus guard re-asserts this every 250 ms and whenever focus is lost. Returning to Home releases all of it.

> [!IMPORTANT]
> The event loop calls `listen_device_events(DeviceEvents::Never)`. With winit's default (raw keyboard input registered for the window), Windows stops calling the `WH_KEYBOARD_LL` hook while the window is foreground, which silently disables the keyboard lock. Only window events are used.

### 3.3 Kiosk lock (`src/kiosk.rs`)

`WH_KEYBOARD_LL` hook on a dedicated thread with its own `GetMessageW` loop. The hook procedure only touches atomics and calls a callback that posts an event, so it stays within Windows' hook timeout. While locked it swallows every key event; the one exception is a key-up whose key-down was not swallowed, so no key sticks in another program. Modifier state is tracked from the hook's own events (`GetAsyncKeyState` is not updated for swallowed keys). Auto-repeat is filtered with a 256-entry pressed set; only up->down transitions are forwarded. Injected input (`SendInput`) is treated like real input. Unlocked, the hook passes everything and forwards nothing. Windows removes hooks that time out; `KioskHook::reinstall` re-registers it (called when keys reach the window while locked). Also: foreground/topmost helpers, the accessibility hotkey guard (saves and restores the original settings), and window subclassing that drops `SC_KEYMENU` and `SC_TASKLIST`.

### 3.4 Password unlock (`src/unlock.rs`, `src/modes.rs`)

Typed letters/digits go into a ring of the last 32 characters; after each character every tail of length 4..=16 is checked against the stored hash. `UnlockPrompt` limits: 12 s timeout, 3 attempts (`modes.rs`).

### 3.5 Configuration (`src/config.rs`)

Default path `%APPDATA%\ToddlerPlayground\config.json` (`--config` overrides). Saves are atomic (write `config.json.tmp`, rename). Unknown fields are ignored, missing fields take defaults. Password: random hex salt plus `sha256(salt + lowercase(password))` as hex (`password_salt`, `password_hash`). Older files still load (`theme_id`, `master_volume`, `multi_monitor_lock`, `hide_cursor` map to the new fields); old password hashes cannot be converted, so the password resets to `parent`.

### 3.6 Themes and assets (`src/theme.rs`, `src/assets.rs`)

Themes live in code: colors, the 8 toys per theme, and the sound per toy. There is no external manifest file.

| Theme | Toys |
|---|---|
| Girly | Bunny, Butterfly, Kitty, Unicorn, Duckling, Puppy, Crown, Heart |
| Boys | Rocket, Dino, Elephant, Train, Lion, Planet, Star, Robot |

### 3.7 Simulation (`src/world.rs`, `combo.rs`, `spring.rs`, `keymap.rs`, `camera.rs`)

Pure logic, no GPU/Windows types. Fixed-capacity storage (14 toys, 600 particles, 6 letters); nothing allocates per frame. Frame time is clamped to 0.1 s and integrated in substeps of at most 1/120 s. Springs (semi-implicit Euler) drive pop-in, squash/stretch and spin. `keymap` maps a key to a character and to a horizontal position following the physical keyboard layout. `camera` holds the fixed projection and screen->ground mapping.

### 3.8 Models (`src/model.rs`)

Loads the embedded `.glb` toys (several nodes/primitives, colors only through `baseColorFactor`). Each toy is flattened into one vertex buffer with node transforms applied and material colors baked in: one draw call per toy. Also builds the procedural confetti gem and shadow quad.

### 3.9 Rendering (`src/render.rs`, `src/shaders`)

wgpu: background gradient, blob shadows, toys, confetti, then egui. Works on a window surface or an offscreen texture. Expects a non-sRGB target format (the shader writes gamma-encoded colors). Optional 4x MSAA for the 3D passes (Smooth); egui draws after the resolve. If the frame interval stays above 20 ms, MSAA is switched off for the session. Bokeh bubbles are 14 instanced quads. GPU buffers are created once; per frame only `queue.write_buffer`.

Render-scale step: if frames stay slow after MSAA is off, the 3D scene is drawn into an offscreen scene target at 75%, then 50%, and blitted to the surface with a linear filter. egui is drawn at full resolution, so letters and UI stay sharp. Steps never go back up. Each change is logged as a `QUALITY scale=<s>` test-log line.

### 3.10 UI (`src/ui.rs`)

egui screens over the live scene: Home settings card, `UnlockPrompt` card (masked field, shake, timeout bar), and the floating letters. Fonts: Segoe UI from the Windows font folder, egui built-ins as fallback. Letters are rasterized at one quantized font size; animation transforms a cached glyph mesh. All 36 glyphs (A-Z, 0-9) are laid out up front.

### 3.11 Audio (`src/audio.rs`)

WAV clips are decoded once at startup. A soft pentatonic marimba note plus the toy's animal sound per press, through a pool of 8 reused rodio sinks; if all are busy the sound is skipped. Animal sounds are limited to one per 0.15 s. No audio device means silent no-ops. Scheduling lives in the pure, tested `VoicePool`.

### 3.12 Test log (`src/testlog.rs`)

`--test-log` appends UTF-8 lines with a ` t=<ms>` suffix, flushed immediately: `READY hwnd=...`, `STATE <mode>`, `KEY vk=<n>`, `FPS ...`, `EXIT <reason>`, plus diagnostics (`HOOK`, `WINKEY`, `FOCUS`, `OCCLUDED`, `REINSTALL`, `GUARD`, `STALL`).

> [!CAUTION]
> `KEY` lines record every key pressed while locked, including the password. Use this flag only for testing.

### 3.13 Source map (`src/`)

| File | Contents |
|---|---|
| `main.rs` | CLI parsing, panic hook (releases locks), entry point |
| `app.rs` | winit window, event loop, glue between everything |
| `modes.rs` | Pure Home / Playing / UnlockPrompt state machine |
| `unlock.rs` | Invisible-password ring buffer |
| `kiosk.rs` | Win32 keyboard hook, topmost/foreground, accessibility-hotkey guard |
| `config.rs` | Settings file and salted SHA-256 password hash |
| `theme.rs` | Girly / Boys colors, toys, and their sounds |
| `assets.rs` | Embedded `.glb` / `.wav` bytes |
| `world.rs` | Play simulation (toys, particles, letters) |
| `combo.rs` | Streak and mega-celebration logic |
| `keymap.rs` | Virtual key to char and keyboard position |
| `camera.rs` | Projection and screen-to-floor mapping |
| `spring.rs` | Damped spring for pop and squash/stretch |
| `model.rs` | glTF loading and procedural meshes |
| `render.rs` | wgpu renderer (scene, then egui) |
| `ui.rs` | egui Home, unlock box, and floating letters |
| `audio.rs` | rodio voice pool, marimba synth, animal sounds |
| `loopback.rs` | Test-only WASAPI loopback recorder (proves sound reaches the speakers) |
| `testlog.rs` | E2E test log writer |
| `selftest.rs` | Offscreen self-test |

## 4. Testing

### Unit tests

```powershell
cargo test
```

They cover the pure logic: mode state machine, password ring and hashing, config load/save, world simulation, combo, springs, camera, keymap, audio `VoicePool`, themes, model loading, kiosk helpers and CLI parsing.

### Offscreen self-test

```powershell
toybox_smash.exe --selftest <dir>
toybox_smash.exe --selftest <dir> --software-gpu
```

Renders scripted scenes with the real renderer and UI, without a window or hooks. It writes PNG captures (first config only) and `report.txt` with frame timings and world stats for 1280x720 and 1920x1080, each in Smooth and Fast. With `--software-gpu` the same self-test runs on the WARP software renderer (no GPU), for weak-machine tests.

It also writes media for a human to review: `demo_girly.png` and `demo_boys.png` (animated PNGs, 800x450, 6 s of play; open in Chrome or Edge), `strip_<theme>.png` (8 frames of a toy popping in), and `audio_<theme>.wav` (an offline mix of the sounds of that scripted play).

### Real lock test (end to end)

```powershell
powershell -ExecutionPolicy Bypass -File scripts\e2e_kiosk.ps1
```

> [!WARNING]
> This takes over the screen for about 3 minutes and sends real keystrokes and mouse clicks. Do not touch the keyboard or mouse. Run it after `cargo build --release`.

It starts the exe with `--play --test-log`, injects keys with `SendInput` and checks the log: keys are swallowed, the app keeps the foreground, escape shortcuts fail, Ctrl+Alt+Shift+Q opens the prompt, a wrong password stays, the right password unlocks, the invisible password unlocks, and FPS is reported. It never sends Win+L or Ctrl+Alt+Del. Further scenarios:

- **Sound (girly):** typing yields `SOUND` note and animal lines from the girly set, the audio device pulls samples with a non-zero peak, and WASAPI loopback hears it (WARN only if the system is muted or loopback is unavailable).
- **Muted:** with `{"muted": true}` typing produces no `SOUND` lines and the audio peak stays 0.
- **Boys sounds:** with `{"theme": "boys"}` animal sounds come from the boys set, including boys-only names.
- **Settings menu by mouse:** real clicks change theme and mute, set a new password, start playing, check old/new password behaviour, and quit.
- **Parent tool above the game:** with the test-only env var `TOYBOX_E2E_PARENT_TOOL=notepad.exe` (the script sets it), notepad forced to the front stays visible above the locked game, typing in it produces no `KEY` lines, and the lock resumes when it is killed. A negative control without the env var checks the game reclaims the foreground from notepad. The script starts and kills its own notepad.

### Test-log instrumentation

All inactive without `--test-log`.

| Line | Meaning |
|---|---|
| `SOUND` | A sound actually started |
| `AUDIO` | Samples pulled by the device and the peak, every 2 s |
| `LOOPBACK` | Real system output level via WASAPI loopback, every 500 ms |
| `UI` | Home widget screen rects, so the e2e script can click them |
| `SETTINGS` / `PASSWORD` | Written on save |

### Loop

Run, test, fix, repeat: `cargo build --release`, then `cargo test`, then `--selftest`, then the e2e script. Fix any failure and start again.

## Performance

Measured:

- Intel UHD integrated GPU at 1920x1080: about 4.5 ms per frame in Smooth (4x MSAA), 2.0 ms in Fast, 1.6 ms at half resolution.
- Software renderer with no GPU (`--software-gpu`): about 19 ms at 1280x720 Fast and 31 ms at 1920x1080 Fast. On a pure-CPU renderer, fixed per-frame work dominates, so half resolution saves only about 7%.
- Automatic quality steps: if frames average more than 20 ms, 4x MSAA is switched off first. If they are still slow, the 3D scene is drawn at 75% and then 50% resolution and upscaled; the letters and UI stay sharp. The steps never go back up within a session.

## 5. Packaging

`installer\ToyBoxSmash.iss` (Inno Setup 6) packs `target\release\toybox_smash.exe` into `ToyBoxSmash-Setup-x64.exe` with a Start Menu entry and an optional Desktop shortcut. No assets are shipped; they are embedded. The installer shows the MIT licence, and also installs `THIRD-PARTY-LICENSES.html` if it has been generated:

```powershell
cargo about generate --locked --fail about.hbs -o installer/dist/THIRD-PARTY-LICENSES.html
```

CI (`.github/workflows/ci.yml`) checks formatting, runs the tests and does a release build on Windows. Pushing a `v*` tag runs `.github/workflows/release.yml`: the tag must be `v` plus the `Cargo.toml` version, and `docs/releases/<tag>.md` must exist. It publishes the installer, the portable exe, the third-party licences and `SHA256SUMS.txt`.
