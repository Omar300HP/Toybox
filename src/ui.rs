//! egui screens drawn over the live 3D scene:
//!
//! * Home: a centered, scrollable settings card (theme, sound, play options,
//!   graphics, parent password, how-to-unlock, Start / Quit).
//! * UnlockPrompt: a small "grown-ups only" card with a masked password
//!   field, shake on a wrong answer and a timeout bar.
//! * Playing: the big floating letters/digits.
//!
//! Test instrumentation (`--test-log` only): while the Home screen is shown
//! the rects of its widgets are recorded ([`HomeLayout`]) and converted to
//! physical screen pixels ([`HomeLayout::screen_rects`]); [`RectLogger`]
//! decides when a (stable, changed) set should be logged.
//!
//! Fonts: Segoe UI Black / Semibold / Regular are loaded from the Windows
//! font folder at runtime; egui's built-in fonts are the fallback.
//!
//! Letters are rasterized at ONE font size (derived from the screen height
//! and quantized to a multiple of 16 px) so the font atlas never churns; the
//! pop/scale animation transforms a cached glyph mesh instead. All 36 glyphs
//! (A-Z, 0-9) are laid out once up front, and every live letter is emitted
//! into one reused mesh (shadow + 8 white outline copies + fill = 10 layers;
//! 4 outline copies + fill when [`UiFrame::degraded`]) that is
//! prepended to egui's own primitives in [`Ui::tessellate`].

use crate::config::{validate_password, Quality, Settings};
use crate::modes::{Mode, PromptState, PROMPT_MAX_ATTEMPTS, PROMPT_TIMEOUT_S, SHAKE_S};
use crate::theme::{contrast_ratio, Theme, ThemeId};
use crate::world::{World, LETTER_LIFE};
use egui::epaint::{Mesh, Primitive, Shadow, Vertex};
use egui::{
    pos2, vec2, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Id, LayerId, Pos2,
    Rect, RichText, Rounding, Sense, Stroke, TextStyle, Vec2,
};
use std::collections::HashMap;

/// Letter raster sizes are multiples of this many points.
const LETTER_SIZE_STEP: f32 = 16.0;
/// Outline radius as a fraction of the letter size.
const OUTLINE_FRAC: f32 = 0.032;
/// The eight outline offsets (N, NE, E, SE, S, SW, W, NW), unit length.
const OUTLINE_DIRS: [(f32, f32); 8] = [
    (0.0, -1.0),
    (0.7071, -0.7071),
    (1.0, 0.0),
    (0.7071, 0.7071),
    (0.0, 1.0),
    (-0.7071, 0.7071),
    (-1.0, 0.0),
    (-0.7071, -0.7071),
];
/// Degraded mode draws 4 + 1 layers per letter instead of 8 + 2: no drop
/// shadow and a four-way outline of diagonal offsets (NE, SE, SW, NW), a bit
/// longer than unit so the outline is about as thick as the eight-way one.
const OUTLINE_DIRS_LITE: [(f32, f32); 4] = [(0.9, -0.9), (0.9, 0.9), (-0.9, 0.9), (-0.9, -0.9)];
/// Letter band: vertical center (screen fraction) of the middle lane, the
/// spacing between lanes, and how far a letter floats up. Kept high so the
/// letters float above the toy heads.
const LETTER_BAND_Y: f32 = 0.265;
const LETTER_LANE_STEP: f32 = 0.10;
const LETTER_RISE: f32 = 0.06;

const HEADING: &str = "heading";
const SEMIBOLD: &str = "semibold";
/// Duration of mode fade transitions (seconds).
pub const TRANSITION_S: f32 = 0.3;
/// The Home card fades/slides out this long after Start.
const HOME_OUT_S: f32 = 0.25;
/// The unlock prompt and its dim fade out this long after closing.
const PROMPT_OUT_S: f32 = 0.2;
/// Extra space above the Home card's content for the corner Quit button.
const QUIT_BAND: f32 = 10.0;

fn heading_family() -> FontFamily {
    FontFamily::Name(HEADING.into())
}

fn semibold_family() -> FontFamily {
    FontFamily::Name(SEMIBOLD.into())
}

/// sRGB float color to egui color.
fn c32(c: [f32; 3]) -> Color32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgb(b(c[0]), b(c[1]), b(c[2]))
}

/// sRGB float color with alpha.
fn c32a(c: [f32; 3], a: f32) -> Color32 {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(b(c[0]), b(c[1]), b(c[2]), b(a))
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// `Stroke::new` with an explicit `f32` width.
fn stroke(width: f32, color: Color32) -> Stroke {
    Stroke::new(width, color)
}

fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

const WHITE: [f32; 3] = [1.0, 1.0, 1.0];

/// What the user did in the UI this frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UiActions {
    /// "Start Playing" clicked.
    pub start: bool,
    /// "Quit" clicked.
    pub quit: bool,
    /// A setting changed (apply live).
    pub settings_changed: bool,
    /// Settings should be written to disk now.
    pub save: bool,
    /// Play the sample sound (volume slider released).
    pub play_sample: bool,
    /// "Save password" clicked: `Ok` when saved, `Err(reason)` when rejected.
    pub password: Option<Result<(), &'static str>>,
}

/// Inputs for one UI frame.
pub struct UiFrame<'a> {
    /// Current mode.
    pub mode: Mode,
    /// Previous mode (for fades).
    pub prev_mode: Mode,
    /// Seconds since the last mode change.
    pub since_change: f32,
    /// Settings (edited in place on the Home screen).
    pub settings: &'a mut Settings,
    /// Unlock prompt state.
    pub prompt: &'a PromptState,
    /// The world (for letters).
    pub world: &'a World,
    /// The renderer is in degraded mode (3D scene below full size): letters
    /// use fewer layers, which saves a lot of fill rate on slow GPUs.
    pub degraded: bool,
}

/// Rects of the Home widgets of the last frame (test instrumentation).
/// Rects are egui points in window coordinates.
#[derive(Debug)]
pub struct HomeLayout {
    enabled: bool,
    /// The card has finished its fade-in (rects have settled).
    ready: bool,
    /// `(id, rect, scrolls)`: `scrolls` widgets must also lie inside the
    /// scroll viewport to be visible.
    rects: Vec<(&'static str, Rect, bool)>,
    /// Visible part of the scroll area.
    viewport: Rect,
}

impl Default for HomeLayout {
    fn default() -> Self {
        Self {
            enabled: false,
            ready: false,
            rects: Vec::new(),
            viewport: Rect::NOTHING,
        }
    }
}

/// One widget rect in physical screen pixels (the `UI` test-log line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiRect {
    /// Widget id (`start`, `quit`, `volume`, ...).
    pub name: &'static str,
    /// Left edge (screen coordinates).
    pub x: i32,
    /// Top edge (screen coordinates).
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
    /// The whole rect is inside the scroll viewport and the screen.
    pub visible: bool,
}

