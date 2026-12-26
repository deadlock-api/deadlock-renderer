//! Vector, angle and numeric helpers for camera computations.

pub type Vec3 = [f32; 3];

pub fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn scale(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

pub fn lerp(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    add(a, scale(sub(b, a), t))
}

/// Unit vector on the ground plane for a yaw in degrees.
pub fn flat_dir(yaw_deg: f32) -> Vec3 {
    let r = yaw_deg.to_radians();
    [r.cos(), r.sin(), 0.0]
}

/// Smooth ease in/out of `t` in 0..=1.
pub fn smoothstep(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

/// The shortest turn from yaw `from` to yaw `to`, in -180..180 degrees.
pub fn yaw_delta(from: f32, to: f32) -> f32 {
    (to - from + 540.0).rem_euclid(360.0) - 180.0
}

#[expect(clippy::cast_precision_loss, reason = "frame counts are far below f64's exact range")]
pub fn as_f64(v: usize) -> f64 {
    v as f64
}

#[expect(clippy::cast_possible_truncation, reason = "angles, coordinates and factors are well within f32 range")]
pub fn as_f32(v: f64) -> f32 {
    v as f32
}

#[cfg(test)]
#[allow(clippy::float_cmp, reason = "exact values")]
mod tests {
    use super::*;

    #[test]
    fn yaw_delta_takes_the_short_way() {
        assert_eq!(yaw_delta(350.0, 10.0), 20.0);
        assert_eq!(yaw_delta(10.0, 350.0), -20.0);
        assert_eq!(smoothstep(0.5), 0.5);
    }
}
