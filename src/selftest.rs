//! `--selftest <dir>`: renders scripted scenes offscreen (no window, no
//! hooks) with the real renderer and UI, saves PNG snapshots, and writes a
//! `report.txt` with per-frame timings (simulation + UI + encode/submit +
//! waiting for the GPU) and world statistics.
//!
//! The scripted scene runs once per perf config (1280x720 and 1920x1080, each
//! for Smooth and Fast). PNG captures are only taken in the first config
//! (1280x720 Smooth); frames that do a PNG readback are not timed.
//!
//! Media for human review (per theme), also written into `dir`:
//! * `audio_<theme>.wav`: offline mix (16-bit, 44.1 kHz, mono) of every sound
//!   the scripted session of the first config starts, made with the game's
//!   own clips, notes, gains, rate limit and voice-pool logic
//! * `demo_<theme>.png`: ~6 s animated PNG (960x540, 20 fps) of key presses,
//!   letters, a mega celebration and mouse sparkles
//! * `strip_<theme>.png`: contact sheet of 8 frames, 50 ms apart, right after
//!   one key press (left to right, top to bottom) showing the pop-in
//!
//! After the perf configs, two diagnostic runs (1080p Fast at scale 1.0 and
//! 0.5) drain the GPU after every pass and report the average time of CPU
//! sim, egui run + tessellate, upload prep, scene pass, blit and egui pass,
//! for the Home and Playing phases separately. The only GPU->CPU readbacks
//! happen on PNG capture frames, which are never timed.
//!
//! `report.txt` gets an `audio_<theme>: sounds=.. animals=.. peak=.. rms=..
//! duration_s=..` line for each theme.

use crate::camera::Camera;
use crate::config::{Quality, Settings};
use crate::keymap::{KeyPress, VK_Q};
use crate::modes::{Mode, ModeMachine};
use crate::render::{request_device, FrameInput, Offscreen, PassTimes, Renderer, OFFSCREEN_FORMAT};
use crate::theme::{SceneLook, ThemeId};
use crate::ui::{Ui, UiFrame};
use crate::world::{PressFx, World};
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

/// Size of the PNG captures.
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
/// Perf configurations: (width, height, quality, 3D render scale). The first
/// one also produces the PNG captures.
const CONFIGS: [(u32, u32, Quality, f32); 5] = [
    (1280, 720, Quality::Smooth, 1.0),
    (1280, 720, Quality::Fast, 1.0),
    (1920, 1080, Quality::Smooth, 1.0),
    (1920, 1080, Quality::Fast, 1.0),
    (1920, 1080, Quality::Fast, 0.5),
];
/// Diagnostic configs: the same scripted scene with the GPU drained after
/// every pass, so the per-pass breakdown is exact. Not part of the frame_ms
/// results (the extra waits make those slower).
const DIAG_CONFIGS: [(u32, u32, Quality, f32); 2] = [
    (1920, 1080, Quality::Fast, 1.0),
    (1920, 1080, Quality::Fast, 0.5),
];
/// The scripted scene is on the Home screen before this frame, playing after.
const PLAY_START_FRAME: u32 = 100;
const DT: f32 = 1.0 / 60.0;
const FRAMES_PER_THEME: u32 = 420;

/// Demo animation: size, frame rate and length (~6 s).
const DEMO_W: u32 = 800;
const DEMO_H: u32 = 450;
const DEMO_FPS: u16 = 20;
const DEMO_FRAMES: u32 = 120;
/// Strip: frame size, count, spacing between frames and gap in the sheet.
const STRIP_W: u32 = 640;
const STRIP_H: u32 = 360;
const STRIP_FRAMES: u32 = 8;
const STRIP_STEP_S: f32 = 0.05;
const STRIP_GAP: u32 = 6;
/// An audio mix quieter than this (peak) is a failure.
const MIN_AUDIO_PEAK: f32 = 0.02;

/// Keys across all keyboard rows (letters, digits, space, enter, numpad).
const KEYS: &[u32] = &[
    0x51, 0x57, 0x45, 0x52, 0x54, 0x59, 0x55, 0x49, 0x4F, 0x50, // Q..P
    0x41, 0x53, 0x44, 0x46, 0x47, 0x48, 0x4A, 0x4B, 0x4C, // A..L
    0x5A, 0x58, 0x43, 0x56, 0x42, 0x4E, 0x4D, // Z..M
    0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30, // 1..0
    0x20, 0x0D, 0x65, 0x1B, 0x70,
];