impl UiRect {
    /// The test-log line (without the time suffix).
    pub fn log_line(&self) -> String {
        format!(
            "UI name={} x={} y={} w={} h={} visible={}",
            self.name, self.x, self.y, self.w, self.h, self.visible as u8
        )
    }
}

/// True if `inner` lies entirely inside `outer` (half a pixel of slack for
/// rounding).
fn rect_inside(inner: Rect, outer: Rect) -> bool {
    const EPS: f32 = 0.5;
    inner.min.x >= outer.min.x - EPS
        && inner.min.y >= outer.min.y - EPS
        && inner.max.x <= outer.max.x + EPS
        && inner.max.y <= outer.max.y + EPS
}

impl HomeLayout {
    fn note(&mut self, name: &'static str, rect: Rect) {
        if self.enabled {
            self.rects.push((name, rect, true));
        }
    }

    /// Like [`Self::note`] for widgets outside the scroll area.
    fn note_fixed(&mut self, name: &'static str, rect: Rect) {
        if self.enabled {
            self.rects.push((name, rect, false));
        }
    }

    /// The rects in physical pixels. `ppp` is egui's pixels per point,
    /// `origin` the window's inner position on the screen and `window_px`
    /// its size. `None` when disabled, not Home, or still fading in.
    pub fn screen_rects(
        &self,
        ppp: f32,
        origin: (i32, i32),
        window_px: (f32, f32),
    ) -> Option<Vec<UiRect>> {
        if !self.enabled || !self.ready || self.rects.is_empty() {
            return None;
        }
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(window_px.0, window_px.1));
        let viewport = Rect::from_min_max(self.viewport.min * ppp, self.viewport.max * ppp);
        Some(
            self.rects
                .iter()
                .map(|&(name, rect, scrolls)| {
                    let px = Rect::from_min_max(rect.min * ppp, rect.max * ppp);
                    let visible =
                        rect_inside(px, screen) && (!scrolls || rect_inside(px, viewport));
                    UiRect {
                        name,
                        x: px.min.x.round() as i32 + origin.0,
                        y: px.min.y.round() as i32 + origin.1,
                        w: px.width().round() as i32,
                        h: px.height().round() as i32,
                        visible,
                    }
                })
                .collect(),
        )
    }
}

/// Number of identical frames a changed layout must show before it is logged
/// (so a scroll or fade animation logs its end state, not every frame).
const RECT_STABLE_FRAMES: u32 = 3;

/// Decides when the `UI` lines are logged: the first stable set after Home
/// is shown, then again whenever a stable set differs from the last one.
#[derive(Debug, Default)]
pub struct RectLogger {
    logged: Option<Vec<UiRect>>,
    candidate: Option<(Vec<UiRect>, u32)>,
}

impl RectLogger {
    /// Feeds this frame's rects (`None` = Home not shown / still fading).
    /// Returns the set to log now, if any.
    pub fn update(&mut self, current: Option<Vec<UiRect>>) -> Option<Vec<UiRect>> {
        let Some(cur) = current else {
            *self = Self::default();
            return None;
        };
        if self.logged.as_ref() == Some(&cur) {
            self.candidate = None;
            return None;
        }
        match &mut self.candidate {
            Some((c, n)) if *c == cur => {
                *n += 1;
                if *n >= RECT_STABLE_FRAMES {
                    self.candidate = None;
                    self.logged = Some(cur.clone());
                    return Some(cur);
                }
            }
            _ => self.candidate = Some((cur, 1)),
        }
        None
    }
}

/// egui context plus the Home screen's form state.
pub struct Ui {
    ctx: egui::Context,
    styled_for: Option<ThemeId>,
    new_pw: String,
    confirm_pw: String,
    pw_message: Option<(bool, String)>,
    /// Start was clicked with an unfinished password (error shown live).
    start_blocked: bool,
    glyphs: GlyphCache,
    letter_mesh: Mesh,
    letter_clip: Rect,
    home_content_height: f32,
    layout: HomeLayout,
}

/// A glyph laid out once: vertices in raster-size points around the galley
/// origin, with UVs in atlas pixels (egui's row meshes are not normalized),
/// so they stay valid when the atlas grows. Normalized per frame.
struct GlyphMesh {
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    /// Pivot used for scaling/rotating (center of the galley rect).
    pivot: Pos2,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GlyphKey {
    ppp_bits: u32,
    raster_px: u32,
}

#[derive(Default)]
struct GlyphCache {
    key: Option<GlyphKey>,
    atlas: [usize; 2],
    glyphs: HashMap<char, GlyphMesh>,
}

/// Transform from glyph space to the screen for one letter.
struct LetterXf {
    pivot: Pos2,
    scale: f32,
    sin: f32,
    cos: f32,
    center: Pos2,
}

fn build_glyph(ctx: &egui::Context, ch: char, font_id: &FontId) -> GlyphMesh {
    let galley = ctx.fonts(|f| f.layout_no_wrap(ch.to_string(), font_id.clone(), Color32::WHITE));
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for row in &galley.rows {
        let base = vertices.len() as u32;
        indices.extend(row.visuals.mesh.indices.iter().map(|i| i + base));
        vertices.extend(row.visuals.mesh.vertices.iter().copied());
    }
    GlyphMesh {
        vertices,
        indices,
        pivot: galley.rect.center(),
    }
}

/// Appends one transformed, recolored copy of `g` to `out`.
fn push_layer(
    out: &mut Mesh,
    g: &GlyphMesh,
    inv_tex: Vec2,
    xf: &LetterXf,
    offset: Vec2,
    color: Color32,
) {
    let base = out.vertices.len() as u32;
    out.indices.extend(g.indices.iter().map(|i| i + base));
    out.vertices.extend(g.vertices.iter().map(|v| {
        let p = (v.pos - xf.pivot) * xf.scale;
        let rotated = vec2(p.x * xf.cos - p.y * xf.sin, p.x * xf.sin + p.y * xf.cos);
        Vertex {
            pos: xf.center + rotated + offset,
            uv: pos2(v.uv.x * inv_tex.x, v.uv.y * inv_tex.y),
            color,
        }
    }));
}

/// The characters laid out ahead of time.
fn prewarm_chars() -> impl Iterator<Item = char> {
    ('A'..='Z').chain('0'..='9')
}

impl Ui {
    /// Creates the egui context and installs fonts.
    pub fn new() -> Self {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        Self {
            ctx,
            styled_for: None,
            new_pw: String::new(),
            confirm_pw: String::new(),
            pw_message: None,
            start_blocked: false,
            glyphs: GlyphCache::default(),
            letter_mesh: Mesh::default(),
            letter_clip: Rect::NOTHING,
            home_content_height: f32::INFINITY,
            layout: HomeLayout::default(),
        }
    }

