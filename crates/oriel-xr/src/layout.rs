//! Where the screens are. Each sits on a sphere around the place the user
//! was at when they last recentred, facing it, so a placement is a direction,
//! a distance and a width.
//!
//! Coordinates are OpenXR's: x right, y up, -z ahead, in metres.

use glam::{Quat, Vec2, Vec3};
use serde::{Deserialize, Serialize};

/// Degrees a new screen leaves to its neighbour.
const GAP: f32 = 2.0;
/// How far (degrees) off to the side a screen may be for the pointer to get
/// to it when it leaves another.
const REACH: f32 = 15.0;

pub const MIN_DISTANCE: f32 = 0.4;
pub const MAX_DISTANCE: f32 = 6.0;
pub const MIN_WIDTH: f32 = 0.2;
pub const MAX_WIDTH: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Placement {
    /// Degrees to the right of straight ahead.
    pub yaw: f32,
    /// Degrees up.
    pub pitch: f32,
    /// Metres.
    pub distance: f32,
    /// Metres.
    pub width: f32,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            yaw: 0.0,
            pitch: -3.0,
            distance: 1.2,
            width: 1.25,
        }
    }
}

impl Placement {
    /// As it may come from a file: finite and within limits.
    pub fn checked(self) -> Self {
        let d = Self::default();
        let or = |v: f32, default| if v.is_finite() { v } else { default };
        Self {
            yaw: wrap(or(self.yaw, d.yaw)),
            pitch: or(self.pitch, d.pitch).clamp(-80.0, 80.0),
            distance: or(self.distance, d.distance).clamp(MIN_DISTANCE, MAX_DISTANCE),
            width: or(self.width, d.width).clamp(MIN_WIDTH, MAX_WIDTH),
        }
    }

    pub fn centre(&self) -> Vec3 {
        direction(self.yaw, self.pitch) * self.distance
    }

    /// Faces the middle.
    pub fn rotation(&self) -> Quat {
        Quat::from_rotation_y(-self.yaw.to_radians())
            * Quat::from_rotation_x(self.pitch.to_radians())
    }

    fn half_width_degrees(&self) -> f32 {
        (self.width / 2.0 / self.distance).atan().to_degrees()
    }
}

/// The direction at these degrees right and up.
pub fn direction(yaw: f32, pitch: f32) -> Vec3 {
    let (sy, cy) = yaw.to_radians().sin_cos();
    let (sp, cp) = pitch.to_radians().sin_cos();
    Vec3::new(sy * cp, sp, -cy * cp)
}

/// Degrees right and up of a direction.
pub fn angles(v: Vec3) -> (f32, f32) {
    let flat = Vec2::new(v.x, v.z).length();
    (
        v.x.atan2(-v.z).to_degrees(),
        v.y.atan2(flat.max(1e-6)).to_degrees(),
    )
}

/// To -180..180.
pub fn wrap(degrees: f32) -> f32 {
    (degrees + 180.0).rem_euclid(360.0) - 180.0
}

/// A screen: where it is and how many pixels it has.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub placement: Placement,
    pub pixels: (u32, u32),
}

impl Screen {
    fn size_px(&self) -> Vec2 {
        Vec2::new(self.pixels.0.max(1) as f32, self.pixels.1.max(1) as f32)
    }

    /// Metres per pixel.
    pub fn scale(&self) -> f32 {
        self.placement.width / self.size_px().x
    }

    /// Width and height in metres.
    pub fn size(&self) -> Vec2 {
        self.size_px() * self.scale()
    }

    /// Where a pixel is.
    pub fn point(&self, px: Vec2) -> Vec3 {
        let off = (px - self.size_px() / 2.0) * self.scale();
        self.placement.centre() + self.placement.rotation() * Vec3::new(off.x, -off.y, 0.0)
    }

    /// The pixel a ray from `origin` hits, and how far away.
    pub fn hit(&self, origin: Vec3, direction: Vec3) -> Option<(Vec2, f32)> {
        let rotation = self.placement.rotation();
        let normal = rotation * Vec3::Z;
        let towards = direction.dot(normal);
        // Only from the front.
        if towards > -1e-4 {
            return None;
        }
        let distance = (self.placement.centre() - origin).dot(normal) / towards;
        if distance <= 0.0 {
            return None;
        }
        let local = rotation.inverse() * (origin + direction * distance - self.placement.centre());
        let px = Vec2::new(local.x, -local.y) / self.scale() + self.size_px() / 2.0;
        let inside = px.x >= 0.0 && px.y >= 0.0 && px.cmplt(self.size_px()).all();
        inside.then_some((px, distance))
    }