#[derive(Default)]
struct Timing {
    sim: Duration,
    ui: Duration,
    render: Duration,
    gpu_wait: Duration,
    /// Frame index within the theme's script.
    frame: u32,
    /// Per-pass times (diagnostic runs only).
    passes: PassTimes,
}

impl Timing {
    fn total(&self) -> Duration {
        self.sim + self.ui + self.render + self.gpu_wait
    }
}

/// Timings of one perf config.
struct ConfigResult {
    width: u32,
    height: u32,
    quality: Quality,
    scale: f32,
    samples: u32,
    timings: Vec<Timing>,
    /// This is a diagnostic (per-pass) run, reported separately.
    diag: bool,
}

/// Runs the self-test and writes results into `dir`.
pub fn run(dir: &Path, software_gpu: bool) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let instance = wgpu::Instance::default();
    let (adapter, device, queue) = request_device(&instance, None, software_gpu)?;
    let mut renderer = Renderer::new(
        &adapter,
        device,
        queue,
        OFFSCREEN_FORMAT,
        WIDTH,
        HEIGHT,
        Quality::Smooth,
    )?;
    // Measure what is asked for: no automatic MSAA downgrade.
    renderer.set_auto_downgrade(false);
    let mut captures: Vec<String> = Vec::new();
    let mut maxima = (0, 0, 0);
    let mut results: Vec<ConfigResult> = Vec::new();
    let mut presses: Vec<(ThemeId, f64, PressFx)> = Vec::new();

    for (i, &(width, height, quality, scale)) in CONFIGS.iter().enumerate() {
        renderer.resize(width, height);
        renderer.set_quality(quality);
        renderer.set_render_scale(scale);
        let timings = run_config(
            &mut renderer,
            width,
            height,
            (i == 0).then_some(dir),
            &mut captures,
            &mut maxima,
            &mut presses,
        )?;
        results.push(ConfigResult {
            width,
            height,
            quality,
            scale,
            samples: renderer.samples(),
            timings,
            diag: false,
        });
    }
    for &(width, height, quality, scale) in DIAG_CONFIGS.iter() {
        renderer.resize(width, height);
        renderer.set_quality(quality);
        renderer.set_render_scale(scale);
        renderer.set_diag(true);
        let timings = run_config(
            &mut renderer,
            width,
            height,
            None,
            &mut captures,
            &mut maxima,
            &mut presses,
        )?;
        renderer.set_diag(false);
        results.push(ConfigResult {
            width,
            height,
            quality,
            scale,
            samples: renderer.samples(),
            timings,
            diag: true,
        });
    }

    // Media for human review.
    let mut media: Vec<String> = Vec::new();
    renderer.set_render_scale(1.0);
    renderer.set_quality(Quality::Smooth);
    for theme in ThemeId::ALL {
        let session: Vec<(f64, PressFx)> = presses
            .iter()
            .filter(|p| p.0 == theme)
            .map(|p| (p.1, p.2))
            .collect();
        media.push(write_audio(dir, theme, &session)?);
        captures.push(format!("audio_{}.wav", theme.key()));
        media.push(write_demo(&mut renderer, dir, theme)?);
        captures.push(format!("demo_{}.png", theme.key()));
        media.push(write_strip(&mut renderer, dir, theme)?);
        captures.push(format!("strip_{}.png", theme.key()));
    }

    // The reduced-resolution path, as a human would see it.
    media.push(write_scaled(&mut renderer, dir)?);
    captures.push("boys_play_scaled.png".to_string());
    renderer.set_render_scale(1.0);

    // Quality toggle must work too (Fast = no MSAA).
    renderer.resize(WIDTH, HEIGHT);
    renderer.set_quality(Quality::Fast);
    let fast_samples = renderer.samples();
    renderer.set_quality(Quality::Smooth);

    let report = build_report(&renderer, &results, &captures, maxima, fast_samples, &media);
    std::fs::write(dir.join("report.txt"), report).map_err(|e| e.to_string())?;
    Ok(())
}