    /// Turns widget-rect recording on (test log only).
    pub fn track_layout(&mut self, on: bool) {
        self.layout.enabled = on;
    }

    /// Widget rects of the last Home frame (empty unless tracking is on).
    pub fn home_layout(&self) -> &HomeLayout {
        &self.layout
    }

    /// The egui context (for egui-winit).
    pub fn context(&self) -> &egui::Context {
        &self.ctx
    }

    /// Runs one UI frame. Returns egui's output and the user's actions.
    pub fn run(&mut self, raw: egui::RawInput, frame: UiFrame) -> (egui::FullOutput, UiActions) {
        let theme_id = frame.settings.theme;
        if self.styled_for != Some(theme_id) {
            apply_style(&self.ctx, theme_id.theme());
            self.styled_for = Some(theme_id);
        }
        let mut actions = UiActions::default();
        let ctx = self.ctx.clone();
        let mut frame = frame;
        let output = ctx.run(raw, |ctx| self.draw(ctx, &mut frame, &mut actions));
        (output, actions)
    }

    /// Tessellates egui shapes into GPU primitives. The floating letters (one
    /// merged mesh) come first, i.e. behind all egui shapes.
    pub fn tessellate(&self, output: &mut egui::FullOutput) -> Vec<egui::ClippedPrimitive> {
        let shapes = std::mem::take(&mut output.shapes);
        let mut primitives = self.ctx.tessellate(shapes, output.pixels_per_point);
        if !self.letter_mesh.is_empty() {
            primitives.insert(
                0,
                egui::ClippedPrimitive {
                    clip_rect: self.letter_clip,
                    primitive: Primitive::Mesh(self.letter_mesh.clone()),
                },
            );
        }
        primitives
    }

    fn draw(&mut self, ctx: &egui::Context, f: &mut UiFrame, actions: &mut UiActions) {
        let theme = f.settings.theme.theme();
        let appear = smoothstep(f.since_change / TRANSITION_S);
        let screen = ctx.screen_rect();
        let bg = ctx.layer_painter(LayerId::background());

        // Soft veil when switching between Home and Playing.
        let home_switch = (f.mode == Mode::Home) != (f.prev_mode == Mode::Home);
        if home_switch && appear < 1.0 {
            bg.rect_filled(screen, 0.0, c32a(theme.bg_bottom, 0.75 * (1.0 - appear)));
        }

        // Live letters are always drawn (underneath everything), so they
        // never vanish on a mode change.
        self.letter_mesh.clear();
        self.prewarm_glyphs(ctx);
        self.draw_letters(ctx, f.world, f.degraded);
        match f.mode {
            Mode::Home => self.home(ctx, f, actions, appear, false),
            Mode::UnlockPrompt => {
                bg.rect_filled(screen, 0.0, c32a(theme.ink, 0.3 * appear));
                prompt_card(ctx, f.prompt, theme, appear);
            }
            // Visual-only fade-outs of what was just closed. Input already
            // follows the new mode: the app forwards no events to egui here.
            Mode::Playing if f.prev_mode == Mode::Home && f.since_change < HOME_OUT_S => {
                let shown = 1.0 - smoothstep(f.since_change / HOME_OUT_S);
                self.home(ctx, f, actions, shown, true);
            }
            Mode::Playing if f.prev_mode == Mode::UnlockPrompt && f.since_change < PROMPT_OUT_S => {
                let shown = 1.0 - smoothstep(f.since_change / PROMPT_OUT_S);
                bg.rect_filled(screen, 0.0, c32a(theme.ink, 0.3 * shown));
                prompt_card(ctx, f.prompt, theme, shown);
            }
            Mode::Playing => {}
        }
    }

    // ------------------------------------------------------------ letters

    /// Raster size (points) for the letters: the wanted size (a fifth of the
    /// screen height) rounded to a multiple of [`LETTER_SIZE_STEP`], so a
    /// resize does not re-rasterize the glyphs constantly. Also returns the
    /// wanted size.
    fn letter_sizes(screen_height: f32) -> (f32, f32) {
        let wanted = (screen_height * 0.2).clamp(48.0, 360.0);
        let raster = ((wanted / LETTER_SIZE_STEP).round() * LETTER_SIZE_STEP).clamp(48.0, 352.0);
        (raster, wanted)
    }

    /// Makes sure the glyph cache matches the current screen size / scale and
    /// holds all of A-Z, 0-9 (cheap when nothing changed).
    fn prewarm_glyphs(&mut self, ctx: &egui::Context) {
        let (raster, _) = Self::letter_sizes(ctx.screen_rect().height());
        let key = GlyphKey {
            ppp_bits: ctx.pixels_per_point().to_bits(),
            raster_px: raster as u32,
        };
        let atlas = ctx.fonts(|f| f.font_image_size());
        // The atlas only grows; a smaller one means egui rebuilt it.
        let shrunk = atlas[0] < self.glyphs.atlas[0] || atlas[1] < self.glyphs.atlas[1];
        if self.glyphs.key == Some(key) && !shrunk {
            self.glyphs.atlas = atlas;
            return;
        }
        self.glyphs.glyphs.clear();
        self.glyphs.key = Some(key);
        let font_id = FontId::new(raster, heading_family());
        for ch in prewarm_chars() {
            self.glyphs
                .glyphs
                .insert(ch, build_glyph(ctx, ch, &font_id));
        }
        self.glyphs.atlas = ctx.fonts(|f| f.font_image_size());
    }

