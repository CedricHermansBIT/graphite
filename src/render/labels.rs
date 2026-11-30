//! Greedy label placement shared by the canvas and figure export.
//!
//! Candidates are offered in priority order; each is accepted only if its
//! padded rectangle is inside the bounds and touches no occupied cell of a
//! coarse screen-space grid. Cells are marked conservatively (every cell a
//! rectangle touches), so accepted labels can never overlap.

use egui::{Pos2, Rect, Vec2};

/// Longest label drawn on the canvas or in figures; the hover card shows the
/// full name.
pub(crate) const MAX_LABEL_CHARS: usize = 24;

pub(crate) fn truncate_label(name: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    match name.char_indices().nth(max_chars.saturating_sub(1)) {
        Some((cut, _)) if name.chars().count() > max_chars => {
            std::borrow::Cow::Owned(format!("{}…", &name[..cut]))
        }
        _ => std::borrow::Cow::Borrowed(name),
    }
}

pub(crate) struct LabelPlacer {
    bounds: Rect,
    cell: f32,
    cols: usize,
    rows: usize,
    occupied: Vec<u64>,
}

impl LabelPlacer {
    pub(crate) fn new(bounds: Rect, cell: f32) -> Self {
        let cell = cell.max(1.0);
        let cols = (bounds.width() / cell).ceil().max(1.0) as usize;
        let rows = (bounds.height() / cell).ceil().max(1.0) as usize;
        Self {
            bounds,
            cell,
            cols,
            rows,
            occupied: vec![0; (cols * rows).div_ceil(64)],
        }
    }

    fn cells(&self, rect: Rect) -> (usize, usize, usize, usize) {
        let to = |value: f32, origin: f32, limit: usize| {
            (((value - origin) / self.cell).floor().max(0.0) as usize).min(limit - 1)
        };
        (
            to(rect.min.x, self.bounds.min.x, self.cols),
            to(rect.min.y, self.bounds.min.y, self.rows),
            to(rect.max.x, self.bounds.min.x, self.cols),
            to(rect.max.y, self.bounds.min.y, self.rows),
        )
    }

    /// Mark a region (legend, minimap, …) that labels must avoid.
    pub(crate) fn block(&mut self, rect: Rect) {
        let rect = rect.intersect(self.bounds);
        if rect.is_negative() {
            return;
        }
        let (x0, y0, x1, y1) = self.cells(rect);
        for row in y0..=y1 {
            for col in x0..=x1 {
                let cell = row * self.cols + col;
                self.occupied[cell / 64] |= 1 << (cell % 64);
            }
        }
    }

    /// Accept `rect` if it is inside the bounds and free; marks it occupied.
    pub(crate) fn try_place(&mut self, rect: Rect) -> bool {
        if !self.bounds.contains_rect(rect) || !rect.is_finite() {
            return false;
        }
        let (x0, y0, x1, y1) = self.cells(rect);
        for row in y0..=y1 {
            for col in x0..=x1 {
                let cell = row * self.cols + col;
                if self.occupied[cell / 64] & (1 << (cell % 64)) != 0 {
                    return false;
                }
            }
        }
        self.block(rect);
        true
    }

    /// Try the label centred on `anchor`, then just above and below it.
    pub(crate) fn place_near(&mut self, anchor: Pos2, size: Vec2, clearance: f32) -> Option<Rect> {
        let offset = clearance + size.y * 0.5 + 2.0;
        [0.0, -offset, offset].into_iter().find_map(|dy| {
            let rect = Rect::from_center_size(anchor + Vec2::new(0.0, dy), size);
            self.try_place(rect).then_some(rect)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placed_labels_never_overlap_and_respect_blocked_regions() {
        let bounds = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
        let blocked = Rect::from_min_size(Pos2::new(600.0, 450.0), Vec2::new(200.0, 150.0));
        let mut placer = LabelPlacer::new(bounds, 4.0);
        placer.block(blocked);
        let mut state = 12345u32;
        let mut next = || {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 8) as f32 / (1u32 << 24) as f32
        };
        let mut placed = Vec::new();
        for _ in 0..3000 {
            let anchor = Pos2::new(next() * 900.0 - 50.0, next() * 700.0 - 50.0);
            let size = Vec2::new(20.0 + next() * 120.0, 14.0);
            if let Some(rect) = placer.place_near(anchor, size, 6.0) {
                placed.push(rect);
            }
        }
        assert!(placed.len() > 50);
        for (index, a) in placed.iter().enumerate() {
            assert!(bounds.contains_rect(*a));
            assert!(!a.intersects(blocked));
            for b in &placed[index + 1..] {
                assert!(!a.intersects(*b), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn long_names_are_truncated_with_an_ellipsis() {
        assert_eq!(truncate_label("short", 24), "short");
        let long = "NODE_10530_length_682131_cov_19.0000_ID_21059";
        let label = truncate_label(long, 24);
        assert_eq!(label.chars().count(), 24);
        assert!(label.ends_with('…'));
        assert_eq!(truncate_label("ééééé", 3), "éé…");
    }
}
