//! The fixed scene camera: projection (updated on resize) and mapping of
//! screen points onto the ground plane (for mouse clicks).

use glam::{Mat4, Vec3, Vec4};

const EYE: Vec3 = Vec3::new(0.0, 3.2, 11.5);
const TARGET: Vec3 = Vec3::new(0.0, 2.0, 0.0);
const FOV_Y_DEG: f32 = 38.0;

/// Playfield depth range (world z) where toys may stand.
pub const Z_RANGE: (f32, f32) = (-2.5, 1.8);

/// Visible half-width at world depth `z`, relative to the visible half-width
/// at the camera target (`Camera::ground_half_width`). Below 1.0 for points
/// nearer the camera. Measured at toy-body height (y = 1).
pub fn width_scale_at(z: f32) -> f32 {
    let fwd = (TARGET - EYE).normalize();
    let depth = (Vec3::new(0.0, 1.0, z) - EYE).dot(fwd);
    depth.max(0.1) / (EYE - TARGET).length()
}

/// Perspective camera looking at the toy floor.
#[derive(Debug, Clone, Copy)]
pub struct Camera {
    /// Viewport width / height.
    pub aspect: f32,
}

impl Camera {
    /// Camera for a viewport of `width` x `height` pixels.
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            aspect: width.max(1) as f32 / height.max(1) as f32,
        }
    }

    /// Eye position in world space.
    pub fn eye(&self) -> Vec3 {
        EYE
    }

    /// Combined view-projection matrix (wgpu clip space).
    pub fn view_proj(&self) -> Mat4 {
        let view = Mat4::look_at_rh(EYE, TARGET, Vec3::Y);
        let proj = Mat4::perspective_rh(FOV_Y_DEG.to_radians(), self.aspect, 0.1, 100.0);
        proj * view
    }

    /// Half the visible width at the toys' depth (world units).
    pub fn ground_half_width(&self) -> f32 {
        let dist = (EYE - TARGET).length();
        (FOV_Y_DEG.to_radians() * 0.5).tan() * self.aspect * dist
    }

    /// World-space ray (origin, unit direction) through a screen point
    /// (`sx`,`sy` in 0..1, y down).
    fn ray(&self, sx: f32, sy: f32) -> (Vec3, Vec3) {
        let inv = self.view_proj().inverse();
        let ndc_x = sx * 2.0 - 1.0;
        let ndc_y = 1.0 - sy * 2.0;
        let near = inv * Vec4::new(ndc_x, ndc_y, 0.0, 1.0);
        let far = inv * Vec4::new(ndc_x, ndc_y, 1.0, 1.0);
        let near = near.truncate() / near.w;
        let far = far.truncate() / far.w;
        (near, (far - near).normalize_or_zero())
    }

    /// The point under a screen position on the vertical plane z = 0
    /// (used for sparkles that should appear right at the mouse pointer).
    pub fn screen_to_world(&self, sx: f32, sy: f32) -> Vec3 {
        let (near, dir) = self.ray(sx, sy);
        let t = if dir.z.abs() > 1e-5 {
            -near.z / dir.z
        } else {
            0.0
        };
        near + dir * t.max(0.0)
    }

    /// Maps a screen point (`sx`,`sy` in 0..1, y down) to a spot on the
    /// floor inside the playfield.
    pub fn screen_to_ground(&self, sx: f32, sy: f32) -> Vec3 {
        let (near, dir) = self.ray(sx, sy);
        // Depth: where the ray meets the floor, clamped into the playfield
        // (pixels above the horizon use the back of the playfield).
        let z = if dir.y < -1e-5 {
            (near + dir * (-near.y / dir.y))
                .z
                .clamp(Z_RANGE.0, Z_RANGE.1)
        } else {
            Z_RANGE.0
        };
        // Sideways: where the ray crosses that depth, so the toy appears
        // right under the pointer.
        let t = if dir.z.abs() > 1e-5 {
            (z - near.z) / dir.z
        } else {
            0.0
        };
        let x = (near + dir * t.max(0.0)).x;
        let hw = self.ground_half_width() * 0.92;
        Vec3::new(x.clamp(-hw, hw), 0.0, z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn center_click_hits_center() {
        let c = Camera::new(1920, 1080);
        let p = c.screen_to_ground(0.5, 0.7);
        assert!(p.x.abs() < 1e-3);
        assert_eq!(p.y, 0.0);
    }

    #[test]
    fn left_click_hits_left() {
        let c = Camera::new(1280, 720);
        assert!(c.screen_to_ground(0.1, 0.5).x < -3.0);
        assert!(c.screen_to_ground(0.9, 0.1).x > 3.0);
    }

    #[test]
    fn pointer_point_is_on_plane() {
        let c = Camera::new(1280, 720);
        let p = c.screen_to_world(0.5, 0.5);
        assert!(p.z.abs() < 1e-3 && p.x.abs() < 1e-3);
        assert!(c.screen_to_world(0.5, 0.1).y > c.screen_to_world(0.5, 0.9).y);
    }

    #[test]
    fn nearer_depth_sees_less_width() {
        assert!(width_scale_at(1.8) < width_scale_at(0.0));
        assert!(width_scale_at(0.0) < width_scale_at(-2.5));
        assert!((width_scale_at(0.0) - 1.0).abs() < 0.1);
    }

    #[test]
    fn wider_screens_see_more() {
        assert!(
            Camera::new(1920, 1080).ground_half_width()
                > Camera::new(1024, 768).ground_half_width()
        );
    }
}
