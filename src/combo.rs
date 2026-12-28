//! Combo engine: rapid presses build up "heat" (bigger bursts), and every
//! 12th press of an unbroken streak triggers a mega celebration.

/// Presses further apart than this break the streak (seconds).
pub const STREAK_GAP_S: f32 = 1.0;
/// A mega celebration fires on every multiple of this streak length.
pub const MEGA_EVERY: u32 = 12;

/// Result of one press.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ComboHit {
    /// Presses in the current streak (1 = first).
    pub streak: u32,
    /// Excitement 0..1 (grows with rapid presses, decays when idle).
    pub heat: f32,
    /// This press triggers the mega celebration.
    pub mega: bool,
}

/// Tracks streak and heat.
#[derive(Debug, Clone, Default)]
pub struct Combo {
    streak: u32,
    since_last: f32,
    heat: f32,
}

impl Combo {
    /// Registers a press.
    pub fn press(&mut self) -> ComboHit {
        if self.streak > 0 && self.since_last > STREAK_GAP_S {
            self.streak = 0;
        }
        self.streak += 1;
        self.since_last = 0.0;
        self.heat = (self.heat + 0.1).min(1.0);
        ComboHit {
            streak: self.streak,
            heat: self.heat,
            mega: self.streak % MEGA_EVERY == 0,
        }
    }

    /// Advances time; heat cools down after a short pause.
    pub fn update(&mut self, dt: f32) {
        self.since_last += dt;
        if self.since_last > 0.5 {
            self.heat = (self.heat - dt * 0.6).max(0.0);
        }
    }

    /// Current excitement 0..1.
    #[cfg(test)]
    pub fn heat(&self) -> f32 {
        self.heat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mega_every_twelfth_rapid_press() {
        let mut c = Combo::default();
        let mut megas = Vec::new();
        for i in 1..=36 {
            c.update(0.1);
            if c.press().mega {
                megas.push(i);
            }
        }
        assert_eq!(megas, vec![12, 24, 36]);
    }

    #[test]
    fn slow_presses_never_mega() {
        let mut c = Combo::default();
        for _ in 0..40 {
            c.update(1.5);
            let hit = c.press();
            assert!(!hit.mega);
            assert_eq!(hit.streak, 1);
        }
    }

    #[test]
    fn heat_rises_and_cools() {
        let mut c = Combo::default();
        for _ in 0..8 {
            c.update(0.05);
            c.press();
        }
        assert!(c.heat() > 0.5);
        for _ in 0..50 {
            c.update(0.1);
        }
        assert_eq!(c.heat(), 0.0);
    }
}
