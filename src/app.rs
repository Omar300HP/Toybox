//! The windowed app: ONE borderless fullscreen winit window, one event loop,
//! no nested message loops. Glues together the mode state machine, kiosk
//! locks, world simulation, audio, egui UI and the renderer.
//!
//! Locking (entering Playing): keyboard hook swallows everything, Sticky/
//! Filter/Toggle-keys hotkeys are disabled, the window is made topmost and
//! forced to the foreground, and the cursor is confined/hidden per settings.
//!
//! With `--test-log` the app also writes instrumentation lines (SOUND, AUDIO,
//! LOOPBACK, UI, SETTINGS, PASSWORD; see [`crate::testlog`]); without it none
//! of that is collected.
//!
//! A focus guard re-asserts this every 250 ms and whenever focus is lost.
//! Unlocking (back to Home) releases all of it.

use crate::audio::Audio;
use crate::config::{Quality, Settings};
use crate::keymap::KeyPress;
use crate::kiosk::{self, KioskEvent, KioskHook};
use crate::loopback;
use crate::modes::{Mode, ModeMachine};
use crate::render::{pick_surface_format, request_device, FrameInput, Renderer};
use crate::testlog::TestLog;
use crate::theme::SceneLook;
use crate::ui::{RectLogger, Ui, UiActions, UiFrame};
use crate::world::World;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::event::{ElementState, Event, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ControlFlow, DeviceEvents, EventLoopBuilder, EventLoopWindowTarget};
use winit::keyboard::ModifiersState;
use winit::platform::scancode::PhysicalKeyExtScancode;
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowBuilder};

const FOCUS_GUARD_INTERVAL: Duration = Duration::from_millis(250);
const FPS_REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// How often the `AUDIO` test-log line is written.
const AUDIO_REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// The watchdog reports a stall when the main loop is silent this long.
const STALL_MS: u64 = 500;
/// How long one focus-guard pass may block the main thread trying to get the
/// foreground back (the guard runs again every [`FOCUS_GUARD_INTERVAL`], so
/// a long blocking retry loop here only froze the event loop).
const RECLAIM_TIMEOUT: Duration = Duration::from_millis(50);

/// Startup options from the command line.
pub struct AppOptions {
    /// Start directly in Playing (locked).
    pub start_playing: bool,
    /// Settings file.
    pub config_path: PathBuf,
    /// Optional E2E test log.
    pub test_log: Option<PathBuf>,
    /// Failsafe: exit after this many seconds.
    pub auto_exit: Option<f64>,
    /// Force wgpu's software fallback adapter (WARP).
    pub software_gpu: bool,
}

/// Events delivered to the event loop from other threads.
#[derive(Debug, Clone, Copy)]
pub enum AppEvent {
    /// A key from the low-level keyboard hook (only while locked).
    Kiosk(KioskEvent),
}

/// Frame-time statistics for the `FPS` test-log line.
struct FpsStats {
    frames: u32,
    total: f32,
    worst: f32,
    since: Instant,
}

impl FpsStats {
    fn new() -> Self {
        Self {
            frames: 0,
            total: 0.0,
            worst: 0.0,
            since: Instant::now(),
        }
    }

    /// Records a frame; returns a report line every 2 s.
    fn record(&mut self, dt: f32) -> Option<String> {
        self.frames += 1;
        self.total += dt;
        self.worst = self.worst.max(dt);
        if self.since.elapsed() < FPS_REPORT_INTERVAL || self.total <= 0.0 {
            return None;
        }
        let line = format!(
            "FPS avg={:.1} min={:.1} worst_ms={:.1} frames={}",
            self.frames as f32 / self.total,
            1.0 / self.worst.max(1e-6),
            self.worst * 1000.0,
            self.frames
        );
        *self = Self::new();
        Some(line)
    }
}

