//! A tiny damped spring used for pop-in, squash/stretch and spin animations.
//!
//! Integrated with semi-implicit Euler; the world always steps it with a
//! small fixed substep (<= 1/120 s), so it stays stable at any frame rate.

/// One-dimensional damped spring.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Spring {
    /// Current value.
    pub x: f32,
    /// Current velocity.
    pub v: f32,
}

impl Spring {
    /// A spring at rest at `x`.
    pub const fn at(x: f32) -> Self {
        Self { x, v: 0.0 }
    }

    /// Advances by `dt` seconds towards `target`.
    /// `stiffness` ~ (2*pi*frequency)^2, `damping` ~ 2*zeta*sqrt(stiffness).
    pub fn step(&mut self, dt: f32, target: f32, stiffness: f32, damping: f32) {
        self.v += (stiffness * (target - self.x) - damping * self.v) * dt;
        self.x += self.v * dt;
    }
}

/// Volume-preserving squash & stretch: `amount` > 0 stretches up,
/// < 0 squashes. Returns `(sideways, vertical)` scale factors.
pub fn squash_stretch(amount: f32) -> (f32, f32) {
    let sy = (1.0 + amount.clamp(-0.4, 0.5)).max(0.4);
    (1.0 / sy.sqrt(), sy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settles_on_target() {
        let mut s = Spring::at(0.0);
        for _ in 0..600 {
            s.step(1.0 / 120.0, 1.0, 200.0, 14.0);
        }
        assert!((s.x - 1.0).abs() < 1e-3);
    }

    #[test]
    fn squash_preserves_volume() {
        let (side, up) = squash_stretch(-0.3);
        assert!((side * side * up - 1.0).abs() < 1e-5);
        assert!(up < 1.0 && side > 1.0);
    }
}