    fn draw_letters(&mut self, ctx: &egui::Context, world: &World, degraded: bool) {
        if world.letter_count() == 0 {
            return;
        }
        let screen = ctx.screen_rect();
        let (raster, wanted) = Self::letter_sizes(screen.height());
        // Mesh coordinates are in raster-size points; this maps them to the
        // wanted size.
        let size_ratio = wanted / raster;
        let tex = ctx.fonts(|f| f.font_image_size());
        let inv_tex = vec2(1.0 / tex[0] as f32, 1.0 / tex[1] as f32);
        self.letter_clip = screen;

        for letter in world.letters() {
            let t = (letter.age / LETTER_LIFE).clamp(0.0, 1.0);
            // Pop in with a little overshoot, float up, fade out.
            let pop_t = (letter.age / 0.3).min(1.0);
            let pop = 1.0 + 0.25 * (1.0 - pop_t) * (pop_t * 9.0).sin() - (1.0 - pop_t).powi(3);
            // Shrink away at the end; fade only in the last moment so the
            // outline never looks washed out.
            let shrink = 1.0 - 0.7 * smoothstep((t - 0.6) / 0.4);
            let alpha = 1.0 - smoothstep((t - 0.85) / 0.15);
            let rise = 1.0 - (1.0 - t).powi(2);
            let center = Pos2::new(
                letter.x * screen.width(),
                screen.height()
                    * (LETTER_BAND_Y + LETTER_LANE_STEP * (letter.lane as f32 - 1.0)
                        - LETTER_RISE * rise),
            );
            let scale = (pop * shrink).max(0.01);
            let tilt = letter.tilt * (1.0 - 0.5 * t);

            // Glyphs outside A-Z / 0-9 are laid out on first use.
            if !self.glyphs.glyphs.contains_key(&letter.ch) {
                let font_id = FontId::new(raster, heading_family());
                self.glyphs
                    .glyphs
                    .insert(letter.ch, build_glyph(ctx, letter.ch, &font_id));
            }
            let Some(glyph) = self.glyphs.glyphs.get(&letter.ch) else {
                continue;
            };
            if glyph.vertices.is_empty() {
                continue;
            }

            let (sin, cos) = tilt.sin_cos();
            let xf = LetterXf {
                pivot: glyph.pivot,
                scale: scale * size_ratio,
                sin,
                cos,
                center,
            };
            let out = &mut self.letter_mesh;
            // Soft drop shadow (skipped in degraded mode: every layer is a
            // full glyph-sized quad to fill).
            if !degraded {
                let shadow = vec2(0.0, wanted * 0.05 * scale);
                push_layer(
                    out,
                    glyph,
                    inv_tex,
                    &xf,
                    shadow,
                    Color32::from_black_alpha((50.0 * alpha) as u8),
                );
            }
            // White outline: eight copies of the glyph offset around a circle
            // (a fixed radius in pixels for this size), so it is even all round.
            let radius = wanted * OUTLINE_FRAC * scale;
            let outline_alpha = 1.0 - (1.0 - alpha.powi(3)).powi(3);
            let dirs: &[(f32, f32)] = if degraded {
                &OUTLINE_DIRS_LITE
            } else {
                &OUTLINE_DIRS
            };
            for &(dx, dy) in dirs {
                push_layer(
                    out,
                    glyph,
                    inv_tex,
                    &xf,
                    vec2(dx, dy) * radius,
                    c32a(WHITE, outline_alpha),
                );
            }
            // Fill.
            push_layer(
                out,
                glyph,
                inv_tex,
                &xf,
                Vec2::ZERO,
                c32a(letter.color, alpha),
            );
        }
    }

    // ------------------------------------------------------------ home

    /// The Home card. With `leaving` it is only drawn while fading out
    /// (`shown` = remaining opacity): it edits a scratch copy of the
    /// settings, reports no actions, holds no text focus and records no
    /// widget rects.
    fn home(
        &mut self,
        ctx: &egui::Context,
        f: &mut UiFrame,
        actions: &mut UiActions,
        shown: f32,
        leaving: bool,
    ) {
        let theme = f.settings.theme.theme();
        let screen = ctx.screen_rect();
        let card_w = (screen.width() - 32.0).min(620.0);
        let margin = if screen.width() < 500.0 { 18.0 } else { 30.0 };
        let content_w = card_w - 2.0 * margin;
        let offset_y = 24.0 * (1.0 - shown);
        // The soft card shadow is a large blended area: skipped when degraded.
        let card_shadow = if f.degraded {
            Shadow::NONE
        } else {
            Shadow {
                offset: vec2(0.0, 10.0),
                blur: 40.0,
                spread: 0.0,
                color: c32a(theme.ink, 0.25),
            }
        };
        self.layout.rects.clear();
        self.layout.ready = !leaving && shown >= 1.0;
        if leaving {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
        let mut scratch = (f.settings.clone(), UiActions::default());
        let (settings, actions): (&mut Settings, &mut UiActions) = if leaving {
            (&mut scratch.0, &mut scratch.1)
        } else {
            (&mut *f.settings, actions)
        };

        egui::Area::new(Id::new("home-card"))
            .anchor(Align2::CENTER_CENTER, vec2(0.0, offset_y))
            .interactable(!leaving)
            .show(ctx, |ui| {
                ui.set_opacity(shown);
                ui.spacing_mut().scroll = scroll_style();
                let card = egui::Frame::none()
                    .fill(c32a(WHITE, 0.96))
                    .rounding(Rounding::same(28.0))
                    .inner_margin(egui::Margin {
                        left: margin,
                        right: margin,
                        top: margin + QUIT_BAND,
                        bottom: margin,
                    })
                    .shadow(card_shadow)
                    .show(ui, |ui| {
                        ui.set_width(content_w);
                        // Explicit height (egui sizes areas from last frame):
                        // all content if it fits, else the screen height.
                        let max_h = (screen.height() - 2.0 * margin - 40.0 - QUIT_BAND).max(120.0);
                        let h = self.home_content_height.min(max_h);
                        let out = egui::ScrollArea::vertical()
                            .min_scrolled_height(h)
                            .max_height(h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.set_width(content_w - 18.0);
                                self.home_contents(ui, settings, theme, actions);
                            });
                        self.home_content_height = out.content_size.y.max(100.0);
                        self.layout.viewport = out.inner_rect;
                        // Scroll cue: fade to the card color at the bottom
                        // while there is more below.
                        let more_below =
                            out.state.offset.y + out.inner_rect.height() < out.content_size.y - 2.0;
                        if more_below {
                            scroll_fade(ui, out.inner_rect, theme);
                        }

                        // Quit: always visible in the card's top-right corner,
                        // outside the scroll area.
                        let card_top_right = pos2(
                            out.inner_rect.min.x + content_w + margin,
                            out.inner_rect.min.y - margin - QUIT_BAND,
                        );
                        let quit_rect = Rect::from_min_size(
                            card_top_right + vec2(-margin * 0.5 - 62.0, 8.0),
                            vec2(62.0, 28.0),
                        );
                        let quit = egui::Button::new(
                            RichText::new("Quit").size(15.0).color(c32(theme.ink)),
                        )
                        .fill(Color32::WHITE)
                        .stroke(stroke(1.5, c32a(theme.ink, 0.3)))
                        .rounding(15.0);
                        let mut quit_ui =
                            ui.child_ui(quit_rect, egui::Layout::top_down(egui::Align::Min), None);
                        let quit_resp = quit_ui.add(quit);
                        self.layout.note_fixed("quit", quit_resp.rect);
                        if quit_resp.clicked() {
                            actions.quit = true;
                        }
                    });
                if self.layout.enabled {
                    self.layout.rects.push(("card", card.response.rect, false));
                }
            });
    }