struct App {
    window: Arc<Window>,
    hwnd: isize,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
    egui_state: egui_winit::State,
    /// egui texture uploads/frees not yet handed to the renderer (kept when
    /// a frame is skipped because the surface was lost or timed out).
    pending_textures: egui::TexturesDelta,
    ui: Ui,
    settings: Settings,
    config_path: PathBuf,
    modes: ModeMachine,
    prev_mode: Mode,
    mode_changed_at: Instant,
    world: World,
    look: SceneLook,
    audio: Audio,
    kiosk: KioskHook,
    log: Arc<TestLog>,
    heartbeat: Arc<AtomicU64>,
    started: Instant,
    last_frame: Instant,
    last_focus_check: Instant,
    auto_exit: Option<Duration>,
    minimized: bool,
    occluded: bool,
    fps: FpsStats,
    cursor: Option<(f32, f32)>,
    modifiers: ModifiersState,
    exited: bool,
    quality_logged: bool,
    logged_scale: f32,
    /// Test log: when the last `AUDIO` line was written.
    last_audio_report: Instant,
    /// Test log: decides when the Home widget rects are logged.
    rect_logger: RectLogger,
    /// Startup: the foreground grab of `lock()` is deferred until the first
    /// frame has been presented (keys are already swallowed by then).
    pending_foreground: bool,
    /// Startup: ms spent in the key/cursor part of `lock()`.
    startup_lock_ms: u128,
    startup_logged: bool,
}

fn window_hwnd(window: &Window) -> Result<isize, String> {
    match window.window_handle().map_err(|e| e.to_string())?.as_raw() {
        RawWindowHandle::Win32(h) => Ok(h.hwnd.get()),
        _ => Err("not a Win32 window".into()),
    }
}