/// Plays the scripted scene for both themes at `width` x `height` with the
/// renderer's current quality. Saves PNG captures into `capture_dir` when
/// given (those frames are left out of the returned timings).
fn run_config(
    renderer: &mut Renderer,
    width: u32,
    height: u32,
    capture_dir: Option<&Path>,
    captures: &mut Vec<String>,
    maxima: &mut (usize, usize, usize),
    presses: &mut Vec<(ThemeId, f64, PressFx)>,
) -> Result<Vec<Timing>, String> {
    let target = Offscreen::new(renderer.device(), width, height);
    let camera = Camera::new(width, height);
    let mut ui = Ui::new();
    let mut timings: Vec<Timing> = Vec::new();
    let mut sim_time = 0.0f64;

    for theme in ThemeId::ALL {
        let mut settings = Settings {
            theme,
            ..Settings::default()
        };
        let mut world = World::new(theme, 42);
        world.set_half_width(camera.ground_half_width());
        world.set_demo(true);
        let mut modes = ModeMachine::new(Mode::Home);
        let mut prev_mode = Mode::Home;
        let mut changed_at = 0.0f32;
        let mut look = theme.theme().look;
        let mut key_idx = 0usize;
        let mut mouse = (0.2f32, 0.6f32);

        for frame in 0..FRAMES_PER_THEME {
            let t_frame = frame as f32 * DT;
            let start = Instant::now();

            // ---- scripted input
            let set_mode = |modes: &ModeMachine, from: Mode, prev: &mut Mode, at: &mut f32| {
                if modes.mode() != from {
                    *prev = from;
                    *at = t_frame;
                }
            };
            let before = modes.mode();
            // The first config's presses feed the offline audio mix.
            let mut record = |fx: &PressFx| {
                if capture_dir.is_some() {
                    presses.push((theme, frame as f64 / 60.0, *fx));
                }
            };
            match frame {
                100 => {
                    modes.start_playing();
                    world.clear();
                    world.set_demo(false);
                }
                // Steady typing across the keyboard rows (11 presses, then a
                // pause so the next streak starts fresh).
                110..=160 if frame % 5 == 0 => {
                    let key = KeyPress::plain(KEYS[key_idx % KEYS.len()]);
                    key_idx += 7;
                    if modes.on_key(key, &|s| settings.verify_password(s)).smash {
                        let fx = world.press_key(key, settings.show_letters);
                        record(&fx);
                    }
                }
                // A fast 12-press streak -> mega celebration.
                250..=261 => {
                    let key = KeyPress::plain(KEYS[key_idx % KEYS.len()]);
                    key_idx += 3;
                    if modes.on_key(key, &|s| settings.verify_password(s)).smash {
                        let fx = world.press_key(key, settings.show_letters);
                        record(&fx);
                        if frame == 261 && !fx.combo.mega {
                            return Err(
                                "12-press streak did not trigger the mega celebration".into()
                            );
                        }
                    }
                }
                // Mouse: sparkle trail and a few clicks.
                290..=339 => {
                    mouse.0 += 0.012;
                    mouse.1 = 0.55 + 0.15 * (t_frame * 4.0).sin();
                    world.sparkle_trail(camera.screen_to_world(mouse.0, mouse.1));
                    if frame % 12 == 0 {
                        let fx = world.press_at(camera.screen_to_ground(mouse.0, mouse.1));
                        record(&fx);
                    }
                    if frame == 330 {
                        world.sparkle_burst(camera.screen_to_world(mouse.0, mouse.1));
                    }
                }
                // Parent shortcut opens the prompt; type a few characters.
                370 => {
                    let combo = KeyPress {
                        vk: VK_Q,
                        ch: Some('q'),
                        ctrl: true,
                        alt: true,
                        shift: true,
                        win: false,
                    };
                    modes.on_key(combo, &|s| settings.verify_password(s));
                }
                372 | 374 | 376 => {
                    modes.on_key(KeyPress::plain(0x41 + frame - 372), &|s| {
                        settings.verify_password(s)
                    });
                }
                _ => {}
            }
            set_mode(&modes, before, &mut prev_mode, &mut changed_at);
            let before = modes.mode();
            modes.tick(DT);
            set_mode(&modes, before, &mut prev_mode, &mut changed_at);
            world.update(DT);
            look.approach(&theme.theme().look, 1.0 - (-DT * 7.0).exp());
            let t_sim = start.elapsed();

            // ---- UI
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width as f32, height as f32),
                )),
                time: Some(sim_time),
                predicted_dt: DT,
                ..Default::default()
            };
            // Scroll the settings card to the top, later down to capture its
            // lower half.
            let scroll = match frame {
                0..=4 => 600.0,
                55..=59 => -300.0,
                _ => 0.0,
            };
            if scroll != 0.0 {
                raw.events.push(egui::Event::PointerMoved(egui::pos2(
                    width as f32 / 2.0,
                    height as f32 / 2.0,
                )));
                raw.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, scroll),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let ui_frame = UiFrame {
                mode: modes.mode(),
                prev_mode,
                since_change: t_frame - changed_at,
                settings: &mut settings,
                prompt: &modes.prompt,
                world: &world,
                degraded: renderer.render_scale() < 1.0,
            };
            let (mut output, _) = ui.run(raw, ui_frame);
            let primitives = ui.tessellate(&mut output);
            let t_ui = start.elapsed();

            // ---- render
            renderer.render(
                &target.view,
                &FrameInput {
                    world: &world,
                    look: &look,
                    time: sim_time as f32,
                    egui_primitives: &primitives,
                    egui_textures: &output.textures_delta,
                    pixels_per_point: output.pixels_per_point,
                },
            );
            let t_render = start.elapsed();
            // Waits for the GPU (WARP: the CPU rasterizer) to finish, so
            // frame_ms is real completion time, not just CPU encode time.
            renderer.device().poll(wgpu::Maintain::Wait);
            let t_done = start.elapsed();
            maxima.0 = maxima.0.max(world.toy_count());
            maxima.1 = maxima.1.max(world.particle_count());
            maxima.2 = maxima.2.max(world.letter_count());
            sim_time += DT as f64;

            let capture = match frame {
                50 => Some("home"),
                95 => Some("home_scrolled"),
                172 => Some("play"),
                285 => Some("mega"),
                345 => Some("play_mouse"),
                390 => Some("unlock_prompt"),
                _ => None,
            };
            match (capture, capture_dir) {
                (Some(name), Some(dir)) => {
                    // Readback frames are not timed.
                    let file = format!("{}_{}.png", theme.key(), name);
                    let rgba = target.read_rgba(renderer.device(), renderer.queue())?;
                    write_png(&dir.join(&file), width, height, &rgba)?;
                    captures.push(file);
                }
                _ => timings.push(Timing {
                    sim: t_sim,
                    ui: t_ui - t_sim,
                    render: t_render - t_ui,
                    gpu_wait: t_done - t_render,
                    frame,
                    passes: renderer.pass_times(),
                }),
            }
        }
        if modes.mode() != Mode::UnlockPrompt {
            return Err(format!(
                "expected UnlockPrompt at the end of the script, got {:?}",
                modes.mode()
            ));
        }
    }

    Ok(timings)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// (avg, p95, max, max after the first 5 frames) of the frame totals in ms.
