//! Invisible password detection while playing.
//!
//! The parent can type the password at any moment during play. Every typed
//! letter/digit goes into a ring of the last [`RING_LEN`] characters, and
//! after each character all tails of length 4..=16 are checked against the
//! stored hash.

use crate::config::{MAX_PASSWORD_LEN, MIN_PASSWORD_LEN};

/// Number of recent characters remembered.
pub const RING_LEN: usize = 32;

/// The last [`RING_LEN`] typed characters (lowercase ASCII letters/digits).
#[derive(Debug, Clone)]
pub struct UnlockRing {
    buf: [u8; RING_LEN],
    len: usize,
}

impl Default for UnlockRing {
    fn default() -> Self {
        Self {
            buf: [0; RING_LEN],
            len: 0,
        }
    }
}

impl UnlockRing {
    /// Forgets everything typed so far.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Adds a character and returns true if some tail of the typed text
    /// (4..=16 chars) satisfies `verify`. Non-alphanumeric chars are ignored.
    /// On a match the ring is cleared.
    pub fn push(&mut self, ch: char, verify: &dyn Fn(&str) -> bool) -> bool {
        if !ch.is_ascii_alphanumeric() {
            return false;
        }
        if self.len == RING_LEN {
            self.buf.copy_within(1.., 0);
            self.len -= 1;
        }
        self.buf[self.len] = ch.to_ascii_lowercase() as u8;
        self.len += 1;

        let max = self.len.min(MAX_PASSWORD_LEN);
        for tail_len in MIN_PASSWORD_LEN..=max {
            let tail = &self.buf[self.len - tail_len..self.len];
            // The buffer only ever holds ASCII, so this cannot fail.
            if let Ok(s) = std::str::from_utf8(tail) {
                if verify(s) {
                    self.clear();
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(ring: &mut UnlockRing, text: &str, pw: &str) -> bool {
        let verify = |s: &str| s == pw;
        let mut hit = false;
        for c in text.chars() {
            hit |= ring.push(c, &verify);
        }
        hit
    }

    #[test]
    fn matches_tail_after_noise() {
        let mut r = UnlockRing::default();
        assert!(feed(&mut r, "asdkjhqwe parent", "parent"));
    }

    #[test]
    fn case_insensitive() {
        let mut r = UnlockRing::default();
        assert!(feed(&mut r, "xxPaReNt", "parent"));
    }

    #[test]
    fn no_match_for_partial() {
        let mut r = UnlockRing::default();
        assert!(!feed(&mut r, "paren", "parent"));
        assert!(!feed(&mut r, "xparen", "parent"));
    }

    #[test]
    fn length_limits() {
        // 3 chars are never tested, even if the verifier would accept them.
        let mut r = UnlockRing::default();
        assert!(!feed(&mut r, "abc", "abc"));
        // 16 chars works.
        let mut r = UnlockRing::default();
        assert!(feed(&mut r, "zz0123456789abcdef", "0123456789abcdef"));
        // 17 chars is never tested.
        let mut r = UnlockRing::default();
        assert!(!feed(&mut r, "0123456789abcdefg", "0123456789abcdefg"));
    }

    #[test]
    fn works_after_ring_wraps() {
        let mut r = UnlockRing::default();
        let noise: String = std::iter::repeat('q').take(100).collect();
        assert!(!feed(&mut r, &noise, "parent"));
        assert!(feed(&mut r, "parent", "parent"));
    }

    #[test]
    fn clears_after_match() {
        let mut r = UnlockRing::default();
        assert!(feed(&mut r, "parent", "parent"));
        // "nt" left over must not combine with new input.
        assert!(!feed(&mut r, "pare", "parent"));
    }
}