    fn home_contents(
        &mut self,
        ui: &mut egui::Ui,
        s: &mut Settings,
        theme: &Theme,
        actions: &mut UiActions,
    ) {
        let w = ui.available_width();
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("ToyBox Smash")
                    .size(40.0)
                    .family(heading_family())
                    .color(c32(theme.accent)),
            );
            ui.label(
                RichText::new("Press any key, see toys pop. Safe and locked for little hands.")
                    .size(16.0)
                    .color(c32a(theme.ink, 0.75)),
            );
        });
        ui.add_space(14.0);

        let start = egui::Button::new(
            RichText::new("Start Playing")
                .size(28.0)
                .family(heading_family())
                .color(Color32::WHITE),
        )
        .fill(c32(theme.accent))
        .stroke(Stroke::NONE)
        .rounding(22.0)
        .min_size(vec2(w, 68.0));
        let start_resp = ui.vertical_centered(|ui| ui.add(start)).inner;
        self.layout.note("start", start_resp.rect);
        if start_resp.clicked() {
            if self.new_pw.is_empty() && self.confirm_pw.is_empty() {
                actions.start = true;
            } else if self.pending_password_problem().is_some() {
                // Don't lose what was typed: stay here and say what's wrong.
                self.start_blocked = true;
            } else {
                // A valid, matching password was typed but not saved: save it.
                self.save_password(s, actions);
                self.start_blocked = false;
                actions.start = true;
            }
        }
        if self.new_pw.is_empty() && self.confirm_pw.is_empty() {
            self.start_blocked = false;
        }
        if self.start_blocked {
            match self.pending_password_problem() {
                Some(reason) => {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "Finish or clear the new password first: {reason}"
                            ))
                            .size(15.0)
                            .color(Color32::from_rgb(0xC0, 0x1F, 0x1F)),
                        );
                    });
                }
                None => self.start_blocked = false,
            }
        }
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("To stop playing: type your password, or press Ctrl+Alt+Shift+Q")
                    .size(15.0)
                    .color(c32a(theme.ink, 0.9)),
            );
        });

        if s.uses_default_password() {
            ui.add_space(12.0);
            egui::Frame::none()
                .fill(Color32::from_rgb(0xFE, 0xF3, 0xC7))
                .stroke(stroke(1.0, Color32::from_rgb(0xF5, 0x9E, 0x0B)))
                .rounding(14.0)
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.set_width(w - 24.0);
                    ui.label(
                        RichText::new("You are still using the default password \"parent\". Set your own below so little ones can't guess it.")
                            .size(15.0)
                            .color(Color32::from_rgb(0x78, 0x35, 0x0F)),
                    );
                });
        }

        section(ui, theme, "Mode");
        let gap = 12.0;
        let card_w = (w - gap) / 2.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for id in ThemeId::ALL {
                let resp = theme_card(ui, id, s.theme == id, card_w);
                self.layout.note(
                    if id == ThemeId::Girly {
                        "theme_girly"
                    } else {
                        "theme_boys"
                    },
                    resp.rect,
                );
                if resp.clicked() && s.theme != id {
                    s.theme = id;
                    actions.settings_changed = true;
                    actions.save = true;
                }
            }
        });

        section(ui, theme, "Sound");
        ui.horizontal(|ui| {
            let mut on = !s.muted;
            let (toggled, switch) = toggle_row(ui, theme, &mut on, "Sound on");
            self.layout.note("mute", switch);
            if toggled {
                s.muted = !on;
                actions.settings_changed = true;
                actions.save = true;
            }
            ui.add_space(16.0);
            ui.add_enabled_ui(on, |ui| {
                ui.spacing_mut().slider_width = (ui.available_width() - 10.0).max(80.0);
                let r = ui.add(egui::Slider::new(&mut s.volume, 0.0..=1.0).show_value(false));
                self.layout.note("volume", r.rect);
                if r.changed() {
                    actions.settings_changed = true;
                }
                if r.drag_stopped() || (r.changed() && !r.dragged()) {
                    actions.save = true;
                    actions.play_sample = true;
                }
            });
        });

        section(ui, theme, "Play options");
        let mut changed = false;
        for (name, value, label) in [
            ("letters", &mut s.show_letters, "Show letters & numbers"),
            ("hide_pointer", &mut s.hide_cursor, "Hide mouse pointer"),
            (
                "confine",
                &mut s.confine_cursor,
                "Keep mouse on this screen",
            ),
        ] {
            let (toggled, switch) = toggle_row(ui, theme, value, label);
            self.layout.note(name, switch);
            changed |= toggled;
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Graphics").size(17.0));
            ui.add_space(8.0);
            let smooth = pill(ui, theme, "Smooth", s.quality == Quality::Smooth);
            self.layout.note("quality_smooth", smooth.rect);
            if smooth.clicked() && s.quality != Quality::Smooth {
                s.quality = Quality::Smooth;
                changed = true;
            }
            let fast = pill(ui, theme, "Fast (old PCs)", s.quality == Quality::Fast);
            self.layout.note("quality_fast", fast.rect);
            if fast.clicked() && s.quality != Quality::Fast {
                s.quality = Quality::Fast;
                changed = true;
            }
        });
        if changed {
            actions.settings_changed = true;
            actions.save = true;
        }

        section(ui, theme, "Parent password");
        ui.label(
            RichText::new("4-16 letters or numbers. Not case-sensitive.")
                .size(14.0)
                .color(c32a(theme.ink, 0.7)),
        );
        let field_w = ((w - 12.0) / 2.0).max(100.0);
        ui.horizontal(|ui| {
            for (text, hint, name) in [
                (&mut self.new_pw, "New password", "new_password"),
                (&mut self.confirm_pw, "Type it again", "confirm_password"),
            ] {
                let resp = ui.add(
                    egui::TextEdit::singleline(text)
                        .password(true)
                        .hint_text(hint)
                        .char_limit(16)
                        .font(FontId::new(17.0, FontFamily::Proportional))
                        .margin(vec2(12.0, 9.0))
                        .desired_width(field_w - 24.0),
                );
                self.layout.note(name, resp.rect);
            }
        });
        ui.horizontal(|ui| {
            let save = pill(ui, theme, "Save password", true);
            self.layout.note("save_password", save.rect);
            if save.clicked() {
                self.save_password(s, actions);
            }
            if let Some((ok, msg)) = &self.pw_message {
                let color = if *ok {
                    Color32::from_rgb(0x15, 0x80, 0x3D)
                } else {
                    Color32::from_rgb(0xDC, 0x26, 0x26)
                };
                ui.label(RichText::new(msg.as_str()).size(15.0).color(color));
            }
        });

        section(ui, theme, "How to unlock");
        let tip = |ui: &mut egui::Ui, text: &str| {
            ui.label(RichText::new(text).size(15.0).color(c32a(theme.ink, 0.85)));
        };
        tip(
            ui,
            "\u{2022} While playing, just type your password. No box needed.",
        );
        tip(
            ui,
            "\u{2022} Or press Ctrl + Alt + Shift + Q to open the password box.",
        );
        tip(ui, "\u{2022} Forgot it? Ctrl + Alt + Del, end ToyBox Smash in Task Manager, then delete config.json in %APPDATA%\\ToddlerPlayground.");

        ui.add_space(8.0);
    }

    /// Why the typed password can't be saved yet (`None` when it is valid and
    /// both fields match, or when nothing was typed).
    fn pending_password_problem(&self) -> Option<&'static str> {
        if self.new_pw.is_empty() && self.confirm_pw.is_empty() {
            return None;
        }
        match validate_password(&self.new_pw) {
            Err(msg) => Some(msg),
            Ok(()) if self.new_pw != self.confirm_pw => Some(PASSWORD_MISMATCH),
            Ok(()) => None,
        }
    }

    /// The "Save password" action: validates, stores and reports.
    fn save_password(&mut self, s: &mut Settings, actions: &mut UiActions) {
        self.pw_message = Some(
            match self
                .pending_password_problem()
                .or_else(|| validate_password(&self.new_pw).err())
            {
                Some(msg) => {
                    actions.password = Some(Err(msg));
                    (false, msg.to_string())
                }
                None => {
                    actions.password = Some(Ok(()));
                    s.set_password(&self.new_pw);
                    self.new_pw.clear();
                    self.confirm_pw.clear();
                    actions.settings_changed = true;
                    actions.save = true;
                    (true, "Password saved!".to_string())
                }
            },
        );
    }
}

