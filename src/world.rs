//! The play simulation: bouncing toys, confetti/sparkle particles, floating
//! letters, and the combo engine. Pure logic (no GPU / Windows types), so it
//! is unit-tested and also driven by the offscreen self-test.
//!
//! * Everything lives in fixed-capacity storage (`MAX_TOYS`, `MAX_PARTICLES`,
//!   `MAX_LETTERS`); nothing allocates per frame.
//! * [`World::update`] clamps the frame time to 0.1 s and integrates with
//!   substeps of at most 1/120 s, so motion speed is the same at any FPS.

use crate::combo::{Combo, ComboHit};
use crate::keymap::{key_x, KeyPress};
use crate::spring::{squash_stretch, Spring};
use crate::theme::{srgb3_to_linear, ThemeId, Toy};
use bytemuck::{Pod, Zeroable};
use glam::{Mat4, Quat, Vec3};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::f32::consts::TAU;

/// Maximum toys alive at once (including ones shrinking out).
pub const MAX_TOYS: usize = 14;
/// Maximum toys not yet shrinking out.
const ACTIVE_TOYS: usize = 12;
/// Particle pool size (confetti + sparkles).
pub const MAX_PARTICLES: usize = 600;
/// Maximum floating letters on screen.
pub const MAX_LETTERS: usize = 6;
/// How long a letter floats (seconds).
pub const LETTER_LIFE: f32 = 1.5;

const SUBSTEP: f32 = 1.0 / 120.0;
const MAX_FRAME_DT: f32 = 0.1;
const GRAVITY: f32 = -20.0;
const MEGA_GRAVITY: f32 = -13.0;
const TOY_LIFETIME: f32 = 30.0;
const EXIT_TIME: f32 = 0.35;
const DEMO_TOYS: usize = 4;
/// Minimum simulated time between two sparkle-trail spawns (about 60/s).
const SPARKLE_MIN_GAP_S: f32 = 0.0165;

/// Per-instance GPU data shared by toys, particles and shadows.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct Instance {
    /// Model matrix (column major).
    pub model: [[f32; 4]; 4],
    /// Linear RGB tint, and `a` = glow amount (toys/particles) or opacity
    /// (shadows).
    pub color: [f32; 4],
}

/// Sound/music cues produced by one press.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressFx {
    /// The toy that appeared (its animal sound should play).
    pub toy: Toy,
    /// Combo state after the press.
    pub combo: ComboHit,
}

#[derive(Debug, Clone)]
struct ToyActor {
    kind: Toy,
    pos: Vec3,
    vel: Vec3,
    yaw: Spring,
    yaw_target: f32,
    scale: Spring,
    squash: Spring,
    age: f32,
    exiting: Option<f32>,
    grounded: bool,
    glow: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ParticleKind {
    Confetti,
    Sparkle,
}

#[derive(Debug, Clone, Copy)]
struct Particle {
    alive: bool,
    kind: ParticleKind,
    pos: Vec3,
    vel: Vec3,
    rot: Vec3,
    spin: Vec3,
    age: f32,
    life: f32,
    size: f32,
    color: [f32; 3],
}

const DEAD_PARTICLE: Particle = Particle {
    alive: false,
    kind: ParticleKind::Confetti,
    pos: Vec3::ZERO,
    vel: Vec3::ZERO,
    rot: Vec3::ZERO,
    spin: Vec3::ZERO,
    age: 0.0,
    life: 1.0,
    size: 1.0,
    color: [1.0; 3],
};

/// A big floating letter/digit (drawn by the UI layer).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Letter {
    /// Uppercase character to draw.
    pub ch: char,
    /// Horizontal screen position 0..1.
    pub x: f32,
    /// Seconds since it appeared.
    pub age: f32,
    /// Theme color (sRGB).
    pub color: [f32; 3],
    /// Small random tilt (radians).
    pub tilt: f32,
    /// Vertical lane (0..LETTER_LANES) so neighbouring letters don't stack.
    pub lane: u8,
}

/// Number of vertical lanes for floating letters.
pub const LETTER_LANES: usize = 3;
/// Letters closer than this (screen fraction) in the same lane collide.
const LETTER_MIN_DX: f32 = 0.09;
/// Toy radius margin (world units) kept inside the visible edge. Measured from
/// the loaded models: the widest horizontal reach is the heart (1.14, rotating
/// with yaw), times the pop overshoot (spring peaks at 1.25) and squash/lean
/// slack, plus perspective. The edge test shows toys peak at NDC |x| 0.97.
const TOY_EDGE_MARGIN: f32 = 2.2;