/// Runs the windowed app until the parent quits (or `--auto-exit`).
pub fn run(opts: AppOptions) -> Result<(), String> {
    let settings = Settings::load(&opts.config_path);
    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event()
        .build()
        .map_err(|e| e.to_string())?;
    // IMPORTANT: no raw-input registration. With winit's default
    // (`DeviceEvents::WhenFocused`, raw keyboard input registered for our
    // window) Windows does not call our WH_KEYBOARD_LL hook while our window
    // is in the foreground, which silently disables the whole keyboard lock.
    // We only use window events, so raw device events are not needed.
    event_loop.listen_device_events(DeviceEvents::Never);
    let window = Arc::new(
        WindowBuilder::new()
            .with_title("ToyBox Smash")
            .with_visible(false)
            .with_decorations(false)
            .build(&event_loop)
            .map_err(|e| format!("Could not create the window: {e}"))?,
    );
    // Going fullscreen after creation (instead of `with_fullscreen`) keeps
    // winit from injecting a fake Alt press to grab the foreground.
    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
    let hwnd = window_hwnd(&window)?;
    kiosk::block_menu_mode(hwnd);

    // Graphics.
    let instance = wgpu::Instance::default();
    let surface = instance
        .create_surface(window.clone())
        .map_err(|e| format!("Could not create the drawing surface: {e}"))?;
    let (adapter, device, queue) = request_device(&instance, Some(&surface), opts.software_gpu)?;
    let caps = surface.get_capabilities(&adapter);
    let format = pick_surface_format(&caps.formats)
        .ok_or("The graphics adapter cannot draw to this window.")?;
    let size = window.inner_size();
    let surface_config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        width: size.width.max(1),
        height: size.height.max(1),
        present_mode: wgpu::PresentMode::Fifo,
        alpha_mode: caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto),
        view_formats: vec![],
        desired_maximum_frame_latency: 2,
    };
    surface.configure(&device, &surface_config);
    let max_texture_side = device.limits().max_texture_dimension_2d as usize;
    let renderer = Renderer::new(
        &adapter,
        device,
        queue,
        format,
        surface_config.width,
        surface_config.height,
        settings.quality,
    )?;

    // Keyboard hook: posts keys into the event loop.
    let proxy = Mutex::new(event_loop.create_proxy());
    let kiosk = KioskHook::install(move |ev| {
        if let Ok(p) = proxy.lock() {
            let _ = p.send_event(AppEvent::Kiosk(ev));
        }
    })?;

    let log = Arc::new(TestLog::open(opts.test_log.as_deref()));
    let heartbeat = Arc::new(AtomicU64::new(0));
    if log.enabled() {
        kiosk::set_trace(true);
        spawn_watchdog(log.clone(), heartbeat.clone());
    }

    let ui = Ui::new();
    let egui_state = egui_winit::State::new(
        ui.context().clone(),
        egui::ViewportId::ROOT,
        &window,
        Some(window.scale_factor() as f32),
        Some(max_texture_side),
    );
    let mut world = World::new(settings.theme, rand::random());
    world.set_half_width(renderer.camera().ground_half_width());
    let start_mode = if opts.start_playing {
        Mode::Playing
    } else {
        Mode::Home
    };
    world.set_demo(start_mode == Mode::Home);

    let now = Instant::now();
    let mut app = App {
        hwnd,
        surface,
        surface_config,
        renderer,
        egui_state,
        pending_textures: egui::TexturesDelta::default(),
        ui,
        config_path: opts.config_path,
        modes: ModeMachine::new(start_mode),
        prev_mode: start_mode,
        mode_changed_at: now,
        world,
        look: settings.theme.theme().look,
        audio: Audio::new(settings.volume, settings.muted),
        settings,
        kiosk,
        log,
        heartbeat,
        started: now,
        last_frame: now,
        last_focus_check: now,
        auto_exit: opts.auto_exit.map(Duration::from_secs_f64),
        minimized: false,
        occluded: false,
        fps: FpsStats::new(),
        cursor: None,
        modifiers: ModifiersState::empty(),
        exited: false,
        quality_logged: false,
        logged_scale: 1.0,
        last_audio_report: now,
        rect_logger: RectLogger::default(),
        pending_foreground: false,
        startup_lock_ms: 0,
        startup_logged: false,
        window,
    };

    app.window.set_visible(true);
    // READY fields first (scripts match `^READY`), adapter info appended.
    app.log.line(&format!(
        "READY hwnd=0x{:x} {}",
        app.hwnd,
        app.renderer.adapter_name()
    ));
    app.log.line(&format!("STATE {}", start_mode.name()));
    if start_mode.is_locked() {
        // Swallow keys immediately; grab the foreground after the first frame.
        let t = Instant::now();
        app.lock_input();
        app.startup_lock_ms = t.elapsed().as_millis();
        app.pending_foreground = true;
    }
    if app.log.enabled() {
        app.audio.enable_event_log();
        app.ui.track_layout(true);
        loopback::start(app.log.clone());
    }
    if app.log.enabled() {
        // Proves the hook is live while our window is foreground.
        let log = app.log.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let ok = kiosk::hook_self_check(Duration::from_millis(500));
            log.line(&format!("HOOKCHECK ok={}", ok as u8));
        });
    }

    event_loop
        .run(move |event, elwt| app.handle(event, elwt))
        .map_err(|e| e.to_string())
}

/// Diagnostics (only with `--test-log`): logs `STALL main ms=<n>` when the
/// main loop has not handled any event for more than [`STALL_MS`].
fn spawn_watchdog(log: Arc<TestLog>, heartbeat: Arc<AtomicU64>) {
    let _ = std::thread::Builder::new()
        .name("main-loop-watchdog".into())
        .spawn(move || {
            let mut reported = false;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                let silent = log
                    .elapsed_ms()
                    .saturating_sub(heartbeat.load(Ordering::Relaxed));
                if silent > STALL_MS && !reported {
                    reported = true;
                    log.line(&format!("STALL main ms={silent}"));
                } else if silent <= STALL_MS && reported {
                    reported = false;
                    log.line("STALL main ended");
                }
            }
        });
}

