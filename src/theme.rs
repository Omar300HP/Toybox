//! Themes (Girly / Boys): colors, the toys that belong to each theme, and the
//! sound each toy makes.
//!
//! All colors here are sRGB values (`[r, g, b]` in 0..1) as written in the
//! design spec. The renderer converts the lighting colors to linear itself.

use serde::{Deserialize, Serialize};

/// Converts a `0xRRGGBB` hex value to sRGB floats in 0..1.
pub const fn hex(rgb: u32) -> [f32; 3] {
    [
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
    ]
}

/// Converts one sRGB channel to linear light.
pub fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Converts an sRGB color to linear light.
pub fn srgb3_to_linear(c: [f32; 3]) -> [f32; 3] {
    [
        srgb_to_linear(c[0]),
        srgb_to_linear(c[1]),
        srgb_to_linear(c[2]),
    ]
}

/// WCAG relative luminance of an sRGB color.
pub fn relative_luminance(c: [f32; 3]) -> f32 {
    let l = srgb3_to_linear(c);
    0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2]
}

/// WCAG contrast ratio (1..21) between two sRGB colors.
pub fn contrast_ratio(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Minimum contrast ratio floating letters need against the backdrop.
pub const LETTER_MIN_CONTRAST: f32 = 3.0;

/// Letters are never less saturated than this (HSL).
const LETTER_MIN_SAT: f32 = 0.6;

/// Letters are never darkened below this HSL lightness (stays vivid, not muddy).
const LETTER_MIN_LIGHTNESS: f32 = 0.2;

/// Converts sRGB (0..1) to HSL: hue in degrees 0..360, saturation and lightness 0..1.
pub fn rgb_to_hsl(c: [f32; 3]) -> (f32, f32, f32) {
    let (r, g, b) = (c[0], c[1], c[2]);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, s, l)
}

/// Converts HSL (hue in degrees) to sRGB (0..1).
pub fn hsl_to_rgb(h: f32, s: f32, l: f32) -> [f32; 3] {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h.rem_euclid(360.0) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    [r + m, g + m, b + m]
}

/// The two selectable play themes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum ThemeId {
    /// Pink / lavender pastel theme.
    #[default]
    Girly,
    /// Sky / ocean theme.
    Boys,
}

impl From<String> for ThemeId {
    /// Lenient parse used by the config file: anything but "boys" is Girly.
    fn from(s: String) -> Self {
        if s.trim().eq_ignore_ascii_case("boys") {
            ThemeId::Boys
        } else {
            ThemeId::Girly
        }
    }
}

impl From<ThemeId> for String {
    fn from(t: ThemeId) -> String {
        t.key().to_string()
    }
}

impl ThemeId {
    /// Both themes, in display order.
    pub const ALL: [ThemeId; 2] = [ThemeId::Girly, ThemeId::Boys];

    /// Stable lowercase key used in the config file and file names.
    pub fn key(self) -> &'static str {
        match self {
            ThemeId::Girly => "girly",
            ThemeId::Boys => "boys",
        }
    }

    /// Human-readable name for the settings screen.
    pub fn display_name(self) -> &'static str {
        match self {
            ThemeId::Girly => "Girly",
            ThemeId::Boys => "Boys",
        }
    }

    /// The full color/toy description of this theme.
    pub fn theme(self) -> &'static Theme {
        match self {
            ThemeId::Girly => &GIRLY,
            ThemeId::Boys => &BOYS,
        }
    }
}

/// Everything that visually distinguishes a theme.
#[derive(Debug)]
pub struct Theme {
    /// Background gradient, top of the screen (sRGB).
    pub bg_top: [f32; 3],
    /// Background gradient, bottom of the screen (sRGB).
    pub bg_bottom: [f32; 3],
    /// Main accent (buttons, highlights) (sRGB).
    pub accent: [f32; 3],
    /// Secondary accent (sRGB).
    pub secondary: [f32; 3],
    /// Dark text color for the UI (sRGB).
    pub ink: [f32; 3],
    /// Colors used for confetti, sparkles and the big letters (sRGB).
    pub palette: &'static [[f32; 3]],
    /// Lighting and backdrop parameters (cross-faded on theme change).
    pub look: SceneLook,
    /// The eight toys of this theme.
    pub toys: [Toy; 8],
}

impl Theme {
    /// The colors a floating letter is seen against: both ends of the
    /// background gradient and the sky light.
    pub fn letter_backdrops(&self) -> [[f32; 3]; 3] {
        [self.bg_top, self.bg_bottom, self.look.sky]
    }