const PASSWORD_MISMATCH: &str = "The two passwords don't match.";

/// Solid, always-visible scroll bar for the Home card.
fn scroll_style() -> egui::style::ScrollStyle {
    let mut st = egui::style::ScrollStyle::solid();
    st.bar_width = 8.0;
    st.dormant_handle_opacity = 0.55;
    st.dormant_background_opacity = 0.12;
    st.active_handle_opacity = 0.8;
    st
}

/// Soft fade to the card color over the bottom of the scroll viewport, with a
/// small down chevron: "there is more below".
fn scroll_fade(ui: &egui::Ui, view: Rect, theme: &Theme) {
    let h = 54.0f32.min(view.height() * 0.4);
    let top = view.bottom() - h;
    let (clear, solid) = (Color32::from_white_alpha(0), c32a(WHITE, 0.96));
    let mut mesh = Mesh::default();
    mesh.colored_vertex(pos2(view.left(), top), clear);
    mesh.colored_vertex(pos2(view.right(), top), clear);
    mesh.colored_vertex(pos2(view.right(), view.bottom()), solid);
    mesh.colored_vertex(pos2(view.left(), view.bottom()), solid);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    let painter = ui.painter();
    painter.add(egui::Shape::mesh(mesh));
    let c = pos2(view.center().x, view.bottom() - 12.0);
    let col = c32(mix(theme.ink, theme.accent, 0.3));
    let st = stroke(3.0, col);
    painter.line_segment([c + vec2(-9.0, -4.0), c + vec2(0.0, 4.0)], st);
    painter.line_segment([c + vec2(0.0, 4.0), c + vec2(9.0, -4.0)], st);
}

impl Default for Ui {
    fn default() -> Self {
        Self::new()
    }
}

fn section(ui: &mut egui::Ui, theme: &Theme, title: &str) {
    ui.add_space(16.0);
    ui.label(
        RichText::new(title)
            .size(20.0)
            .family(heading_family())
            .color(c32(mix(theme.ink, theme.accent, 0.4))),
    );
    ui.add_space(2.0);
}

/// Rounded pill button; filled with the accent color when `selected`.
fn pill(ui: &mut egui::Ui, theme: &Theme, text: &str, selected: bool) -> egui::Response {
    let (fill, fg) = if selected {
        (c32(theme.accent), Color32::WHITE)
    } else {
        (c32(mix(theme.bg_bottom, WHITE, 0.3)), c32(theme.ink))
    };
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .size(16.0)
                .family(semibold_family())
                .color(fg),
        )
        .fill(fill)
        .stroke(stroke(
            1.0,
            c32a(theme.accent, if selected { 0.0 } else { 0.35 }),
        ))
        .rounding(18.0)
        .min_size(vec2(0.0, 36.0)),
    )
}

/// iOS-style switch followed by a clickable label. Returns whether it was
/// toggled and the rect of the switch.
fn toggle_row(ui: &mut egui::Ui, theme: &Theme, on: &mut bool, label: &str) -> (bool, Rect) {
    let mut toggled = false;
    let mut switch = Rect::NOTHING;
    ui.horizontal(|ui| {
        let size = vec2(48.0, 28.0);
        let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
        switch = rect;
        let label_resp =
            ui.add(egui::Label::new(RichText::new(label).size(17.0)).sense(Sense::click()));
        if resp.clicked() || label_resp.clicked() {
            *on = !*on;
            toggled = true;
        }
        let t = ui.ctx().animate_bool(resp.id, *on);
        let off_color = [0.82, 0.82, 0.86];
        let track = c32(mix(off_color, theme.accent, t));
        let painter = ui.painter();
        painter.rect_filled(rect, rect.height() / 2.0, track);
        let r = rect.height() / 2.0 - 3.0;
        let x = egui::lerp((rect.left() + r + 3.0)..=(rect.right() - r - 3.0), t);
        painter.circle(
            Pos2::new(x, rect.center().y),
            r,
            Color32::WHITE,
            stroke(1.0, Color32::from_black_alpha(25)),
        );
        if resp.hovered() || label_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    });
    (toggled, switch)
}

/// Band color of a theme card and a title color readable on it (>= 4.5:1).
fn theme_card_title_colors(t: &Theme, hovered: bool) -> ([f32; 3], [f32; 3]) {
    let band = mix(t.bg_top, WHITE, if hovered { 0.0 } else { 0.25 });
    let title = [t.ink, [0.0; 3], WHITE]
        .into_iter()
        .find(|&c| contrast_ratio(c, band) >= 4.5)
        .unwrap_or(t.ink);
    (band, title)
}

