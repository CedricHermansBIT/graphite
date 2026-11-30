//! Anti-aliased triangle geometry for the graph canvas.
//!
//! Segments, links and dots are appended to a handful of `egui::Mesh`es per
//! frame instead of thousands of individual shapes. Edges get a one-pixel
//! feather (opaque inside, transparent outside) like egui's own tessellator.

use egui::epaint::{Vertex, WHITE_UV};
use egui::{Color32, Mesh, Pos2, Vec2, vec2};

pub(crate) struct MeshBuilder {
    pub(crate) mesh: Mesh,
    /// Width of the anti-aliasing ramp in points (one physical pixel).
    feather: f32,
}

#[inline]
fn perpendicular(v: Vec2) -> Vec2 {
    vec2(-v.y, v.x)
}

impl MeshBuilder {
    pub(crate) fn new(feather: f32) -> Self {
        Self {
            mesh: Mesh::default(),
            feather: feather.max(0.05),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.mesh.indices.is_empty()
    }

    #[inline]
    fn vertex(&mut self, pos: Pos2, color: Color32) -> u32 {
        let index = self.mesh.vertices.len() as u32;
        self.mesh.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
        index
    }

    #[inline]
    fn triangle(&mut self, a: u32, b: u32, c: u32) {
        self.mesh.indices.extend_from_slice(&[a, b, c]);
    }

    #[inline]
    fn quad(&mut self, a: u32, b: u32, c: u32, d: u32) {
        self.mesh.indices.extend_from_slice(&[a, b, c, a, c, d]);
    }

    /// Straight anti-aliased line with butt ends.
    pub(crate) fn line(&mut self, a: Pos2, b: Pos2, width: f32, color: Color32) {
        let delta = b - a;
        let length = delta.length();
        if !length.is_finite() || length < 1e-3 {
            return;
        }
        let (width, color) = if width < self.feather {
            (self.feather, color.gamma_multiply(width / self.feather))
        } else {
            (width, color)
        };
        let t = delta / length;
        let n = perpendicular(t);
        let inner = (width - self.feather) * 0.5;
        let outer = (width + self.feather) * 0.5;
        let cap = t * (self.feather * 0.5);
        let i0 = self.vertex(a + n * inner, color);
        let i1 = self.vertex(b + n * inner, color);
        let i2 = self.vertex(b - n * inner, color);
        let i3 = self.vertex(a - n * inner, color);
        let o0 = self.vertex(a - cap + n * outer, Color32::TRANSPARENT);
        let o1 = self.vertex(b + cap + n * outer, Color32::TRANSPARENT);
        let o2 = self.vertex(b + cap - n * outer, Color32::TRANSPARENT);
        let o3 = self.vertex(a - cap - n * outer, Color32::TRANSPARENT);
        self.quad(i0, i1, i2, i3);
        self.quad(o0, o1, i1, i0);
        self.quad(i1, o1, o2, i2);
        self.quad(i3, i2, o2, o3);
        self.quad(o0, i0, i3, o3);
    }

    pub(crate) fn dashed_line(
        &mut self,
        a: Pos2,
        b: Pos2,
        width: f32,
        color: Color32,
        dash: f32,
        gap: f32,
    ) {
        let delta = b - a;
        let length = delta.length();
        if !length.is_finite() || length < 1e-3 {
            return;
        }
        let direction = delta / length;
        // Very long off-screen dashes are clipped by the caller; cap the count.
        let period = (dash + gap).max(length / 4096.0);
        let mut offset = 0.0;
        while offset < length {
            let end = (offset + dash).min(length);
            self.line(a + direction * offset, a + direction * end, width, color);
            offset += period;
        }
    }

    /// Filled anti-aliased disc. Small discs use a square of equal area.
    pub(crate) fn dot(&mut self, center: Pos2, radius: f32, color: Color32) {
        if radius.is_nan() || radius <= 0.0 || !center.x.is_finite() || !center.y.is_finite() {
            return;
        }
        let (sides, scale, phase) = if radius < 2.5 {
            (
                4usize,
                std::f32::consts::FRAC_PI_2.sqrt(),
                std::f32::consts::FRAC_PI_4,
            )
        } else {
            ((radius * 1.5).clamp(8.0, 32.0) as usize, 1.0, 0.0)
        };
        let radius = radius * scale;
        let inner = (radius - self.feather * 0.5).max(0.0);
        let outer = radius + self.feather * 0.5;
        let middle = self.vertex(center, color);
        let first = self.mesh.vertices.len() as u32;
        for side in 0..sides {
            let angle = phase + side as f32 * std::f32::consts::TAU / sides as f32;
            let direction = vec2(angle.cos(), angle.sin());
            self.vertex(center + direction * inner, color);
            self.vertex(center + direction * outer, Color32::TRANSPARENT);
        }
        for side in 0..sides as u32 {
            let next = (side + 1) % sides as u32;
            let (i0, o0) = (first + side * 2, first + side * 2 + 1);
            let (i1, o1) = (first + next * 2, first + next * 2 + 1);
            self.triangle(middle, i0, i1);
            self.quad(i0, o0, o1, i1);
        }
    }

    /// Thick polyline with mitred joins (limited to 2× width) and optional
    /// anti-aliased butt caps. Returns the normal used for the final row so
    /// an arrow tip can continue the ribbon without a seam.
    pub(crate) fn ribbon(
        &mut self,
        points: &[Pos2],
        half_width: f32,
        color: Color32,
        cap_start: bool,
        cap_end: bool,
    ) -> Option<Vec2> {
        if points.len() < 2 {
            return None;
        }
        let inner = (half_width - self.feather * 0.5).max(0.0);
        let outer = half_width + self.feather * 0.5;
        let segment_normal = |index: usize| -> Vec2 {
            let delta = points[index + 1] - points[index];
            let length = delta.length();
            if length > 1e-6 {
                perpendicular(delta / length)
            } else {
                Vec2::ZERO
            }
        };
        let first_row = self.mesh.vertices.len() as u32;
        let mut previous = segment_normal(0);
        let mut first_normal = previous;
        let mut last_normal = previous;
        for (index, &point) in points.iter().enumerate() {
            let next = if index + 1 < points.len() {
                segment_normal(index)
            } else {
                previous
            };
            let next = if next == Vec2::ZERO { previous } else { next };
            let previous_normal = if index == 0 || previous == Vec2::ZERO {
                next
            } else {
                previous
            };
            let mut miter = previous_normal + next;
            let length = miter.length();
            let offset = if length > 1e-3 {
                miter /= length;
                miter / miter.dot(next).max(0.5)
            } else {
                next
            };
            if index == 0 {
                first_normal = next;
            }
            last_normal = next;
            self.vertex(point + offset * outer, Color32::TRANSPARENT);
            self.vertex(point + offset * inner, color);
            self.vertex(point - offset * inner, color);
            self.vertex(point - offset * outer, Color32::TRANSPARENT);
            previous = next;
        }
        for row in 0..points.len() as u32 - 1 {
            let a = first_row + row * 4;
            let b = a + 4;
            self.quad(a, b, b + 1, a + 1);
            self.quad(a + 1, b + 1, b + 2, a + 2);
            self.quad(a + 2, b + 2, b + 3, a + 3);
        }
        let mut cap = |row: u32, point: Pos2, normal: Vec2, outward: Vec2| {
            let shift = outward * self.feather;
            let left = self.vertex(point + shift + normal * outer, Color32::TRANSPARENT);
            let right = self.vertex(point + shift - normal * outer, Color32::TRANSPARENT);
            self.quad(left, row + 1, row + 2, right);
            self.triangle(left, row, row + 1);
            self.triangle(right, row + 2, row + 3);
        };
        if cap_start {
            let outward = -vec2(first_normal.y, -first_normal.x);
            cap(first_row, points[0], first_normal, outward);
        }
        if cap_end {
            let outward = vec2(last_normal.y, -last_normal.x);
            let row = first_row + (points.len() as u32 - 1) * 4;
            cap(row, *points.last().unwrap(), last_normal, outward);
        }
        Some(last_normal)
    }

    /// Pointed arrow tip continuing a ribbon that ends at `base`.
    pub(crate) fn arrow_tip(
        &mut self,
        base: Pos2,
        normal: Vec2,
        half_width: f32,
        tip: Pos2,
        color: Color32,
    ) {
        let axis = tip - base;
        let length = axis.length();
        if length < 1e-3 || !length.is_finite() {
            return;
        }
        let t = axis / length;
        let sin = half_width / (length * length + half_width * half_width).sqrt();
        let along = t * (self.feather * 0.5 / sin.max(0.2));
        let inner = (half_width - self.feather * 0.5).max(0.0);
        let outer = half_width + self.feather * 0.5;
        let ol = self.vertex(base + normal * outer, Color32::TRANSPARENT);
        let il = self.vertex(base + normal * inner, color);
        let ir = self.vertex(base - normal * inner, color);
        let or = self.vertex(base - normal * outer, Color32::TRANSPARENT);
        let ti = self.vertex(tip - along, color);
        let to = self.vertex(tip + along, Color32::TRANSPARENT);
        self.triangle(il, ir, ti);
        self.quad(ol, il, ti, to);
        self.quad(ir, or, to, ti);
    }
}

/// Centripetal Catmull–Rom resampling so that no output step is longer than
/// `max_step`. Appends to `out`.
pub(crate) fn smooth_into(points: &[Pos2], max_step: f32, out: &mut Vec<Pos2>) {
    if points.len() < 3 {
        out.extend_from_slice(points);
        return;
    }
    let last = points.len() - 1;
    let knot = |a: Pos2, b: Pos2| a.distance(b).sqrt().max(1e-4);
    for span in 0..last {
        let p1 = points[span];
        let p2 = points[span + 1];
        let p0 = if span == 0 {
            p1 + (p1 - p2)
        } else {
            points[span - 1]
        };
        let p3 = if span + 1 == last {
            p2 + (p2 - p1)
        } else {
            points[span + 2]
        };
        out.push(p1);
        let steps = (p1.distance(p2) / max_step).ceil().clamp(1.0, 16.0) as usize;
        if steps == 1 {
            continue;
        }
        let t0 = 0.0;
        let t1 = t0 + knot(p0, p1);
        let t2 = t1 + knot(p1, p2);
        let t3 = t2 + knot(p2, p3);
        let lerp = |a: Pos2, b: Pos2, ta: f32, tb: f32, t: f32| -> Pos2 {
            let w = (t - ta) / (tb - ta);
            a + (b - a) * w
        };
        for step in 1..steps {
            let t = t1 + (t2 - t1) * step as f32 / steps as f32;
            let a1 = lerp(p0, p1, t0, t1, t);
            let a2 = lerp(p1, p2, t1, t2, t);
            let a3 = lerp(p2, p3, t2, t3, t);
            let b1 = lerp(a1, a2, t0, t2, t);
            let b2 = lerp(a2, a3, t1, t3, t);
            out.push(lerp(b1, b2, t1, t2, t));
        }
    }
    out.push(points[last]);
}

/// Split a polyline `arrow_len` before its end. `body` receives the points up
/// to the split point; the split point and tip are returned.
pub(crate) fn split_arrow(points: &[Pos2], arrow_len: f32, body: &mut Vec<Pos2>) -> (Pos2, Pos2) {
    let tip = *points.last().unwrap();
    let mut remaining = arrow_len;
    let mut index = points.len() - 1;
    while index > 0 {
        let segment = points[index].distance(points[index - 1]);
        if segment >= remaining && segment > 0.0 {
            let split = points[index] + (points[index - 1] - points[index]) * (remaining / segment);
            body.extend_from_slice(&points[..index]);
            body.push(split);
            return (split, tip);
        }
        remaining -= segment;
        index -= 1;
    }
    body.push(points[0]);
    (points[0], tip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoothing_keeps_control_points_and_bounds_step() {
        let points = [
            Pos2::new(0.0, 0.0),
            Pos2::new(100.0, 0.0),
            Pos2::new(100.0, 100.0),
        ];
        let mut out = Vec::new();
        smooth_into(&points, 10.0, &mut out);
        assert_eq!(out.first(), Some(&points[0]));
        assert_eq!(out.last(), Some(&points[2]));
        assert!(out.contains(&points[1]));
        assert!(out.windows(2).all(|pair| pair[0].distance(pair[1]) < 16.0));
    }

    #[test]
    fn arrow_split_measures_from_the_end() {
        let points = [
            Pos2::new(0.0, 0.0),
            Pos2::new(10.0, 0.0),
            Pos2::new(20.0, 0.0),
        ];
        let mut body = Vec::new();
        let (base, tip) = split_arrow(&points, 4.0, &mut body);
        assert_eq!(tip, Pos2::new(20.0, 0.0));
        assert!((base.x - 16.0).abs() < 1e-4);
        assert_eq!(body.len(), 3);
    }

    #[test]
    fn mesh_primitives_produce_valid_indices() {
        let mut builder = MeshBuilder::new(1.0);
        builder.line(Pos2::ZERO, Pos2::new(10.0, 3.0), 2.0, Color32::WHITE);
        builder.dot(Pos2::new(5.0, 5.0), 1.5, Color32::WHITE);
        builder.dot(Pos2::new(5.0, 5.0), 6.0, Color32::WHITE);
        let normal = builder
            .ribbon(
                &[Pos2::ZERO, Pos2::new(10.0, 0.0), Pos2::new(20.0, 10.0)],
                4.0,
                Color32::WHITE,
                true,
                false,
            )
            .unwrap();
        builder.arrow_tip(
            Pos2::new(20.0, 10.0),
            normal,
            4.0,
            Pos2::new(26.0, 16.0),
            Color32::WHITE,
        );
        assert!(builder.mesh.is_valid());
        assert_eq!(builder.mesh.indices.len() % 3, 0);
    }
}