fn stats(timings: &[Timing]) -> (f64, f64, f64, f64) {
    let mut totals: Vec<f64> = timings.iter().map(|t| ms(t.total())).collect();
    if totals.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let avg = totals.iter().sum::<f64>() / totals.len() as f64;
    // Steady state excludes the first frames (pipeline + font atlas warm-up).
    let steady_max = totals.iter().skip(5).copied().fold(0.0f64, f64::max);
    totals.sort_by(|a, b| a.total_cmp(b));
    let p95 = totals[((totals.len() as f64 * 0.95) as usize).min(totals.len() - 1)];
    let max = totals.last().copied().unwrap_or(0.0);
    (avg, p95, max, steady_max)
}

fn build_report(
    renderer: &Renderer,
    results: &[ConfigResult],
    captures: &[String],
    maxima: (usize, usize, usize),
    fast_samples: u32,
    media: &[String],
) -> String {
    let mut r = String::new();
    let _ = writeln!(r, "ToyBox Smash self-test report");
    let _ = writeln!(r, "{}", renderer.adapter_name());
    let _ = writeln!(
        r,
        "captures at {WIDTH}x{HEIGHT}, msaa samples (Smooth): {}, (Fast): {fast_samples}",
        renderer.samples()
    );
    let _ = writeln!(
        r,
        "frame_ms = sim + ui + encode/submit + gpu wait (PNG readback frames excluded)"
    );
    for res in results {
        if res.diag {
            continue;
        }
        let n = res.timings.len().max(1) as f64;
        let avg_of =
            |f: fn(&Timing) -> Duration| res.timings.iter().map(|t| ms(f(t))).sum::<f64>() / n;
        let (avg, p95, max, steady_max) = stats(&res.timings);
        let _ = writeln!(
            r,
            "[{}x{} {:?}{}] msaa={} frames={} frame_ms: avg={avg:.3} p95={p95:.3} max={max:.3} max_after_warmup={steady_max:.3}",
            res.width,
            res.height,
            res.quality,
            if res.scale < 1.0 { format!(" scale={}", res.scale) } else { String::new() },
            res.samples,
            res.timings.len()
        );
        let _ = writeln!(
            r,
            "    breakdown_avg_ms: sim={:.3} ui={:.3} encode_submit={:.3} gpu_wait={:.3}",
            avg_of(|t| t.sim),
            avg_of(|t| t.ui),
            avg_of(|t| t.render),
            avg_of(|t| t.gpu_wait)
        );
    }
    let _ = writeln!(
        r,
        "diag (GPU drained after every pass; the selftest readback only happens on PNG frames, which are excluded from all timings):"
    );
    for res in results.iter().filter(|res| res.diag) {
        for (name, play) in [("home", false), ("play", true)] {
            let sel: Vec<&Timing> = res
                .timings
                .iter()
                .filter(|t| t.frame >= 5 && (t.frame >= PLAY_START_FRAME) == play)
                .collect();
            let n = sel.len().max(1) as f64;
            let avg = |f: fn(&Timing) -> Duration| sel.iter().map(|t| ms(f(t))).sum::<f64>() / n;
            let med = |f: fn(&Timing) -> Duration| {
                let mut v: Vec<f64> = sel.iter().map(|t| ms(f(t))).collect();
                v.sort_by(|a, b| a.total_cmp(b));
                v.get(v.len() / 2).copied().unwrap_or(0.0)
            };
            let _ = writeln!(
                r,
                "[{}x{} {:?}{} {name}] frames={} diag_avg_ms: cpu_sim={:.3} fill={:.3} egui_run_tess={:.3} prep={:.3} scene={:.3} blit={:.3} egui={:.3}",
                res.width,
                res.height,
                res.quality,
                if res.scale < 1.0 { format!(" scale={}", res.scale) } else { String::new() },
                sel.len(),
                avg(|t| t.sim),
                avg(|t| t.passes.fill),
                avg(|t| t.ui),
                avg(|t| t.passes.prep),
                avg(|t| t.passes.scene),
                avg(|t| t.passes.blit),
                avg(|t| t.passes.egui),
            );
            let _ = writeln!(
                r,
                "    diag_p50_ms: scene={:.3} blit={:.3} egui={:.3}",
                med(|t| t.passes.scene),
                med(|t| t.passes.blit),
                med(|t| t.passes.egui),
            );
        }
    }
    let _ = writeln!(
        r,
        "max_toys={} max_particles={} max_letters={}",
        maxima.0, maxima.1, maxima.2
    );
    let _ = writeln!(r, "captures: {}", captures.join(", "));
    let _ = writeln!(
        r,
        "media (review the files; audio mix uses the default master volume {:.2}):",
        Settings::default().volume
    );
    for line in media {
        let _ = writeln!(r, "{line}");
    }
    r
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- media

/// Writes `audio_<theme>.wav` (offline mix of `session`) and returns its
/// report line.
fn write_audio(dir: &Path, theme: ThemeId, session: &[(f64, PressFx)]) -> Result<String, String> {
    let mix = crate::audio::mix_offline(session, Settings::default().volume);
    let n = mix.samples.len().max(1) as f64;
    let peak = mix.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let rms = (mix
        .samples
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / n)
        .sqrt();
    let duration = mix.samples.len() as f64 / crate::audio::SAMPLE_RATE as f64;
    let mut animals: Vec<&str> = mix
        .events
        .iter()
        .filter(|(_, e)| e.kind == "animal")
        .map(|(_, e)| e.name)
        .collect();
    animals.sort_unstable();
    animals.dedup();
    if mix.events.is_empty() || peak < MIN_AUDIO_PEAK {
        return Err(format!(
            "audio mix for {} is silent (sounds={}, peak={peak:.4})",
            theme.key(),
            mix.events.len()
        ));
    }
    write_wav(
        &dir.join(format!("audio_{}.wav", theme.key())),
        &mix.samples,
    )?;
    Ok(format!(
        "audio_{}: sounds={} animals={} peak={peak:.3} rms={rms:.3} duration_s={duration:.3}",
        theme.key(),
        mix.events.len(),
        animals.join(","),
    ))
}

/// 16-bit mono PCM WAV at the mix sample rate (samples are clamped).
fn write_wav(path: &Path, samples: &[f32]) -> Result<(), String> {
    let rate = crate::audio::SAMPLE_RATE;
    let data_len = samples.len() as u32 * 2;
    let mut out: Vec<u8> = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))
}