    pub fn clamp(&self, px: Vec2) -> Vec2 {
        px.clamp(Vec2::ZERO, self.size_px() - 1.0)
    }
}

/// Where the pointer is after it went to `px` (maybe outside) of screen
/// `on`: on another screen if it left towards one, else at the edge.
pub fn travel(screens: &[Screen], on: usize, px: Vec2) -> (usize, Vec2) {
    let from = &screens[on];
    let edge = from.clamp(px);
    let out = px - edge;
    if out.length() < 0.5 {
        return (on, edge);
    }
    // Along the axis it is further out on.
    let sideways = out.x.abs() >= out.y.abs();
    let sign = if sideways {
        out.x.signum()
    } else {
        // Pixels go down, degrees up.
        -out.y.signum()
    };
    let (yaw, pitch) = angles(from.point(edge));
    let mut best: Option<(f32, usize, Vec2)> = None;
    for (i, to) in screens.iter().enumerate() {
        if i == on {
            continue;
        }
        // The point of it nearest to where the pointer left.
        let size = to.size_px();
        let (cy, cp) = (to.placement.yaw, to.placement.pitch);
        let half = Vec2::new(
            to.placement.half_width_degrees(),
            (to.size().y / 2.0 / to.placement.distance)
                .atan()
                .to_degrees(),
        );
        let offset = Vec2::new(wrap(yaw - cy), pitch - cp);
        let near = offset.clamp(-half, half);
        let gap = near - offset;
        let (along, across) = if sideways {
            (-offset.x * sign, gap.y.abs())
        } else {
            (-offset.y * sign, gap.x.abs())
        };
        // Its middle has to be on that side.
        if along <= 0.0 || across > REACH {
            continue;
        }
        let away = if sideways { gap.x } else { gap.y };
        let cost = away.abs() + 2.0 * across;
        if best.is_some_and(|(c, ..)| c <= cost) {
            continue;
        }
        // Degrees to pixels, as flat as it looks from the middle.
        let part = |near: f32, half: f32| {
            near.to_radians().tan() / half.max(1e-3).to_radians().tan() / 2.0 + 0.5
        };
        let mut entry = Vec2::new(
            part(near.x, half.x) * size.x,
            (1.0 - part(near.y, half.y)) * size.y,
        );
        // In at the edge towards the old screen, also if they overlap.
        if sideways {
            entry.x = if sign > 0.0 { 0.0 } else { size.x };
        } else {
            entry.y = if sign > 0.0 { size.y } else { 0.0 };
        }
        best = Some((cost, i, to.clamp(entry)));
    }
    match best {
        Some((_, i, entry)) => (i, entry),
        None => (on, edge),
    }
}

/// Where to put one more screen: in the row, on the side with fewer.
pub fn next_to(screens: &[Placement]) -> Placement {
    let Some(first) = screens.first() else {
        return Placement::default();
    };
    let new = Placement {
        yaw: 0.0,
        pitch: first.pitch,
        ..*first
    };
    let right = screens
        .iter()
        .map(|s| s.yaw + s.half_width_degrees())
        .fold(f32::MIN, f32::max);
    let left = screens
        .iter()
        .map(|s| s.yaw - s.half_width_degrees())
        .fold(f32::MAX, f32::min);
    let half = new.half_width_degrees() + GAP;
    let yaw = if right <= -left + 1.0 {
        right + half
    } else {
        left - half
    };
    Placement {
        yaw: wrap(yaw),
        ..new
    }
}