/// Big clickable theme card with color swatches.
fn theme_card(ui: &mut egui::Ui, id: ThemeId, selected: bool, width: f32) -> egui::Response {
    let t = id.theme();
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 104.0), Sense::click());
    let painter = ui.painter();
    let hover = if resp.hovered() { 0.0 } else { 0.25 };
    // Two-tone background: top color band fading into the light bottom.
    painter.rect_filled(rect, 20.0, c32(mix(t.bg_bottom, WHITE, hover)));
    let band = Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + 38.0));
    let (band_color, title_color) = theme_card_title_colors(t, resp.hovered());
    painter.rect_filled(
        band,
        Rounding {
            nw: 20.0,
            ne: 20.0,
            sw: 0.0,
            se: 0.0,
        },
        c32(band_color),
    );
    let border = if selected {
        stroke(3.5, c32(t.accent))
    } else {
        stroke(1.5, Color32::from_black_alpha(30))
    };
    painter.rect_stroke(rect, 20.0, border);

    painter.text(
        Pos2::new(rect.left() + 16.0, rect.top() + 19.0),
        Align2::LEFT_CENTER,
        id.display_name(),
        FontId::new(22.0, heading_family()),
        c32(title_color),
    );
    let caption = match id {
        ThemeId::Girly => "Bunnies, unicorns & hearts",
        ThemeId::Boys => "Rockets, dinos & robots",
    };
    painter.text(
        Pos2::new(rect.left() + 16.0, rect.top() + 56.0),
        Align2::LEFT_CENTER,
        caption,
        FontId::new(14.0, FontFamily::Proportional),
        c32(t.ink),
    );
    let swatches = [t.accent, t.secondary, t.palette[2], t.palette[4]];
    for (i, c) in swatches.iter().enumerate() {
        let center = Pos2::new(rect.left() + 26.0 + i as f32 * 26.0, rect.bottom() - 20.0);
        painter.circle(center, 10.0, c32(*c), stroke(2.0, Color32::WHITE));
    }
    if selected {
        let center = Pos2::new(rect.right() - 22.0, rect.top() + 19.0);
        painter.circle_filled(center, 12.0, Color32::WHITE);
        // Check mark drawn with lines (no glyph needed).
        let check = stroke(3.0, c32(t.accent));
        painter.line_segment([center + vec2(-5.5, 0.5), center + vec2(-1.5, 4.5)], check);
        painter.line_segment([center + vec2(-1.5, 4.5), center + vec2(5.5, -4.0)], check);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// The "grown-ups only" password box.
fn prompt_card(ctx: &egui::Context, prompt: &PromptState, theme: &Theme, appear: f32) {
    let shake = if prompt.shake > 0.0 {
        let k = prompt.shake / SHAKE_S;
        (prompt.shake * 55.0).sin() * 16.0 * k
    } else {
        0.0
    };
    let scale_in = 0.92 + 0.08 * appear;
    egui::Area::new(Id::new("unlock-prompt"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .order(egui::Order::Foreground)
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_opacity(appear);
            egui::Frame::none()
                .fill(Color32::WHITE)
                .rounding(26.0)
                .inner_margin(28.0)
                .shadow(Shadow {
                    offset: vec2(0.0, 10.0),
                    blur: 40.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha(60),
                })
                .show(ui, |ui| {
                    let w = 380.0 * scale_in;
                    ui.set_width(w);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("Grown-ups only")
                                .size(30.0)
                                .family(heading_family())
                                .color(c32(theme.accent)),
                        );
                        ui.label(
                            RichText::new("Type your password, then press Enter.")
                                .size(16.0)
                                .color(c32a(theme.ink, 0.8)),
                        );
                        ui.add_space(14.0);

                        let (rect, _) = ui.allocate_exact_size(vec2(w, 58.0), Sense::hover());
                        let rect = rect.translate(vec2(shake, 0.0));
                        let painter = ui.painter();
                        let wrong = prompt.shake > 0.0;
                        let border = if wrong {
                            Color32::from_rgb(0xDC, 0x26, 0x26)
                        } else {
                            c32(theme.accent)
                        };
                        painter.rect(
                            rect,
                            16.0,
                            c32(mix(theme.bg_bottom, WHITE, 0.4)),
                            stroke(2.5, border),
                        );
                        let n = prompt.typed.chars().count();
                        if n == 0 {
                            painter.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "password",
                                FontId::new(18.0, FontFamily::Proportional),
                                c32a(theme.ink, 0.35),
                            );
                        } else {
                            let spacing = 20.0;
                            let start = rect.center().x - (n as f32 - 1.0) * spacing / 2.0;
                            for i in 0..n {
                                painter.circle_filled(
                                    Pos2::new(start + i as f32 * spacing, rect.center().y),
                                    7.0,
                                    c32(theme.ink),
                                );
                            }
                        }

                        ui.add_space(10.0);
                        if prompt.wrong_attempts > 0 {
                            let left = PROMPT_MAX_ATTEMPTS.saturating_sub(prompt.wrong_attempts);
                            let text = if left == 1 {
                                "Not quite. 1 try left.".to_string()
                            } else {
                                format!("Not quite. {left} tries left.")
                            };
                            ui.label(
                                RichText::new(text)
                                    .size(16.0)
                                    .color(Color32::from_rgb(0xDC, 0x26, 0x26)),
                            );
                        }
                        ui.label(
                            RichText::new("Esc goes back to playing")
                                .size(14.0)
                                .color(c32a(theme.ink, 0.55)),
                        );

                        ui.add_space(10.0);
                        let (bar, _) = ui.allocate_exact_size(vec2(w, 6.0), Sense::hover());
                        let remaining = (1.0 - prompt.idle / PROMPT_TIMEOUT_S).clamp(0.0, 1.0);
                        let painter = ui.painter();
                        painter.rect_filled(bar, 3.0, c32a(theme.ink, 0.1));
                        let fill = Rect::from_min_size(
                            bar.min,
                            vec2(bar.width() * remaining, bar.height()),
                        );
                        painter.rect_filled(fill, 3.0, c32a(theme.accent, 0.8));
                    });
                });
        });
}