/// The whole play world.
pub struct World {
    theme: ThemeId,
    toys: Vec<ToyActor>,
    particles: Vec<Particle>,
    particle_cursor: usize,
    letters: [Option<Letter>; MAX_LETTERS],
    combo: Combo,
    rng: StdRng,
    half_width: f32,
    demo: bool,
    demo_timer: f32,
    mega_timer: f32,
    last_toy: Option<Toy>,
    last_sparkle: Vec3,
    /// Simulated seconds since creation (advanced by `update`).
    clock: f32,
    last_sparkle_time: f32,
}

impl World {
    /// A new empty world. `seed` makes the randomness reproducible.
    pub fn new(theme: ThemeId, seed: u64) -> Self {
        Self {
            theme,
            toys: Vec::with_capacity(MAX_TOYS + 1),
            particles: vec![DEAD_PARTICLE; MAX_PARTICLES],
            particle_cursor: 0,
            letters: [None; MAX_LETTERS],
            combo: Combo::default(),
            rng: StdRng::seed_from_u64(seed),
            half_width: 6.5,
            demo: false,
            demo_timer: 0.0,
            mega_timer: 0.0,
            last_toy: None,
            last_sparkle: Vec3::splat(1e6),
            clock: 0.0,
            last_sparkle_time: f32::NEG_INFINITY,
        }
    }

    /// Switches theme; existing toys of the other theme shrink out.
    pub fn set_theme(&mut self, theme: ThemeId) {
        if theme == self.theme {
            return;
        }
        self.theme = theme;
        let toys = theme.theme().toys;
        for t in &mut self.toys {
            if !toys.contains(&t.kind) && t.exiting.is_none() {
                t.exiting = Some(0.0);
            }
        }
    }

    /// Sets the visible half-width of the floor (from the camera).
    pub fn set_half_width(&mut self, hw: f32) {
        self.half_width = hw.max(1.0);
    }

    /// Largest |x| at which a toy at depth `z` is still fully visible.
    fn max_x_at(&self, z: f32) -> f32 {
        (self.half_width * crate::camera::width_scale_at(z) - TOY_EDGE_MARGIN).max(0.5)
    }

    /// Demo mode: a few idle toys bounce around behind the settings card.
    pub fn set_demo(&mut self, demo: bool) {
        self.demo = demo;
        self.demo_timer = 0.0;
    }

    /// Removes all toys, particles and letters.
    pub fn clear(&mut self) {
        self.toys.clear();
        for p in &mut self.particles {
            p.alive = false;
        }
        self.letters = [None; MAX_LETTERS];
    }

    /// A key press while playing: spawns a toy above the key's position,
    /// confetti, and (if `show_letters`) the key's letter.
    pub fn press_key(&mut self, key: KeyPress, show_letters: bool) -> PressFx {
        let frac = key_x(key.vk);
        let z = self.rng.gen_range(-1.6..1.0);
        let x = (frac * 2.0 - 1.0) * self.max_x_at(z);
        if show_letters {
            if let Some(ch) = key.ch {
                self.spawn_letter(ch.to_ascii_uppercase(), 0.06 + 0.88 * frac);
            }
        }
        self.press_at(Vec3::new(x, 0.0, z))
    }

    /// A press at a floor position (mouse click or key).
    pub fn press_at(&mut self, at: Vec3) -> PressFx {
        let hit = self.combo.press();
        let kind = self.pick_toy();
        self.hop_others(0.25 + hit.heat * 0.5);
        self.spawn_toy(kind, at.x, at.z, hit.heat);
        let burst = 14 + (hit.heat * 26.0) as usize;
        self.confetti_burst(Vec3::new(at.x, 0.9, at.z), burst, 1.0 + hit.heat * 0.6);
        if hit.mega {
            self.mega();
        }
        PressFx {
            toy: kind,
            combo: hit,
        }
    }

    /// Sparkle trail for mouse movement (rate-limited by distance and by
    /// simulated time, so a flood of mouse events cannot flush live
    /// particles).
    pub fn sparkle_trail(&mut self, at: Vec3) {
        if at.distance(self.last_sparkle) < 0.25
            || self.clock - self.last_sparkle_time < SPARKLE_MIN_GAP_S
        {
            return;
        }
        self.last_sparkle = at;
        self.last_sparkle_time = self.clock;
        for _ in 0..2 {
            let vel = Vec3::new(
                self.rng.gen_range(-0.6..0.6),
                self.rng.gen_range(0.2..1.2),
                0.0,
            );
            self.spawn_particle(ParticleKind::Sparkle, at, vel, 0.6, 1.0);
        }
    }

