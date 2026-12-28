//! Virtual-key helpers: key -> character, and key -> horizontal screen
//! position following the physical keyboard layout (left keys spawn toys on
//! the left of the screen).

/// Escape.
pub const VK_ESCAPE: u32 = 0x1B;
/// Enter.
pub const VK_RETURN: u32 = 0x0D;
/// Backspace.
pub const VK_BACK: u32 = 0x08;
/// The letter Q.
pub const VK_Q: u32 = 0x51;

/// A key-down as the game sees it (already filtered for auto-repeat).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyPress {
    /// Windows virtual-key code.
    pub vk: u32,
    /// Lowercase a-z or 0-9 (number row and numpad), if the key is one.
    pub ch: Option<char>,
    /// A Ctrl key is held.
    pub ctrl: bool,
    /// An Alt key is held.
    pub alt: bool,
    /// A Shift key is held.
    pub shift: bool,
    /// A Windows key is held.
    pub win: bool,
}

impl KeyPress {
    /// A plain key press without modifiers (character derived from `vk`).
    pub fn plain(vk: u32) -> Self {
        Self {
            vk,
            ch: vk_to_char(vk),
            ..Default::default()
        }
    }
}

/// Maps a virtual-key code to a lowercase letter or a digit.
pub fn vk_to_char(vk: u32) -> Option<char> {
    match vk {
        0x30..=0x39 => Some((b'0' + (vk - 0x30) as u8) as char),
        0x41..=0x5A => Some((b'a' + (vk - 0x41) as u8) as char),
        0x60..=0x69 => Some((b'0' + (vk - 0x60) as u8) as char),
        _ => None,
    }
}

/// Main keyboard rows, left to right (US layout virtual keys).
const ROWS: [&[u32]; 6] = [
    // Esc, F1..F12
    &[
        0x1B, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B,
    ],
    // ` 1..9 0 - = Backspace
    &[
        0xC0, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x30, 0xBD, 0xBB, 0x08,
    ],
    // Tab Q W E R T Y U I O P [ ] \
    &[
        0x09, 0x51, 0x57, 0x45, 0x52, 0x54, 0x59, 0x55, 0x49, 0x4F, 0x50, 0xDB, 0xDD, 0xDC,
    ],
    // Caps A S D F G H J K L ; ' Enter
    &[
        0x14, 0x41, 0x53, 0x44, 0x46, 0x47, 0x48, 0x4A, 0x4B, 0x4C, 0xBA, 0xDE, 0x0D,
    ],
    // LShift Z X C V B N M , . / RShift
    &[
        0xA0, 0x5A, 0x58, 0x43, 0x56, 0x42, 0x4E, 0x4D, 0xBC, 0xBE, 0xBF, 0xA1,
    ],
    // LCtrl LWin LAlt Space RAlt RWin Apps RCtrl
    &[0xA2, 0x5B, 0xA4, 0x20, 0xA5, 0x5C, 0x5D, 0xA3],
];

/// Horizontal position of a key on the keyboard, 0.0 (far left) to 1.0
/// (far right). Navigation keys and the numpad map to the right edge; unknown
/// keys get a stable pseudo-random spot.
pub fn key_x(vk: u32) -> f32 {
    for row in ROWS {
        if let Some(col) = row.iter().position(|&k| k == vk) {
            // The main block spans 0.0..0.88; the numpad gets the rest.
            return 0.88 * (col as f32 + 0.5) / row.len() as f32;
        }
    }
    match vk {
        // Generic modifier codes (some apps inject these instead of L/R).
        0x10 => 0.03,                     // Shift
        0x11 => 0.03,                     // Ctrl
        0x12 => 0.2,                      // Alt
        0x2C..=0x2E | 0x21..=0x24 => 0.9, // PrtSc/Ins/Del, PgUp/PgDn/End/Home
        0x25..=0x28 => 0.91,              // arrows
        0x60..=0x6F | 0x90 => 0.96,       // numpad + NumLock
        _ => ((vk.wrapping_mul(2_654_435_761) >> 16) % 1000) as f32 / 1000.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_chars() {
        assert_eq!(vk_to_char(0x41), Some('a'));
        assert_eq!(vk_to_char(0x5A), Some('z'));
        assert_eq!(vk_to_char(0x30), Some('0'));
        assert_eq!(vk_to_char(0x39), Some('9'));
        assert_eq!(vk_to_char(0x60), Some('0'));
        assert_eq!(vk_to_char(0x69), Some('9'));
        assert_eq!(vk_to_char(0x20), None);
        assert_eq!(vk_to_char(0x1B), None);
        assert_eq!(vk_to_char(0x6A), None);
    }

    #[test]
    fn left_keys_are_left() {
        let q = key_x(0x51);
        let p = key_x(0x50);
        let a = key_x(0x41);
        let l = key_x(0x4C);
        let z = key_x(0x5A);
        let m = key_x(0x4D);
        assert!(q < p && a < l && z < m);
        assert!(key_x(0x31) < key_x(0x30));
        assert!(q < 0.3 && p > 0.5);
        // Numpad is right of everything on the main block.
        assert!(key_x(0x65) > key_x(0x0D));
    }

    #[test]
    fn positions_in_range() {
        for vk in 0..=255u32 {
            let x = key_x(vk);
            assert!((0.0..=1.0).contains(&x), "vk {vk} -> {x}");
        }
    }
}