/// The screens in a row around the first.
pub fn row(count: usize) -> Vec<Placement> {
    let mut out = Vec::new();
    for _ in 0..count {
        out.push(next_to(&out));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: (u32, u32) = (1920, 1080);

    fn screens(placements: &[Placement]) -> Vec<Screen> {
        placements
            .iter()
            .map(|&placement| Screen {
                placement,
                pixels: HD,
            })
            .collect()
    }

    #[test]
    fn faces_the_middle() {
        for (yaw, pitch) in [(0.0, 0.0), (40.0, 0.0), (-90.0, 20.0), (170.0, -30.0)] {
            let p = Placement {
                yaw,
                pitch,
                ..Default::default()
            };
            let (y, p2) = angles(p.centre());
            assert!((wrap(y - yaw)).abs() < 1e-3 && (p2 - pitch).abs() < 1e-3);
            let normal = p.rotation() * Vec3::Z;
            assert!((normal + p.centre().normalize()).length() < 1e-5);
            // Level: its right side is as high as its left.
            assert!((p.rotation() * Vec3::X).y.abs() < 1e-6);
        }
    }

    #[test]
    fn a_ray_hits_the_pixel_it_is_aimed_at() {
        let s = screens(&[Placement {
            yaw: 35.0,
            pitch: 12.0,
            ..Default::default()
        }])[0];
        for px in [
            Vec2::new(10.0, 20.0),
            Vec2::new(960.0, 540.0),
            Vec2::new(1900.0, 1000.0),
        ] {
            let origin = Vec3::new(0.2, -0.3, 0.1);
            let (hit, _) = s.hit(origin, (s.point(px) - origin).normalize()).unwrap();
            assert!((hit - px).length() < 0.05, "{hit} {px}");
        }
        assert!(s.hit(Vec3::ZERO, Vec3::Z).is_none());
        assert!(s.hit(Vec3::ZERO, -Vec3::Z).is_none());
        // Not from behind.
        assert!(
            s.hit(s.placement.centre() * 2.0, -s.placement.centre())
                .is_none()
        );
    }

    #[test]
    fn rows_do_not_overlap() {
        let mut row = row(4);
        row.sort_by(|a, b| a.yaw.total_cmp(&b.yaw));
        assert_eq!(row[1].yaw, 0.0);
        for pair in row.windows(2) {
            let gap = pair[1].yaw
                - pair[1].half_width_degrees()
                - (pair[0].yaw + pair[0].half_width_degrees());
            assert!((gap - GAP).abs() < 0.01, "{gap}");
        }
    }

    #[test]
    fn the_pointer_crosses_to_the_neighbour_and_back() {
        // Middle, right, left.
        let s = screens(&row(3));
        assert!(s[1].placement.yaw > 0.0 && s[2].placement.yaw < 0.0);
        let (on, px) = travel(&s, 0, Vec2::new(1925.0, 300.0));
        assert_eq!(on, 1);
        assert_eq!(px.x, 0.0);
        assert!((px.y - 300.0).abs() < 25.0, "{px}");
        let (on, back) = travel(&s, on, Vec2::new(-5.0, px.y));
        assert_eq!((on, back.x), (0, 1919.0));
        assert!((back.y - 300.0).abs() < 40.0, "{back}");
        assert_eq!(travel(&s, 0, Vec2::new(-5.0, 300.0)).0, 2);
        // Nothing further out, above or below.
        assert_eq!(
            travel(&s, 1, Vec2::new(2000.0, 300.0)),
            (1, Vec2::new(1919.0, 300.0))
        );
        assert_eq!(
            travel(&s, 0, Vec2::new(400.0, -50.0)),
            (0, Vec2::new(400.0, 0.0))
        );
        // Inside.
        assert_eq!(
            travel(&s, 0, Vec2::new(400.0, 50.0)),
            (0, Vec2::new(400.0, 50.0))
        );
    }

    #[test]
    fn the_pointer_crosses_upwards() {
        let below = Placement::default();
        let s = screens(&[
            below,
            Placement {
                pitch: 32.0,
                ..below
            },
        ]);
        let (on, px) = travel(&s, 0, Vec2::new(960.0, -5.0));
        assert_eq!((on, px.y), (1, 1079.0));
        assert!((px.x - 960.0).abs() < 1.0);
        assert_eq!(travel(&s, 1, Vec2::new(960.0, 1090.0)).0, 0);
        assert_eq!(travel(&s, 0, Vec2::new(960.0, 1090.0)).0, 0);
    }

    #[test]
    fn across_the_back() {
        let at = |yaw| Placement {
            yaw,
            ..Default::default()
        };
        let s = screens(&[at(150.0), at(-150.0)]);
        assert_eq!(travel(&s, 0, Vec2::new(1930.0, 500.0)).0, 1);
        assert_eq!(travel(&s, 1, Vec2::new(-10.0, 500.0)).0, 0);
    }

    #[test]
    fn broken_placements_are_repaired() {
        let p = Placement {
            yaw: f32::NAN,
            pitch: 1000.0,
            distance: 0.0,
            width: f32::INFINITY,
        }
        .checked();
        assert_eq!((p.yaw, p.pitch, p.distance), (0.0, 80.0, MIN_DISTANCE));
        assert!(p.width.is_finite());
    }
}