    /// Small sparkle burst (mouse wheel).
    pub fn sparkle_burst(&mut self, at: Vec3) {
        for _ in 0..12 {
            let a = self.rng.gen_range(0.0..TAU);
            let vel = Vec3::new(
                a.cos() * 2.5,
                a.sin() * 2.5 + 1.0,
                self.rng.gen_range(-0.5..0.5),
            );
            self.spawn_particle(ParticleKind::Sparkle, at, vel, 0.8, 1.3);
        }
    }

    fn pick_toy(&mut self) -> Toy {
        let toys = self.theme.theme().toys;
        if toys.is_empty() {
            return Toy::ALL[0];
        }
        // Never repeat the previous toy (unless the theme has only one).
        let candidates = toys.iter().filter(|&&t| Some(t) != self.last_toy).count();
        let t = if candidates == 0 {
            toys[0]
        } else {
            let n = self.rng.gen_range(0..candidates);
            toys.iter()
                .copied()
                .filter(|&t| Some(t) != self.last_toy)
                .nth(n)
                .unwrap_or(toys[0])
        };
        self.last_toy = Some(t);
        t
    }

    fn hop_others(&mut self, strength: f32) {
        for t in &mut self.toys {
            if t.grounded && t.exiting.is_none() {
                t.vel.y = 2.5 + strength * 2.5;
                t.grounded = false;
                t.squash.v += 2.5;
            }
        }
    }

    fn spawn_toy(&mut self, kind: Toy, x: f32, z: f32, heat: f32) {
        // Oldest toys start shrinking out once too many are active.
        let mut active = self.toys.iter().filter(|t| t.exiting.is_none()).count();
        for t in &mut self.toys {
            if active < ACTIVE_TOYS {
                break;
            }
            if t.exiting.is_none() {
                t.exiting = Some(0.0);
                active -= 1;
            }
        }
        // Hard cap: drop the oldest shrinking toy immediately.
        while self.toys.len() >= MAX_TOYS {
            let idx = self
                .toys
                .iter()
                .position(|t| t.exiting.is_some())
                .unwrap_or(0);
            self.toys.remove(idx);
        }
        let z = z.clamp(crate::camera::Z_RANGE.0, crate::camera::Z_RANGE.1);
        let hw = self.max_x_at(z);
        let yaw_target = self.rng.gen_range(-0.35..0.35);
        let turns = if self.rng.gen_bool(0.5) { TAU } else { -TAU };
        self.toys.push(ToyActor {
            kind,
            pos: Vec3::new(x.clamp(-hw, hw), 0.0, z),
            vel: Vec3::new(self.rng.gen_range(-0.8..0.8), 6.0 + heat * 2.0, 0.0),
            yaw: Spring::at(yaw_target - turns),
            yaw_target,
            scale: Spring { x: 0.05, v: 6.0 },
            squash: Spring { x: 0.0, v: 4.0 },
            age: 0.0,
            exiting: None,
            grounded: false,
            glow: 0.6,
        });
    }

    fn mega(&mut self) {
        self.mega_timer = 3.5;
        // A ring of toys bursting out across the floor.
        let toys = self.theme.theme().toys;
        if toys.is_empty() {
            return;
        }
        let start = self.rng.gen_range(0..toys.len());
        for i in 0..6 {
            let a = i as f32 / 6.0 * TAU;
            let x = a.cos() * self.half_width * 0.6;
            let z = -0.4 + a.sin() * 1.4;
            self.spawn_toy(toys[(start + i) % toys.len()], x, z, 1.0);
        }
        // Confetti shower from the top of the screen.
        for _ in 0..160 {
            let pos = Vec3::new(
                self.rng.gen_range(-self.half_width..self.half_width),
                self.rng.gen_range(4.5..7.5),
                self.rng.gen_range(-2.5..1.5),
            );
            let vel = Vec3::new(
                self.rng.gen_range(-1.0..1.0),
                self.rng.gen_range(-2.0..0.5),
                0.0,
            );
            let life = self.rng.gen_range(2.2..3.2);
            self.spawn_particle(ParticleKind::Confetti, pos, vel, life, 1.2);
        }
        self.confetti_burst(Vec3::new(0.0, 1.5, 0.0), 60, 1.8);
    }

    fn confetti_burst(&mut self, at: Vec3, count: usize, power: f32) {
        for _ in 0..count {
            let a = self.rng.gen_range(0.0..TAU);
            let r = self.rng.gen_range(1.0..4.5) * power;
            let vel = Vec3::new(
                a.cos() * r,
                self.rng.gen_range(4.0..9.0) * power,
                a.sin() * r * 0.5,
            );
            let life = self.rng.gen_range(1.1..1.9);
            self.spawn_particle(ParticleKind::Confetti, at, vel, life, 1.0);
        }
    }