/// A small playing scene for the media captures (Playing mode, letters on).
struct MediaScene {
    ui: Ui,
    world: World,
    modes: ModeMachine,
    settings: Settings,
    camera: Camera,
    look: SceneLook,
    target: Offscreen,
    time: f64,
    key_idx: usize,
}

impl MediaScene {
    fn new(renderer: &Renderer, theme: ThemeId, width: u32, height: u32) -> Self {
        let camera = Camera::new(width, height);
        let mut world = World::new(theme, 7);
        world.set_half_width(camera.ground_half_width());
        Self {
            ui: Ui::new(),
            world,
            modes: ModeMachine::new(Mode::Playing),
            settings: Settings {
                theme,
                ..Settings::default()
            },
            camera,
            look: theme.theme().look,
            target: Offscreen::new(renderer.device(), width, height),
            time: 0.0,
            key_idx: 0,
        }
    }

    /// Presses the next key of the keyboard walk.
    fn press(&mut self) -> Result<PressFx, String> {
        let key = KeyPress::plain(KEYS[self.key_idx % KEYS.len()]);
        self.key_idx += 7;
        let settings = &self.settings;
        if !self
            .modes
            .on_key(key, &|s| settings.verify_password(s))
            .smash
        {
            return Err("scripted key press did not smash".into());
        }
        Ok(self.world.press_key(key, self.settings.show_letters))
    }