    /// Colors floating letters may use: each palette color (white excluded,
    /// letters get a white outline) that has at least [`LETTER_MIN_CONTRAST`]
    /// against every backdrop. A color that is too light is darkened towards
    /// the theme ink until it passes, so each theme keeps its hues. Never
    /// empty (falls back to accent / ink).
    pub fn letter_colors(&self) -> Vec<[f32; 3]> {
        let ok = |c: [f32; 3]| {
            self.letter_backdrops()
                .iter()
                .all(|&b| contrast_ratio(c, b) >= LETTER_MIN_CONTRAST)
        };
        let mut out: Vec<[f32; 3]> = Vec::new();
        for &c in self.palette.iter().filter(|&&c| c != [1.0, 1.0, 1.0]) {
            // Darken by lowering HSL lightness (hue and saturation kept, with
            // saturation at least LETTER_MIN_SAT) so orange stays orange.
            // Hues that need to go too dark to pass are dropped.
            let (h, s, l) = rgb_to_hsl(c);
            let s = s.max(LETTER_MIN_SAT);
            let mut l = l.min(0.75);
            while l >= LETTER_MIN_LIGHTNESS {
                let cand = hsl_to_rgb(h, s, l);
                if ok(cand) {
                    // Yellow/amber that must go this dark turns olive: drop it.
                    let muddy = (35.0..75.0).contains(&h) && l < 0.3;
                    if !muddy && !out.contains(&cand) {
                        out.push(cand);
                    }
                    break;
                }
                l -= 0.01;
            }
        }
        if out.is_empty() {
            out.push(if ok(self.accent) {
                self.accent
            } else {
                self.ink
            });
        }
        out
    }
}

/// Colors the renderer needs; interpolated when the theme changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneLook {
    /// Gradient top (sRGB).
    pub bg_top: [f32; 3],
    /// Gradient bottom (sRGB).
    pub bg_bottom: [f32; 3],
    /// Hemisphere light from above (sRGB).
    pub sky: [f32; 3],
    /// Hemisphere light from below (sRGB).
    pub ground: [f32; 3],
    /// Fresnel rim light (sRGB).
    pub rim: [f32; 3],
    /// Soft blob shadow color (sRGB).
    pub shadow: [f32; 3],
}

impl SceneLook {
    /// Moves `self` towards `target` by fraction `t` (0..1).
    pub fn approach(&mut self, target: &SceneLook, t: f32) {
        let t = t.clamp(0.0, 1.0);
        let mix = |a: &mut [f32; 3], b: &[f32; 3]| {
            for i in 0..3 {
                a[i] += (b[i] - a[i]) * t;
            }
        };
        mix(&mut self.bg_top, &target.bg_top);
        mix(&mut self.bg_bottom, &target.bg_bottom);
        mix(&mut self.sky, &target.sky);
        mix(&mut self.ground, &target.ground);
        mix(&mut self.rim, &target.rim);
        mix(&mut self.shadow, &target.shadow);
    }
}

static GIRLY: Theme = Theme {
    bg_top: hex(0xF9A8D4),
    bg_bottom: hex(0xFDF2F8),
    accent: hex(0xEC4899),
    secondary: hex(0xA855F7),
    ink: hex(0x701A4B),
    palette: &[
        hex(0xEC4899),
        hex(0xF472B6),
        hex(0xA855F7),
        hex(0xC084FC),
        hex(0xFBBF24),
        hex(0xFFFFFF),
        hex(0xFB7185),
    ],
    look: SceneLook {
        bg_top: hex(0xF9A8D4),
        bg_bottom: hex(0xFDF2F8),
        sky: hex(0xFFF0F8),
        ground: hex(0xF5C6E0),
        rim: hex(0xFFE3A3),
        shadow: hex(0x9D2763),
    },
    toys: [
        Toy::Bunny,
        Toy::Butterfly,
        Toy::Kitty,
        Toy::Unicorn,
        Toy::Duckling,
        Toy::Puppy,
        Toy::Crown,
        Toy::Heart,
    ],
};

static BOYS: Theme = Theme {
    bg_top: hex(0x38BDF8),
    bg_bottom: hex(0xE0F2FE),
    accent: hex(0x2563EB),
    secondary: hex(0xF97316),
    ink: hex(0x0C2D5A),
    palette: &[
        hex(0x2563EB),
        hex(0x38BDF8),
        hex(0x22C55E),
        hex(0xF97316),
        hex(0xFACC15),
        hex(0x14B8A6),
        hex(0xFFFFFF),
    ],
    look: SceneLook {
        bg_top: hex(0x38BDF8),
        bg_bottom: hex(0xE0F2FE),
        sky: hex(0xEAF6FF),
        ground: hex(0xBFE3F5),
        rim: hex(0xFFF0A0),
        shadow: hex(0x1E3A8A),
    },
    toys: [
        Toy::Rocket,
        Toy::Dino,
        Toy::Elephant,
        Toy::Train,
        Toy::Lion,
        Toy::Planet,
        Toy::Star,
        Toy::Robot,
    ],
};

/// One of the 16 bundled 3D toys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Toy {
    Bunny,
    Butterfly,
    Kitty,
    Unicorn,
    Duckling,
    Puppy,
    Crown,
    Heart,
    Rocket,
    Dino,
    Elephant,
    Train,
    Lion,
    Planet,
    Star,
    Robot,
}