    fn spawn_particle(&mut self, kind: ParticleKind, pos: Vec3, vel: Vec3, life: f32, size: f32) {
        let palette = self.theme.theme().palette;
        let color = srgb3_to_linear(palette[self.rng.gen_range(0..palette.len())]);
        let spin = Vec3::new(
            self.rng.gen_range(-9.0..9.0),
            self.rng.gen_range(-9.0..9.0),
            self.rng.gen_range(-9.0..9.0),
        );
        let rot = Vec3::new(
            self.rng.gen_range(0.0..TAU),
            self.rng.gen_range(0.0..TAU),
            0.0,
        );
        let p = &mut self.particles[self.particle_cursor];
        *p = Particle {
            alive: true,
            kind,
            pos,
            vel,
            rot,
            spin,
            age: 0.0,
            life,
            size,
            color,
        };
        self.particle_cursor = (self.particle_cursor + 1) % MAX_PARTICLES;
    }

    fn spawn_letter(&mut self, ch: char, x: f32) {
        // Only colors that stand out against the backdrop (WCAG >= 3:1).
        let colors = self.theme.theme().letter_colors();
        let color = colors[self.rng.gen_range(0..colors.len())];
        let x = x.clamp(0.08, 0.92);
        // Pick the lane with the fewest recent letters close by (none if possible).
        let mut best = (usize::MAX, 0u8);
        for lane in 0..LETTER_LANES as u8 {
            let crowd = self
                .letters
                .iter()
                .flatten()
                .filter(|l| {
                    l.lane == lane && (l.x - x).abs() < LETTER_MIN_DX && l.age < 0.7 * LETTER_LIFE
                })
                .count();
            if crowd < best.0 {
                best = (crowd, lane);
            }
        }
        let letter = Letter {
            ch,
            x,
            age: 0.0,
            color,
            tilt: self.rng.gen_range(-0.25..0.25),
            lane: best.1,
        };
        // Free slot, else replace the oldest.
        let slot = self
            .letters
            .iter()
            .position(|l| l.is_none())
            .unwrap_or_else(|| {
                let mut oldest = 0;
                for (i, l) in self.letters.iter().enumerate() {
                    if let (Some(l), Some(o)) = (l, &self.letters[oldest]) {
                        if l.age > o.age {
                            oldest = i;
                        }
                    }
                }
                oldest
            });
        self.letters[slot] = Some(letter);
    }

    /// Advances the simulation by a frame time `dt` (clamped to 0.1 s and
    /// integrated in substeps of at most 1/120 s).
    pub fn update(&mut self, dt: f32) {
        let dt = if dt.is_nan() {
            0.0
        } else {
            dt.clamp(0.0, MAX_FRAME_DT)
        };
        if dt <= 0.0 {
            return;
        }
        self.clock += dt;
        self.combo.update(dt);
        self.mega_timer = (self.mega_timer - dt).max(0.0);
        for l in self.letters.iter_mut() {
            if let Some(letter) = l {
                letter.age += dt;
                if letter.age >= LETTER_LIFE {
                    *l = None;
                }
            }
        }
        if self.demo {
            self.update_demo(dt);
        }
        let steps = (dt / SUBSTEP).ceil().max(1.0) as usize;
        let h = dt / steps as f32;
        for _ in 0..steps {
            self.step(h);
        }
        self.toys
            .retain(|t| t.exiting.map_or(true, |e| e < EXIT_TIME));
    }

    fn update_demo(&mut self, dt: f32) {
        self.demo_timer -= dt;
        if self.demo_timer > 0.0 {
            return;
        }
        self.demo_timer = self.rng.gen_range(0.9..1.6);
        let active = self.toys.iter().filter(|t| t.exiting.is_none()).count();
        if active < DEMO_TOYS {
            let kind = self.pick_toy();
            let x = self.rng.gen_range(-0.8..0.8) * self.half_width;
            let z = self.rng.gen_range(-2.2..-0.8);
            self.spawn_toy(kind, x, z, 0.0);
            self.confetti_burst(Vec3::new(x, 0.9, z), 10, 0.8);
        } else if !self.toys.is_empty() {
            let i = self.rng.gen_range(0..self.toys.len());
            let t = &mut self.toys[i];
            if t.grounded {
                t.vel.y = 6.0;
                t.grounded = false;
                t.squash.v += 3.0;
                t.yaw.x = t.yaw_target - TAU;
            }
        }
    }