    /// Advances the simulation by `secs` in 1/60 s steps.
    fn advance(&mut self, secs: f32) {
        let steps = (secs / DT).round().max(1.0) as u32;
        for _ in 0..steps {
            self.modes.tick(DT);
            self.world.update(DT);
            self.look
                .approach(&self.settings.theme.theme().look, 1.0 - (-DT * 7.0).exp());
            self.time += DT as f64;
        }
    }

    /// Draws the current state into the offscreen target and waits for it.
    fn draw(&mut self, renderer: &mut Renderer, frame_dt: f32) {
        let (w, h) = (self.target.width as f32, self.target.height as f32);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            time: Some(self.time),
            predicted_dt: frame_dt,
            ..Default::default()
        };
        let ui_frame = UiFrame {
            mode: self.modes.mode(),
            prev_mode: self.modes.mode(),
            since_change: 10.0,
            settings: &mut self.settings,
            prompt: &self.modes.prompt,
            world: &self.world,
            degraded: renderer.render_scale() < 1.0,
        };
        let (mut output, _) = self.ui.run(raw, ui_frame);
        let primitives = self.ui.tessellate(&mut output);
        renderer.render(
            &self.target.view,
            &FrameInput {
                world: &self.world,
                look: &self.look,
                time: self.time as f32,
                egui_primitives: &primitives,
                egui_textures: &output.textures_delta,
                pixels_per_point: output.pixels_per_point,
            },
        );
        renderer.device().poll(wgpu::Maintain::Wait);
    }

    fn read(&self, renderer: &Renderer) -> Result<Vec<u8>, String> {
        self.target.read_rgba(renderer.device(), renderer.queue())
    }
}

/// Per-channel difference up to which a pixel counts as unchanged in the demo
/// animation (invisible, and keeps the file small).
const DELTA_TOLERANCE: u8 = 5;

/// A cropped APNG frame; unchanged pixels are transparent.
struct DeltaFrame {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}