impl App {
    fn handle(&mut self, event: Event<AppEvent>, elwt: &EventLoopWindowTarget<AppEvent>) {
        self.heartbeat
            .store(self.log.elapsed_ms(), Ordering::Relaxed);
        match event {
            Event::UserEvent(AppEvent::Kiosk(KioskEvent::Trace {
                vk,
                down,
                injected,
                own,
                swallowed,
                slot,
            })) => {
                self.log.line(&format!(
                    "HOOK vk={vk} down={} inj={} own={} sw={} slot={}",
                    down as u8, injected as u8, own as u8, swallowed as u8, slot as u8
                ));
            }
            Event::UserEvent(AppEvent::Kiosk(KioskEvent::KeyDown {
                vk,
                ch,
                ctrl,
                alt,
                shift,
                win,
            })) => {
                self.on_locked_key(KeyPress {
                    vk,
                    ch,
                    ctrl,
                    alt,
                    shift,
                    win,
                });
            }
            Event::WindowEvent { event, .. } => self.on_window_event(event, elwt),
            Event::AboutToWait => self.about_to_wait(elwt),
            Event::LoopExiting => {
                self.release_locks();
                if !self.exited {
                    self.exited = true;
                    self.log.line("EXIT close");
                }
            }
            _ => {}
        }
    }

    fn mode(&self) -> Mode {
        self.modes.mode()
    }

    fn exit(&mut self, reason: &str, elwt: &EventLoopWindowTarget<AppEvent>) {
        if self.exited {
            return;
        }
        self.exited = true;
        self.release_locks();
        self.log.line(&format!("EXIT {reason}"));
        elwt.exit();
    }

    // ------------------------------------------------------------ locking

    fn lock(&mut self) {
        self.lock_input();
        kiosk::force_foreground(self.hwnd);
    }

    /// The part of locking that must happen immediately: swallow keys, block
    /// accessibility hotkeys, confine the cursor.
    fn lock_input(&mut self) {
        self.kiosk.set_locked(true);
        kiosk::disable_accessibility_hotkeys();
        self.apply_cursor_lock();
    }

    fn apply_cursor_lock(&self) {
        let grab = if self.settings.confine_cursor {
            CursorGrabMode::Confined
        } else {
            CursorGrabMode::None
        };
        let _ = self.window.set_cursor_grab(grab);
        self.window.set_cursor_visible(!self.settings.hide_cursor);
    }

    fn release_locks(&mut self) {
        self.kiosk.set_locked(false);
        kiosk::restore_accessibility_hotkeys();
        let _ = self.window.set_cursor_grab(CursorGrabMode::None);
        self.window.set_cursor_visible(true);
        kiosk::set_topmost(self.hwnd, false);
    }

    fn focus_guard(&mut self) {
        if self.minimized {
            self.window.set_minimized(false);
        }
        // Last parent tool logged (log only when it changes, not every pass).
        static LOGGED_TOOL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        if !kiosk::is_foreground(self.hwnd) {
            // Closes a Start/Search/taskbar surface first if one is in front;
            // leaves a parent tool (Task Manager / Task Slinger) alone.
            let (exe, class, ok) = kiosk::reclaim_foreground(self.hwnd, RECLAIM_TIMEOUT);
            if let Ok(mut last) = LOGGED_TOOL.lock() {
                if kiosk::parent_tool_active() {
                    if *last != exe {
                        self.log.line(&format!("GUARD parent_tool={exe}"));
                        *last = exe;
                    }
                } else {
                    last.clear();
                    self.log
                        .line(&format!("GUARD fg={exe} class={class} ok={}", ok as u8));
                }
            }
        } else if let Ok(mut last) = LOGGED_TOOL.lock() {
            last.clear();
        }
        if kiosk::parent_tool_active() {
            // Let the mouse reach the parent tool (maybe on another monitor).
            kiosk::release_cursor_clip();
            return;
        }
        self.apply_cursor_lock();
    }