/// Theme-colored light style with large, friendly widgets.
fn apply_style(ctx: &egui::Context, theme: &Theme) {
    let mut style = (*ctx.style()).clone();
    style.text_styles = [
        (TextStyle::Heading, FontId::new(30.0, heading_family())),
        (TextStyle::Body, FontId::new(17.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(17.0, semibold_family())),
        (
            TextStyle::Small,
            FontId::new(13.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(15.0, FontFamily::Monospace),
        ),
    ]
    .into();
    style.spacing.item_spacing = vec2(10.0, 10.0);
    style.spacing.button_padding = vec2(16.0, 8.0);
    style.spacing.interact_size.y = 34.0;

    let mut v = egui::Visuals::light();
    let tint = |t: f32| c32(mix(WHITE, theme.accent, t));
    v.override_text_color = Some(c32(theme.ink));
    v.selection.bg_fill = c32(theme.accent);
    v.selection.stroke = stroke(1.0, Color32::WHITE);
    v.extreme_bg_color = tint(0.06);
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = Color32::WHITE;
    let round = Rounding::same(12.0);
    for (w, t) in [
        (&mut v.widgets.noninteractive, 0.0),
        (&mut v.widgets.inactive, 0.18),
        (&mut v.widgets.hovered, 0.3),
        (&mut v.widgets.active, 0.45),
        (&mut v.widgets.open, 0.3),
    ] {
        w.rounding = round;
        if t > 0.0 {
            w.bg_fill = tint(t);
            w.weak_bg_fill = tint(t * 0.6);
            w.bg_stroke = stroke(1.0, tint(t + 0.2));
            w.fg_stroke = stroke(2.0, c32(theme.ink));
        }
    }
    v.widgets.noninteractive.bg_stroke = stroke(1.0, tint(0.15));
    v.slider_trailing_fill = true;
    v.handle_shape = egui::style::HandleShape::Circle;
    style.visuals = v;
    ctx.set_style(style);
}

/// Loads Segoe UI fonts from the Windows font folder (falls back to egui's
/// built-in fonts if any file is missing).
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dir =
        std::path::PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()))
            .join("Fonts");
    let mut load = |key: &str, file: &str| -> Option<String> {
        let bytes = std::fs::read(dir.join(file)).ok()?;
        fonts
            .font_data
            .insert(key.to_owned(), FontData::from_owned(bytes));
        Some(key.to_owned())
    };
    let black = load("segoe-black", "seguibl.ttf");
    let semibold = load("segoe-semibold", "seguisb.ttf");
    let regular = load("segoe-regular", "segoeui.ttf");
    let defaults = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    let chain = |first: &[&Option<String>]| -> Vec<String> {
        let mut v: Vec<String> = first.iter().filter_map(|o| (*o).clone()).collect();
        v.extend(defaults.iter().cloned());
        v
    };
    fonts
        .families
        .insert(FontFamily::Proportional, chain(&[&regular]));
    fonts
        .families
        .insert(semibold_family(), chain(&[&semibold, &regular]));
    fonts
        .families
        .insert(heading_family(), chain(&[&black, &semibold, &regular]));
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }

    #[test]
    fn theme_card_titles_are_readable() {
        for id in ThemeId::ALL {
            for hovered in [false, true] {
                let (band, title) = theme_card_title_colors(id.theme(), hovered);
                let cr = contrast_ratio(title, band);
                assert!(cr >= 4.5, "{id:?} hovered={hovered}: {cr}");
            }
        }
    }

    #[test]
    fn rect_inside_needs_the_whole_rect() {
        let outer = r(0.0, 0.0, 100.0, 100.0);
        assert!(rect_inside(r(10.0, 10.0, 90.0, 90.0), outer));
        assert!(rect_inside(outer, outer));
        assert!(!rect_inside(r(10.0, 10.0, 90.0, 101.0), outer));
        assert!(!rect_inside(r(-2.0, 10.0, 50.0, 20.0), outer));
        assert!(!rect_inside(r(500.0, 500.0, 600.0, 600.0), outer));
    }

    fn layout() -> HomeLayout {
        HomeLayout {
            enabled: true,
            ready: true,
            rects: vec![
                ("start", r(100.0, 120.0, 300.0, 180.0), true),
                ("quit", r(100.0, 700.0, 300.0, 740.0), true), // scrolled out of the viewport
                ("card", r(80.0, 20.0, 320.0, 760.0), false),
                ("edge", r(100.0, 90.0, 300.0, 130.0), true), // straddles the viewport top
            ],
            viewport: r(80.0, 100.0, 320.0, 600.0),
        }
    }

    #[test]
    fn screen_rects_are_physical_pixels_in_screen_coordinates() {
        // Scale 1.5, window at (10, 20) on the screen.
        let rects = layout()
            .screen_rects(1.5, (10, 20), (1500.0, 1200.0))
            .unwrap();
        let by = |n: &str| rects.iter().find(|u| u.name == n).unwrap().clone();
        let start = by("start");
        assert_eq!((start.x, start.y, start.w, start.h), (160, 200, 300, 90));
        assert!(start.visible);
        assert!(
            !by("quit").visible,
            "on screen but outside the scroll viewport"
        );
        assert!(by("card").visible, "the card only has to be on screen");
        assert!(!by("edge").visible, "partly outside the viewport");
        assert_eq!(
            start.log_line(),
            "UI name=start x=160 y=200 w=300 h=90 visible=1"
        );
    }

    #[test]
    fn rects_off_screen_are_not_visible_even_without_scroll_clip() {
        let mut l = layout();
        l.rects = vec![("card", r(-50.0, 0.0, 300.0, 500.0), false)];
        assert!(!l.screen_rects(1.0, (0, 0), (1000.0, 800.0)).unwrap()[0].visible);
    }

    #[test]
    fn layout_is_silent_until_ready_and_when_disabled() {
        let mut l = layout();
        l.ready = false;
        assert!(l.screen_rects(1.0, (0, 0), (1000.0, 800.0)).is_none());
        l.ready = true;
        l.enabled = false;
        assert!(l.screen_rects(1.0, (0, 0), (1000.0, 800.0)).is_none());
    }

    #[test]
    fn rect_logger_logs_stable_changes_once() {
        let make = |x: i32| {
            vec![UiRect {
                name: "start",
                x,
                y: 0,
                w: 10,
                h: 10,
                visible: true,
            }]
        };
        let mut log = RectLogger::default();
        let mut logged = Vec::new();
        // Fade-in: not shown yet.
        assert!(log.update(None).is_none());
        // A moving layout is not logged until it settles.
        for x in [1, 2, 3, 4] {
            assert!(log.update(Some(make(x))).is_none());
        }
        for _ in 0..6 {
            if let Some(set) = log.update(Some(make(5))) {
                logged.push(set);
            }
        }
        assert_eq!(logged, vec![make(5)]);
        // A later change (e.g. scrolling) is logged again, once.
        for _ in 0..6 {
            if let Some(set) = log.update(Some(make(9))) {
                logged.push(set);
            }
        }
        assert_eq!(logged, vec![make(5), make(9)]);
        // Leaving Home and coming back logs the full set again.
        assert!(log.update(None).is_none());
        let again: Vec<_> = (0..4).filter_map(|_| log.update(Some(make(9)))).collect();
        assert_eq!(again, vec![make(9)]);
    }
}