/// Builds the next APNG frame (blend over, no dispose) from the new full
/// picture `rgba` and updates `canvas`, the RGBA the viewer currently shows.
/// Only pixels that differ by more than [`DELTA_TOLERANCE`] are included, so
/// the viewer never drifts from the real picture by more than that.
fn delta_frame(canvas: &mut [u8], rgba: &[u8], width: u32) -> DeltaFrame {
    let width = width as usize;
    let changed = |c: &[u8], n: &[u8]| (0..3).any(|i| c[i].abs_diff(n[i]) > DELTA_TOLERANCE);
    // Bounding box of the changed pixels.
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for (i, (c, n)) in canvas.chunks_exact(4).zip(rgba.chunks_exact(4)).enumerate() {
        if changed(c, n) {
            let (x, y) = (i % width, i / width);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    if x0 == usize::MAX {
        // Nothing changed: a single transparent pixel.
        return DeltaFrame {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            rgba: vec![0; 4],
        };
    }
    let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let src = ((y0 + y) * width + x0 + x) * 4;
            if changed(&canvas[src..src + 4], &rgba[src..src + 4]) {
                let dst = (y * w + x) * 4;
                out[dst..dst + 3].copy_from_slice(&rgba[src..src + 3]);
                out[dst + 3] = 255;
                canvas[src..src + 3].copy_from_slice(&rgba[src..src + 3]);
            }
        }
    }
    DeltaFrame {
        x: x0 as u32,
        y: y0 as u32,
        w: w as u32,
        h: h as u32,
        rgba: out,
    }
}

/// Writes `demo_<theme>.png`, an animated PNG of ~6 s of play. Returns its
/// report line.
fn write_demo(renderer: &mut Renderer, dir: &Path, theme: ThemeId) -> Result<String, String> {
    renderer.resize(DEMO_W, DEMO_H);
    renderer.set_quality(Quality::Smooth);
    let mut sc = MediaScene::new(renderer, theme, DEMO_W, DEMO_H);
    let path = dir.join(format!("demo_{}.png", theme.key()));
    let file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), DEMO_W, DEMO_H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::High);
    encoder
        .set_animated(DEMO_FRAMES, 0)
        .map_err(|e| e.to_string())?;
    encoder
        .set_frame_delay(1, DEMO_FPS)
        .map_err(|e| e.to_string())?;
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;

    let frame_s = 1.0 / DEMO_FPS as f32;
    let mut mouse = (0.2f32, 0.6f32);
    let mut mega = false;
    // What a viewer shows after the frames written so far.
    let mut canvas: Vec<u8> = Vec::new();
    for f in 0..DEMO_FRAMES {
        match f {
            // A few slow key presses, then a fast run that reaches the mega
            // celebration (the streak keeps counting from the slow ones).
            4 | 10 | 16 | 22 | 30..=41 | 106 | 110 | 114 => mega |= sc.press()?.combo.mega,
            // Mouse sparkles and a few clicks.
            52..=100 => {
                mouse.0 = 0.2 + 0.6 * (f - 52) as f32 / 48.0;
                mouse.1 = 0.55 + 0.15 * (sc.time as f32 * 4.0).sin();
                sc.world
                    .sparkle_trail(sc.camera.screen_to_world(mouse.0, mouse.1));
                if f % 8 == 0 {
                    sc.world
                        .press_at(sc.camera.screen_to_ground(mouse.0, mouse.1));
                }
                if f == 90 {
                    sc.world
                        .sparkle_burst(sc.camera.screen_to_world(mouse.0, mouse.1));
                }
            }
            _ => {}
        }
        sc.advance(frame_s);
        sc.draw(renderer, frame_s);
        let rgba = sc.read(renderer)?;
        writer
            .set_frame_delay(1, DEMO_FPS)
            .map_err(|e| e.to_string())?;
        if canvas.is_empty() {
            // First frame: the whole picture, opaque.
            canvas = rgba
                .chunks_exact(4)
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect();
            writer
                .write_image_data(&canvas)
                .map_err(|e| e.to_string())?;
            writer
                .set_blend_op(png::BlendOp::Over)
                .map_err(|e| e.to_string())?;
        } else {
            let delta = delta_frame(&mut canvas, &rgba, DEMO_W);
            // The png crate checks position + size against the image on each
            // call, so go through (0, 0) when the size changes.
            writer.set_frame_position(0, 0).map_err(|e| e.to_string())?;
            writer
                .set_frame_dimension(delta.w, delta.h)
                .map_err(|e| e.to_string())?;
            writer
                .set_frame_position(delta.x, delta.y)
                .map_err(|e| e.to_string())?;
            writer
                .write_image_data(&delta.rgba)
                .map_err(|e| e.to_string())?;
        }
    }
    writer.finish().map_err(|e| e.to_string())?;
    if !mega {
        return Err("demo did not reach the mega celebration".into());
    }
    let bytes = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
    Ok(format!("demo_{}.png: animated PNG {DEMO_W}x{DEMO_H} {DEMO_FPS} fps frames={DEMO_FRAMES} size_bytes={bytes}", theme.key()))
}