impl Toy {
    /// All toys; `Toy::ALL[t.index()] == t`.
    pub const ALL: [Toy; 16] = [
        Toy::Bunny,
        Toy::Butterfly,
        Toy::Kitty,
        Toy::Unicorn,
        Toy::Duckling,
        Toy::Puppy,
        Toy::Crown,
        Toy::Heart,
        Toy::Rocket,
        Toy::Dino,
        Toy::Elephant,
        Toy::Train,
        Toy::Lion,
        Toy::Planet,
        Toy::Star,
        Toy::Robot,
    ];

    /// Dense index 0..16 (used to look up GPU meshes).
    pub fn index(self) -> usize {
        self as usize
    }

    /// The sound this toy makes when it appears.
    pub fn sound(self) -> Sound {
        match self {
            Toy::Bunny => Sound::BunnyBoing,
            Toy::Butterfly => Sound::FairyChime,
            Toy::Kitty => Sound::KittyMeow,
            Toy::Unicorn => Sound::UnicornSparkle,
            Toy::Duckling => Sound::DuckQuack,
            Toy::Puppy => Sound::PuppyWoof,
            Toy::Crown => Sound::FairyChime,
            Toy::Heart => Sound::UnicornSparkle,
            Toy::Rocket => Sound::RocketWhoosh,
            Toy::Dino => Sound::DinoChirp,
            Toy::Elephant => Sound::ElephantTrumpet,
            Toy::Train => Sound::TrainChooChoo,
            Toy::Lion => Sound::LionRoar,
            Toy::Planet => Sound::FairyChime,
            Toy::Star => Sound::UnicornSparkle,
            Toy::Robot => Sound::RobotBoop,
        }
    }
}

/// One of the 12 bundled sound clips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Sound {
    BunnyBoing,
    DinoChirp,
    DuckQuack,
    ElephantTrumpet,
    FairyChime,
    KittyMeow,
    LionRoar,
    PuppyWoof,
    RobotBoop,
    RocketWhoosh,
    TrainChooChoo,
    UnicornSparkle,
}

impl Sound {
    /// All sounds; `Sound::ALL[s.index()] == s`.
    pub const ALL: [Sound; 12] = [
        Sound::BunnyBoing,
        Sound::DinoChirp,
        Sound::DuckQuack,
        Sound::ElephantTrumpet,
        Sound::FairyChime,
        Sound::KittyMeow,
        Sound::LionRoar,
        Sound::PuppyWoof,
        Sound::RobotBoop,
        Sound::RocketWhoosh,
        Sound::TrainChooChoo,
        Sound::UnicornSparkle,
    ];

    /// Dense index 0..12.
    pub fn index(self) -> usize {
        self as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indices_are_dense() {
        for (i, t) in Toy::ALL.iter().enumerate() {
            assert_eq!(t.index(), i);
        }
        for (i, s) in Sound::ALL.iter().enumerate() {
            assert_eq!(s.index(), i);
        }
    }

    #[test]
    fn themes_have_disjoint_toys_covering_all() {
        let mut seen = std::collections::HashSet::new();
        for id in ThemeId::ALL {
            for t in id.theme().toys {
                assert!(seen.insert(t), "{t:?} is in two themes");
            }
        }
        assert_eq!(seen.len(), 16);
    }

    #[test]
    fn theme_id_parses_leniently() {
        assert_eq!(ThemeId::from("boys".to_string()), ThemeId::Boys);
        assert_eq!(ThemeId::from("Boys".to_string()), ThemeId::Boys);
        assert_eq!(ThemeId::from("girly".to_string()), ThemeId::Girly);
        assert_eq!(ThemeId::from("whatever".to_string()), ThemeId::Girly);
    }

    #[test]
    fn contrast_matches_wcag() {
        assert!((contrast_ratio([0.0; 3], [1.0; 3]) - 21.0).abs() < 0.01);
        assert!((contrast_ratio([1.0; 3], [1.0; 3]) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn letter_colors_pass_contrast_in_both_themes() {
        for id in ThemeId::ALL {
            let t = id.theme();
            let colors = t.letter_colors();
            assert!(colors.len() >= 3, "{id:?} keeps some variety");
            for c in colors {
                for b in t.letter_backdrops() {
                    assert!(
                        contrast_ratio(c, b) >= LETTER_MIN_CONTRAST,
                        "{id:?} {c:?} on {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn letter_colors_are_saturated() {
        for id in ThemeId::ALL {
            let colors = id.theme().letter_colors();
            let hexes: Vec<String> = colors
                .iter()
                .map(|c| {
                    format!(
                        "#{:02X}{:02X}{:02X}",
                        (c[0] * 255.0).round() as u8,
                        (c[1] * 255.0).round() as u8,
                        (c[2] * 255.0).round() as u8
                    )
                })
                .collect();
            println!("{id:?} letter colors: {hexes:?}");
            for c in colors {
                let (_, s, _) = rgb_to_hsl(c);
                assert!(s >= 0.5, "{id:?} {c:?} saturation {s}");
            }
        }
    }

    #[test]
    fn hex_converts() {
        assert_eq!(hex(0xFF0000), [1.0, 0.0, 0.0]);
    }
}