    fn change_mode(&mut self, from: Mode, to: Mode) {
        self.prev_mode = from;
        self.mode_changed_at = Instant::now();
        self.log.line(&format!("STATE {}", to.name()));
        match (from.is_locked(), to.is_locked()) {
            (false, true) => self.lock(),
            (true, false) => self.release_locks(),
            _ => {}
        }
        if from == Mode::Home && to == Mode::Playing {
            self.world.clear();
            self.world.set_demo(false);
        }
        if to == Mode::Home {
            self.world.set_demo(true);
        }
        if to == Mode::Playing {
            self.fps = FpsStats::new();
        }
    }

    // ------------------------------------------------------------ input

    fn on_locked_key(&mut self, key: KeyPress) {
        let from = self.mode();
        if !from.is_locked() {
            return;
        }
        self.log.line(&format!("KEY vk={}", key.vk));
        let settings = &self.settings;
        let outcome = self
            .modes
            .on_key(key, &|candidate| settings.verify_password(candidate));
        if outcome.smash && from == Mode::Playing {
            let fx = self.world.press_key(key, self.settings.show_letters);
            self.audio.play_press(&fx);
            self.log_sounds();
        }
        if let Some(to) = outcome.changed_to {
            self.change_mode(from, to);
        }
    }

    fn on_window_event(&mut self, event: WindowEvent, elwt: &EventLoopWindowTarget<AppEvent>) {
        if self.mode() == Mode::Home {
            let _ = self.egui_state.on_window_event(&self.window, &event);
        }
        match event {
            WindowEvent::CloseRequested => {
                if !self.mode().is_locked() {
                    self.exit("close", elwt);
                }
            }
            WindowEvent::Resized(size) => {
                self.minimized = size.width == 0 || size.height == 0;
                if !self.minimized {
                    self.surface_config.width = size.width;
                    self.surface_config.height = size.height;
                    self.surface
                        .configure(self.renderer.device(), &self.surface_config);
                    self.renderer.resize(size.width, size.height);
                    self.world
                        .set_half_width(self.renderer.camera().ground_half_width());
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.log.line(&format!("OCCLUDED {}", occluded as u8));
                self.occluded = occluded;
            }
            WindowEvent::Focused(focused) => {
                self.log.line(&format!("FOCUS {}", focused as u8));
                if !focused && self.mode().is_locked() {
                    self.focus_guard();
                }
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if self.log.enabled() {
                    let vk = event
                        .physical_key
                        .to_scancode()
                        .map(kiosk::scancode_to_vk)
                        .unwrap_or(0);
                    self.log.line(&format!(
                        "WINKEY vk={vk} pressed={} synthetic={} repeat={}",
                        (event.state == ElementState::Pressed) as u8,
                        is_synthetic as u8,
                        event.repeat as u8
                    ));
                }
                // While locked the hook swallows every real key. A real key
                // press that reaches the window means Windows dropped the
                // hook: reinstall it and still count the key. Synthetic
                // events (winit's key replay on focus change) and our own
                // hook self-check key are not real presses.
                let vk = event
                    .physical_key
                    .to_scancode()
                    .map(kiosk::scancode_to_vk)
                    .unwrap_or(0);
                if self.mode().is_locked()
                    && event.state == ElementState::Pressed
                    && !event.repeat
                    && !is_synthetic
                    && vk != kiosk::SELF_CHECK_VK
                {
                    self.log.line("REINSTALL");
                    self.kiosk.reinstall();
                    let key = KeyPress {
                        vk,
                        ch: crate::keymap::vk_to_char(vk),
                        ctrl: self.modifiers.control_key(),
                        alt: self.modifiers.alt_key(),
                        shift: self.modifiers.shift_key(),
                        win: self.modifiers.super_key(),
                    };
                    self.on_locked_key(key);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let size = self.window.inner_size();
                let pos = (
                    position.x as f32 / size.width.max(1) as f32,
                    position.y as f32 / size.height.max(1) as f32,
                );
                self.cursor = Some(pos);
                if self.mode() == Mode::Playing {
                    let p = self.renderer.camera().screen_to_world(pos.0, pos.1);
                    self.world.sparkle_trail(p);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } => {
                if let (Mode::Playing, Some((x, y))) = (self.mode(), self.cursor) {
                    let at = self.renderer.camera().screen_to_ground(x, y);
                    let fx = self.world.press_at(at);
                    self.audio.play_press(&fx);
                    self.log_sounds();
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let moved = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y != 0.0,
                    MouseScrollDelta::PixelDelta(p) => p.y != 0.0,
                };
                if let (Mode::Playing, Some((x, y)), true) = (self.mode(), self.cursor, moved) {
                    let p = self.renderer.camera().screen_to_world(x, y);
                    self.world.sparkle_burst(p);
                }
            }
            WindowEvent::RedrawRequested => self.frame(elwt),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, elwt: &EventLoopWindowTarget<AppEvent>) {
        if self.log.enabled() && self.last_audio_report.elapsed() >= AUDIO_REPORT_INTERVAL {
            self.last_audio_report = Instant::now();
            self.log.line(&self.audio.stats_line());
        }
        if let Some(limit) = self.auto_exit {
            if self.started.elapsed() >= limit {
                self.exit("auto", elwt);
                return;
            }
        }
        if self.mode().is_locked()
            && (!self.pending_foreground || self.started.elapsed() >= Duration::from_secs(1))
            && self.last_focus_check.elapsed() >= FOCUS_GUARD_INTERVAL
        {
            self.last_focus_check = Instant::now();
            self.focus_guard();
        }
        if self.minimized || self.occluded {
            // Nothing visible: sleep, but wake up for the focus guard and
            // the auto-exit failsafe.
            elwt.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + FOCUS_GUARD_INTERVAL,
            ));
        } else {
            elwt.set_control_flow(ControlFlow::Poll);
            self.window.request_redraw();
        }
    }

    // ------------------------------------------------------------ frame

    fn frame(&mut self, elwt: &EventLoopWindowTarget<AppEvent>) {
        if self.minimized || self.exited {
            return;
        }
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32();
        self.last_frame = now;

        if self.mode() == Mode::Playing {
            if let Some(line) = self.fps.record(dt) {
                self.log.line(&line);
            }
        }
        let from = self.mode();
        if let Some(to) = self.modes.tick(dt) {
            self.change_mode(from, to);
        }
        self.world.update(dt);
        let target_look = self.settings.theme.theme().look;
        self.look
            .approach(&target_look, 1.0 - (-dt.min(0.1) * 7.0).exp());

        // UI.
        let raw = self.egui_state.take_egui_input(&self.window);
        let ui_frame = UiFrame {
            mode: self.mode(),
            prev_mode: self.prev_mode,
            since_change: self.mode_changed_at.elapsed().as_secs_f32(),
            settings: &mut self.settings,
            prompt: &self.modes.prompt,
            world: &self.world,
            degraded: self.renderer.render_scale() < 1.0,
        };
        let (mut output, actions) = self.ui.run(raw, ui_frame);
        if self.log.enabled() {
            self.log_ui_rects();
        }
        let platform_output = std::mem::take(&mut output.platform_output);
        if self.mode() == Mode::Home {
            self.egui_state
                .handle_platform_output(&self.window, platform_output);
        }
        let primitives = self.ui.tessellate(&mut output);
        self.pending_textures
            .append(std::mem::take(&mut output.textures_delta));

        // Draw. A skipped frame still applies the UI actions; its texture
        // changes stay pending for the next frame that is drawn.
        let surface_texture = match self.surface.get_current_texture() {
            Ok(t) => t,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface
                    .configure(self.renderer.device(), &self.surface_config);
                self.apply_actions(actions, elwt);
                return;
            }
            Err(wgpu::SurfaceError::Timeout) => {
                self.apply_actions(actions, elwt);
                return;
            }
            Err(wgpu::SurfaceError::OutOfMemory) => {
                self.exit("gpu-out-of-memory", elwt);
                return;
            }
        };
        let textures = std::mem::take(&mut self.pending_textures);
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.renderer.render(
            &view,
            &FrameInput {
                world: &self.world,
                look: &self.look,
                time: self.started.elapsed().as_secs_f32(),
                egui_primitives: &primitives,
                egui_textures: &textures,
                pixels_per_point: output.pixels_per_point,
            },
        );
        surface_texture.present();
        if !self.startup_logged {
            self.startup_logged = true;
            let first_frame_ms = self.log.elapsed_ms();
            let mut grab_ms = 0;
            if self.pending_foreground {
                self.pending_foreground = false;
                let t = Instant::now();
                if self.mode().is_locked() {
                    kiosk::force_foreground(self.hwnd);
                }
                grab_ms = t.elapsed().as_millis();
                self.last_focus_check = Instant::now();
            }
            self.log.line(&format!(
                "STARTUP first_frame_ms={first_frame_ms} lock_ms={} grab_ms={grab_ms}",
                self.startup_lock_ms
            ));
        }
        if !self.quality_logged && self.renderer.auto_downgraded() {
            self.quality_logged = true;
            self.log.line("QUALITY auto-fast");
        }
        let scale = self.renderer.render_scale();
        if (scale - self.logged_scale).abs() > 1e-3 {
            self.logged_scale = scale;
            self.log.line(&format!("QUALITY scale={scale}"));
        }

        self.apply_actions(actions, elwt);
    }

    // ------------------------------------------------------------ test log

    /// Logs the sounds that started since the last call.
    fn log_sounds(&mut self) {
        if !self.log.enabled() {
            return;
        }
        for ev in self.audio.drain_events() {
            self.log.line(&ev.log_line());
        }
    }

    /// Logs the settings that were just saved.
    fn log_settings(&self) {
        if !self.log.enabled() {
            return;
        }
        let s = &self.settings;
        self.log.line(&format!(
            "SETTINGS theme={} muted={} volume={:.2} letters={} hide_cursor={} confine={} quality={}",
            s.theme.key(),
            s.muted as u8,
            s.volume,
            s.show_letters as u8,
            s.hide_cursor as u8,
            s.confine_cursor as u8,
            match s.quality {
                Quality::Smooth => "smooth",
                Quality::Fast => "fast",
            }
        ));
    }

    /// Logs the Home widget rects (physical screen pixels) when the settled
    /// layout is new or changed.
    fn log_ui_rects(&mut self) {
        let current = if self.mode() == Mode::Home {
            let origin = self
                .window
                .inner_position()
                .map(|p| (p.x, p.y))
                .unwrap_or((0, 0));
            let size = self.window.inner_size();
            let ppp = self.ui.context().pixels_per_point();
            self.ui
                .home_layout()
                .screen_rects(ppp, origin, (size.width as f32, size.height as f32))
        } else {
            None
        };
        if let Some(set) = self.rect_logger.update(current) {
            for r in &set {
                self.log.line(&r.log_line());
            }
        }
    }

    fn apply_actions(&mut self, actions: UiActions, elwt: &EventLoopWindowTarget<AppEvent>) {
        if actions.settings_changed {
            self.audio
                .set_volume(self.settings.volume, self.settings.muted);
            self.renderer.set_quality(self.settings.quality);
            self.world.set_theme(self.settings.theme);
        }
        if self.log.enabled() {
            match actions.password {
                Some(Ok(())) => self.log.line("PASSWORD changed"),
                Some(Err(reason)) => self.log.line(&format!("PASSWORD rejected reason={reason}")),
                None => {}
            }
        }
        if actions.save {
            let _ = self.settings.save(&self.config_path);
            self.log_settings();
        }
        if actions.play_sample {
            self.audio.play_sample();
            self.log_sounds();
        }
        if actions.start {
            let from = self.mode();
            if let Some(to) = self.modes.start_playing() {
                self.change_mode(from, to);
            }
        }
        if actions.quit && self.mode() == Mode::Home {
            self.exit("quit", elwt);
        }
    }
}