/// Writes `boys_play_scaled.png`: the Boys play scene at 1920x1080 with the 3D
/// scene rendered at half size and upscaled (UI and letters stay full size).
/// Returns its report line.
fn write_scaled(renderer: &mut Renderer, dir: &Path) -> Result<String, String> {
    const W: u32 = 1920;
    const H: u32 = 1080;
    renderer.resize(W, H);
    renderer.set_quality(Quality::Fast);
    renderer.set_render_scale(0.5);
    let mut sc = MediaScene::new(renderer, ThemeId::Boys, W, H);
    // Settle: fonts and pipelines, then a few key presses so toys and letters
    // are on screen.
    for _ in 0..3 {
        sc.advance(1.0 / 30.0);
        sc.draw(renderer, 1.0 / 30.0);
    }
    for _ in 0..6 {
        sc.press()?;
        sc.advance(0.12);
    }
    sc.advance(0.25);
    sc.draw(renderer, 0.25);
    let rgba = sc.read(renderer)?;
    write_png(&dir.join("boys_play_scaled.png"), W, H, &rgba)?;
    renderer.set_render_scale(1.0);
    renderer.set_quality(Quality::Smooth);
    Ok(format!("boys_play_scaled.png: {W}x{H}, 3D scene at scale 0.5 (msaa off), UI and letters at full size"))
}

/// Writes `strip_<theme>.png`: [`STRIP_FRAMES`] frames, [`STRIP_STEP_S`]
/// apart, right after one key press. Returns its report line.
fn write_strip(renderer: &mut Renderer, dir: &Path, theme: ThemeId) -> Result<String, String> {
    renderer.resize(STRIP_W, STRIP_H);
    renderer.set_quality(Quality::Smooth);
    let mut sc = MediaScene::new(renderer, theme, STRIP_W, STRIP_H);
    // Settle: the first frames upload fonts and pipelines.
    for _ in 0..4 {
        sc.advance(1.0 / 30.0);
        sc.draw(renderer, 1.0 / 30.0);
    }
    sc.press()?;
    let cols = 4u32;
    let rows = STRIP_FRAMES.div_ceil(cols);
    let sheet_w = cols * STRIP_W + (cols - 1) * STRIP_GAP;
    let sheet_h = rows * STRIP_H + (rows - 1) * STRIP_GAP;
    let mut sheet = [0x22u8, 0x22, 0x22, 0xFF].repeat((sheet_w * sheet_h) as usize);
    for k in 0..STRIP_FRAMES {
        sc.advance(STRIP_STEP_S);
        sc.draw(renderer, STRIP_STEP_S);
        let rgba = sc.read(renderer)?;
        let (col, row) = (k % cols, k / cols);
        let (x0, y0) = (col * (STRIP_W + STRIP_GAP), row * (STRIP_H + STRIP_GAP));
        for y in 0..STRIP_H {
            let dst = (((y0 + y) * sheet_w + x0) * 4) as usize;
            let src = (y * STRIP_W * 4) as usize;
            sheet[dst..dst + (STRIP_W * 4) as usize]
                .copy_from_slice(&rgba[src..src + (STRIP_W * 4) as usize]);
        }
    }
    let path = dir.join(format!("strip_{}.png", theme.key()));
    write_png(&path, sheet_w, sheet_h, &sheet)?;
    Ok(format!(
        "strip_{}.png: {STRIP_FRAMES} frames, {}ms apart, {sheet_w}x{sheet_h}",
        theme.key(),
        (STRIP_STEP_S * 1000.0).round()
    ))
}