    fn step(&mut self, h: f32) {
        let g = if self.mega_timer > 0.0 {
            MEGA_GRAVITY
        } else {
            GRAVITY
        };
        // Gentle push apart so toys don't sit inside each other.
        let n = self.toys.len();
        for i in 0..n {
            for j in (i + 1)..n {
                let d = self.toys[j].pos - self.toys[i].pos;
                let dist2 = d.x * d.x + d.z * d.z;
                if dist2 < 1.6 * 1.6 && dist2 > 1e-6 {
                    let dist = dist2.sqrt();
                    let push = (1.6 - dist) * 2.0 * h;
                    let dir = Vec3::new(d.x / dist, 0.0, d.z / dist);
                    self.toys[i].pos -= dir * push;
                    self.toys[j].pos += dir * push;
                }
            }
        }
        let (half_width, edge) = (self.half_width, TOY_EDGE_MARGIN);
        for t in &mut self.toys {
            let hw = (half_width * crate::camera::width_scale_at(t.pos.z) - edge).max(0.5);
            t.age += h;
            if t.age > TOY_LIFETIME && t.exiting.is_none() {
                t.exiting = Some(0.0);
            }
            if let Some(e) = t.exiting.as_mut() {
                *e += h;
            }
            if !t.grounded {
                t.vel.y += g * h;
            }
            t.pos += t.vel * h;
            if t.pos.y <= 0.0 && t.vel.y < 0.0 {
                t.pos.y = 0.0;
                let impact = -t.vel.y;
                t.squash.v -= (impact * 0.55).min(6.0);
                if impact > 3.0 {
                    t.vel.y = impact * 0.38;
                } else {
                    t.vel.y = 0.0;
                    t.grounded = true;
                }
            }
            if t.grounded {
                let f = (-6.0 * h).exp();
                t.vel.x *= f;
                t.vel.z *= f;
            }
            if t.pos.x.abs() > hw {
                t.pos.x = t.pos.x.clamp(-hw, hw);
                t.vel.x = -t.vel.x * 0.5;
            }
            t.pos.z = t
                .pos
                .z
                .clamp(crate::camera::Z_RANGE.0, crate::camera::Z_RANGE.1);
            t.yaw.step(h, t.yaw_target, 40.0, 9.0);
            let scale_target = if t.exiting.is_some() { 0.0 } else { 1.0 };
            t.scale.step(h, scale_target, 260.0, 13.0);
            t.squash.step(h, 0.0, 300.0, 11.0);
            t.glow = (t.glow - h * 2.5).max(0.0);
        }
        for p in &mut self.particles {
            if !p.alive {
                continue;
            }
            p.age += h;
            if p.age >= p.life {
                p.alive = false;
                continue;
            }
            match p.kind {
                ParticleKind::Confetti => {
                    p.vel.y += g * 0.55 * h;
                    p.vel *= 1.0 - 1.4 * h;
                    if p.pos.y < 0.04 && p.vel.y < 0.0 {
                        p.pos.y = 0.04;
                        p.vel.y = -p.vel.y * 0.3;
                        p.vel.x *= 0.6;
                        p.vel.z *= 0.6;
                    }
                }
                ParticleKind::Sparkle => {
                    p.vel *= 1.0 - 2.5 * h;
                    p.vel.y += 1.2 * h;
                }
            }
            p.pos += p.vel * h;
            p.rot += p.spin * h;
        }
    }

    /// Writes GPU instances into the provided (cleared, reused) vectors:
    /// one entry per toy (with its model), one shadow per toy, and one
    /// instance per live particle.
    pub fn fill_instances(
        &self,
        toys: &mut Vec<(Toy, Instance)>,
        shadows: &mut Vec<Instance>,
        particles: &mut Vec<Instance>,
    ) {
        toys.clear();
        shadows.clear();
        particles.clear();
        for t in &self.toys {
            let s = t.scale.x.max(0.0);
            if s < 0.002 {
                continue;
            }
            let (side, up) = squash_stretch(t.squash.x);
            let lean = (-t.vel.x * 0.04).clamp(-0.3, 0.3);
            let model = Mat4::from_translation(t.pos)
                * Mat4::from_quat(Quat::from_rotation_z(lean) * Quat::from_rotation_y(t.yaw.x))
                * Mat4::from_scale(Vec3::new(side * s, up * s, side * s));
            toys.push((
                t.kind,
                Instance {
                    model: model.to_cols_array_2d(),
                    color: [1.0, 1.0, 1.0, t.glow],
                },
            ));

            let height = t.pos.y;
            let r = 0.85 * s * (1.0 + height * 0.12) * side;
            let shadow = Mat4::from_translation(Vec3::new(t.pos.x, 0.002, t.pos.z))
                * Mat4::from_scale(Vec3::new(r, 1.0, r * 0.8));
            let alpha = 0.38 * s.min(1.0) / (1.0 + height * 0.35);
            shadows.push(Instance {
                model: shadow.to_cols_array_2d(),
                color: [0.0, 0.0, 0.0, alpha],
            });
        }
        for p in &self.particles {
            if !p.alive {
                continue;
            }
            let t = p.age / p.life;
            let (size, glow) = match p.kind {
                ParticleKind::Confetti => (p.size * (1.0 - t * t).max(0.0), 0.15),
                ParticleKind::Sparkle => (
                    p.size * (1.0 - t) * (0.75 + 0.25 * (p.age * 30.0).sin()),
                    0.85,
                ),
            };
            if size <= 0.01 {
                continue;
            }
            let model = Mat4::from_scale_rotation_translation(
                Vec3::new(size, size, size * 0.35),
                Quat::from_euler(glam::EulerRot::XYZ, p.rot.x, p.rot.y, p.rot.z),
                p.pos,
            );
            particles.push(Instance {
                model: model.to_cols_array_2d(),
                color: [p.color[0], p.color[1], p.color[2], glow],
            });
        }
    }

    /// Live letters.
    pub fn letters(&self) -> impl Iterator<Item = &Letter> {
        self.letters.iter().flatten()
    }

    /// Number of toys alive (including shrinking ones).
    pub fn toy_count(&self) -> usize {
        self.toys.len()
    }

    /// Number of live particles.
    pub fn particle_count(&self) -> usize {
        self.particles.iter().filter(|p| p.alive).count()
    }

    /// Number of letters on screen.
    pub fn letter_count(&self) -> usize {
        self.letters.iter().flatten().count()
    }

    /// The toy kinds currently alive.
    #[cfg(test)]
    pub fn toy_kinds(&self) -> impl Iterator<Item = Toy> + '_ {
        self.toys.iter().map(|t| t.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::KeyPress;

    fn smash(world: &mut World, presses: usize, dt: f32) -> usize {
        let keys = [
            0x41u32, 0x51, 0x5A, 0x50, 0x4C, 0x31, 0x30, 0x20, 0x0D, 0x65,
        ];
        let mut megas = 0;
        for i in 0..presses {
            let fx = world.press_key(KeyPress::plain(keys[i % keys.len()]), true);
            if fx.combo.mega {
                megas += 1;
            }
            world.update(dt);
            assert!(world.toy_count() <= MAX_TOYS);
            assert!(world.particle_count() <= MAX_PARTICLES);
            assert!(world.letter_count() <= MAX_LETTERS);
        }
        megas
    }

    #[test]
    fn caps_hold_after_1000_rapid_presses() {
        let mut w = World::new(ThemeId::Girly, 1);
        let megas = smash(&mut w, 1000, 0.016);
        assert_eq!(megas, 1000 / 12);
        assert!(w.toy_count() > 0);
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
        w.fill_instances(&mut a, &mut b, &mut c);
        assert!(a.len() <= MAX_TOYS && c.len() <= MAX_PARTICLES);
    }

    #[test]
    fn caps_hold_with_many_presses_per_frame() {
        let mut w = World::new(ThemeId::Boys, 2);
        for _ in 0..1000 {
            w.press_at(Vec3::ZERO);
            w.sparkle_burst(Vec3::ONE);
        }
        assert!(w.toy_count() <= MAX_TOYS);
        assert!(w.particle_count() <= MAX_PARTICLES);
    }

    #[test]
    fn models_follow_theme() {
        for theme in ThemeId::ALL {
            let mut w = World::new(theme, 3);
            for i in 0..200 {
                let fx = w.press_key(KeyPress::plain(0x41 + (i % 26)), false);
                assert!(theme.theme().toys.contains(&fx.toy));
                w.update(0.05);
            }
            assert!(w.toy_kinds().all(|k| theme.theme().toys.contains(&k)));
        }
    }

    #[test]
    fn theme_switch_retires_old_toys() {
        let mut w = World::new(ThemeId::Girly, 4);
        for _ in 0..5 {
            w.press_at(Vec3::ZERO);
        }
        w.set_theme(ThemeId::Boys);
        for _ in 0..60 {
            w.update(0.016);
        }
        assert_eq!(w.toy_count(), 0);
    }

    #[test]
    fn letters_only_when_enabled() {
        let mut w = World::new(ThemeId::Girly, 5);
        w.press_key(KeyPress::plain(0x41), false);
        assert_eq!(w.letter_count(), 0);
        w.press_key(KeyPress::plain(0x41), true);
        assert_eq!(w.letters().next().unwrap().ch, 'A');
        w.press_key(KeyPress::plain(0x20), true); // space: no letter
        assert_eq!(w.letter_count(), 1);
        for _ in 0..20 {
            w.update(0.1);
        }
        assert_eq!(w.letter_count(), 0);
    }

    #[test]
    fn letter_colors_have_contrast_against_backdrop() {
        use crate::theme::{contrast_ratio, LETTER_MIN_CONTRAST};
        for theme in ThemeId::ALL {
            let mut w = World::new(theme, 31);
            let mut seen = std::collections::HashSet::new();
            for i in 0..400 {
                w.press_key(KeyPress::plain(0x41 + (i % 26)), true);
                for l in w.letters() {
                    seen.insert(l.color.map(f32::to_bits));
                    for b in theme.theme().letter_backdrops() {
                        let cr = contrast_ratio(l.color, b);
                        assert!(
                            cr >= LETTER_MIN_CONTRAST,
                            "{theme:?} letter {:?} on {b:?}: {cr}",
                            l.color
                        );
                    }
                }
                w.update(0.05);
            }
            assert!(
                seen.len() >= 3,
                "{theme:?} letters should keep some color variety"
            );
        }
    }

    #[test]
    fn left_key_spawns_left() {
        let mut w = World::new(ThemeId::Girly, 6);
        w.press_key(KeyPress::plain(0x51), false); // Q
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
        w.fill_instances(&mut a, &mut b, &mut c);
        assert!(a[0].1.model[3][0] < -2.0);
    }

    #[test]
    fn rapid_adjacent_letters_do_not_collide() {
        let mut w = World::new(ThemeId::Girly, 21);
        for vk in [0x51u32, 0x57, 0x45, 0x52, 0x54, 0x59] {
            w.press_key(KeyPress::plain(vk), true);
            w.update(0.02);
        }
        let ls: Vec<&Letter> = w.letters().collect();
        assert_eq!(ls.len(), 6);
        for (i, a) in ls.iter().enumerate() {
            for b in &ls[i + 1..] {
                assert!(
                    a.lane != b.lane || (a.x - b.x).abs() >= LETTER_MIN_DX,
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn toys_stay_inside_visible_width() {
        let mut w = World::new(ThemeId::Girly, 22);
        let cam = crate::camera::Camera::new(1920, 1080);
        w.set_half_width(cam.ground_half_width());
        for vk in [0x51u32, 0x50, 0x41, 0x4C, 0x31, 0x30] {
            w.press_key(KeyPress::plain(vk), false);
        }
        for _ in 0..120 {
            w.update(1.0 / 60.0);
        }
        for t in &w.toys {
            let vis = cam.ground_half_width() * crate::camera::width_scale_at(t.pos.z);
            assert!(t.pos.x.abs() + 0.8 < vis, "x={} vis={vis}", t.pos.x);
        }
    }

    /// Bounding sphere (model-space center, radius) of every toy, around the
    /// middle of its height.
    fn toy_spheres() -> Vec<(Toy, Vec3, f32)> {
        Toy::ALL
            .iter()
            .map(|&toy| {
                let m = crate::model::load_glb(crate::assets::model_glb(toy)).unwrap();
                let top = m.vertices.iter().map(|v| v.pos[1]).fold(0.0f32, f32::max);
                let c = Vec3::new(0.0, top * 0.5, 0.0);
                let r = m
                    .vertices
                    .iter()
                    .map(|v| (Vec3::from(v.pos) - c).length())
                    .fold(0.0f32, f32::max);
                (toy, c, r)
            })
            .collect()
    }

    /// Largest NDC |x| reached by the projection of a sphere (exact silhouette
    /// of the sphere seen from the camera).
    fn sphere_ndc_x_extent(cam: &crate::camera::Camera, center: Vec3, r: f32, tan_x: f32) -> f32 {
        let clip = cam.view_proj() * center.extend(1.0);
        let (xv, depth) = (clip.x * tan_x, clip.w);
        let d = (xv * xv + depth * depth).sqrt();
        assert!(d > r, "camera inside a toy");
        let a = xv.atan2(depth);
        let half = (r / d).asin();
        let (lo, hi) = ((a - half).tan() / tan_x, (a + half).tan() / tan_x);
        lo.abs().max(hi.abs())
    }

    #[test]
    fn toys_never_leave_the_screen_at_the_edges() {
        let spheres = toy_spheres();
        // Left-most (`, Esc, Tab, LCtrl) and right-most (Backspace, Enter,
        // RCtrl, Right arrow) keys.
        let left = [0xC0u32, 0x1B, 0x09, 0xA2];
        let right = [0x08u32, 0x0D, 0xA3, 0x27];
        for (w, h) in [(1920u32, 1080u32), (1024, 768)] {
            let cam = crate::camera::Camera::new(w, h);
            let target = cam.screen_to_world(0.5, 0.5);
            let tan_x = cam.ground_half_width() / (target - cam.eye()).length();
            for theme in ThemeId::ALL {
                let mut world = World::new(theme, 99);
                world.set_half_width(cam.ground_half_width());
                let (mut toys, mut shadows, mut particles) = (Vec::new(), Vec::new(), Vec::new());
                let mut worst = 0.0f32;
                let dt = 1.0 / 60.0;
                for frame in 0..180 {
                    if frame % 3 == 0 {
                        let k = frame / 3;
                        let vk = if k % 2 == 0 {
                            left[(k / 2) % 4]
                        } else {
                            right[(k / 2) % 4]
                        };
                        world.press_key(KeyPress::plain(vk), false);
                    }
                    world.update(dt);
                    world.fill_instances(&mut toys, &mut shadows, &mut particles);
                    for (toy, inst) in &toys {
                        let (_, c, r) = spheres.iter().find(|(t, _, _)| t == toy).unwrap();
                        let model = Mat4::from_cols_array_2d(&inst.model);
                        let scale = model
                            .x_axis
                            .truncate()
                            .length()
                            .max(model.y_axis.truncate().length())
                            .max(model.z_axis.truncate().length());
                        let ext =
                            sphere_ndc_x_extent(&cam, model.transform_point3(*c), r * scale, tan_x);
                        worst = worst.max(ext);
                        assert!(
                            ext <= 1.0,
                            "{toy:?} {theme:?} {w}x{h} frame {frame}: NDC |x| reaches {ext}"
                        );
                    }
                }
                println!("{theme:?} {w}x{h}: worst NDC |x| = {worst:.3}");
            }
        }
    }

    #[test]
    fn speed_independent_of_frame_rate() {
        let run = |dt: f32| {
            let mut w = World::new(ThemeId::Boys, 7);
            w.press_at(Vec3::ZERO);
            let frames = (0.5 / dt).round() as usize;
            for _ in 0..frames {
                w.update(dt);
            }
            w.toys[0].pos.y
        };
        let fast = run(1.0 / 120.0);
        let slow = run(1.0 / 20.0);
        assert!((fast - slow).abs() < 0.05, "{fast} vs {slow}");
    }

    #[test]
    fn toys_settle_on_floor() {
        let mut w = World::new(ThemeId::Girly, 8);
        w.press_at(Vec3::ZERO);
        for _ in 0..300 {
            w.update(1.0 / 60.0);
        }
        assert!(w.toys[0].grounded);
        assert!(w.toys[0].pos.y.abs() < 1e-3);
    }

    #[test]
    fn sparkle_trail_is_rate_limited_in_time() {
        let mut w = World::new(ThemeId::Girly, 10);
        // 1000 Hz mouse events moving far every time: distance never limits.
        let mut spawns = 0;
        for i in 0..1000 {
            let before = w.particle_count();
            w.sparkle_trail(Vec3::new(i as f32, 0.0, 0.0));
            if w.particle_count() > before {
                spawns += 1;
            }
            w.update(0.001);
        }
        // One simulated second: at most ~60 spawns (plus the first one).
        assert!(spawns >= 1 && spawns <= 61, "{spawns}");
        // And it still works at a normal 60 fps pace.
        let mut w = World::new(ThemeId::Girly, 11);
        let mut spawns = 0;
        for i in 0..60 {
            let before = w.particle_count();
            w.sparkle_trail(Vec3::new(i as f32, 0.0, 0.0));
            if w.particle_count() > before {
                spawns += 1;
            }
            w.update(1.0 / 60.0);
        }
        assert!(spawns >= 55, "{spawns}");
    }

    #[test]
    fn nan_dt_is_ignored() {
        let mut w = World::new(ThemeId::Boys, 12);
        w.press_at(Vec3::ZERO);
        w.update(f32::NAN);
        w.update(0.016);
        let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
        w.fill_instances(&mut a, &mut b, &mut c);
        assert!(a
            .iter()
            .all(|(_, i)| i.model.iter().flatten().all(|v| v.is_finite())));
    }

    #[test]
    fn pick_toy_never_repeats_and_never_hangs() {
        let mut w = World::new(ThemeId::Girly, 13);
        let mut last = None;
        for _ in 0..100 {
            let t = w.pick_toy();
            assert_ne!(Some(t), last);
            last = Some(t);
        }
    }

    #[test]
    fn demo_mode_spawns_a_few_toys() {
        let mut w = World::new(ThemeId::Girly, 9);
        w.set_demo(true);
        for _ in 0..600 {
            w.update(1.0 / 60.0);
        }
        assert!(w.toy_count() >= 2 && w.toy_count() <= DEMO_TOYS + 1);
    }
}
