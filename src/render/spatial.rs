//! Hierarchical loose grid over axis-aligned world-space boxes.
//!
//! Every item is stored exactly once: in the cell containing its centre, on
//! the finest level whose cell size is at least the item's extent. A query
//! therefore visits each candidate once, without per-frame deduplication, and
//! costs O(rows touched + candidates) per level.

use rayon::prelude::*;

/// `[min_x, min_y, max_x, max_y]`
pub(crate) type Bounds = [f32; 4];

#[inline]
pub(crate) fn intersects(a: &Bounds, b: &Bounds) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

#[inline]
pub(crate) fn is_finite(bounds: &Bounds) -> bool {
    bounds.iter().all(|value| value.is_finite())
}

pub(crate) fn union(a: Bounds, b: Bounds) -> Bounds {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

pub(crate) const EMPTY_BOUNDS: Bounds = [
    f32::INFINITY,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NEG_INFINITY,
];

struct Level {
    cell: f32,
    cols: usize,
    rows: usize,
    /// Prefix offsets into `items`, one per cell plus a terminator.
    starts: Vec<u32>,
    items: Vec<u32>,
}

pub(crate) struct LooseGrid {
    origin: [f32; 2],
    levels: Vec<Level>,
}

impl LooseGrid {
    pub(crate) fn empty() -> Self {
        Self {
            origin: [0.0; 2],
            levels: Vec::new(),
        }
    }

    /// Index every item for which `include` returns true and whose bounds
    /// are finite.
    pub(crate) fn build(bounds: &[Bounds], include: impl Fn(usize) -> bool + Sync) -> Self {
        let mut world = EMPTY_BOUNDS;
        let mut count = 0usize;
        let mut sample = Vec::new();
        let stride = (bounds.len() / 4096).max(1);
        for (index, item) in bounds.iter().enumerate() {
            if !is_finite(item) || !include(index) {
                continue;
            }
            world = union(world, *item);
            count += 1;
            if index % stride == 0 {
                sample.push((item[2] - item[0]).max(item[3] - item[1]));
            }
        }
        if count == 0 {
            return Self::empty();
        }
        let width = (world[2] - world[0]).max(1e-3);
        let height = (world[3] - world[1]).max(1e-3);
        let extent = width.max(height);

        // Base cells about the size of a typical item, but never so small that
        // the finest level has many more cells than items.
        let typical = if sample.is_empty() {
            0.0
        } else {
            let middle = sample.len() / 2;
            *sample
                .select_nth_unstable_by(middle, |a, b| a.total_cmp(b))
                .1
        };
        let density = (2.0 * width * height / count as f32).sqrt();
        let base = typical
            .max(density)
            .max(extent / 4096.0)
            .max(f32::MIN_POSITIVE);
        let mut level_count = 1usize;
        while base * (1u64 << (level_count - 1).min(40)) as f32 * 0.5 < extent && level_count < 40 {
            level_count += 1;
        }

        let level_of = |item: &Bounds| -> usize {
            let size = (item[2] - item[0]).max(item[3] - item[1]);
            let mut level = 0usize;
            while level + 1 < level_count && base * ((1u64 << level) as f32) < size {
                level += 1;
            }
            level
        };

        let mut levels: Vec<Level> = (0..level_count)
            .map(|level| {
                let cell = base * (1u64 << level) as f32;
                let cols = ((width / cell).floor() as usize + 1).max(1);
                let rows = ((height / cell).floor() as usize + 1).max(1);
                Level {
                    cell,
                    cols,
                    rows,
                    starts: Vec::new(),
                    items: Vec::new(),
                }
            })
            .collect();

        // Counting sort per level; items stay in ascending order within a cell.
        // Keys (level, cell) are computed in parallel; u32::MAX marks
        // excluded items.
        let keys: Vec<(u32, u32)> = bounds
            .par_iter()
            .with_min_len(8192)
            .enumerate()
            .map(|(index, item)| {
                if !is_finite(item) || !include(index) {
                    return (u32::MAX, 0);
                }
                let level = level_of(item);
                let grid = &levels[level];
                let cx = (item[0] + item[2]) * 0.5;
                let cy = (item[1] + item[3]) * 0.5;
                let col = (((cx - world[0]) / grid.cell) as usize).min(grid.cols - 1);
                let row = (((cy - world[1]) / grid.cell) as usize).min(grid.rows - 1);
                (level as u32, (row * grid.cols + col) as u32)
            })
            .collect();
        let mut per_level = vec![0usize; level_count];
        for &(level, _) in &keys {
            if level != u32::MAX {
                per_level[level as usize] += 1;
            }
        }
        for (level, grid) in levels.iter_mut().enumerate() {
            if per_level[level] == 0 {
                continue;
            }
            grid.starts = vec![0; grid.cols * grid.rows + 1];
            grid.items = vec![0; per_level[level]];
        }
        for &(level, cell) in &keys {
            if level != u32::MAX {
                levels[level as usize].starts[cell as usize + 1] += 1;
            }
        }
        for grid in &mut levels {
            for cell in 1..grid.starts.len() {
                grid.starts[cell] += grid.starts[cell - 1];
            }
        }
        let mut cursor: Vec<Vec<u32>> = levels
            .iter()
            .map(|grid| {
                grid.starts
                    .iter()
                    .take(grid.starts.len().saturating_sub(1))
                    .copied()
                    .collect()
            })
            .collect();
        for (index, &(level, cell)) in keys.iter().enumerate() {
            if level == u32::MAX {
                continue;
            }
            let level = level as usize;
            let slot = &mut cursor[level][cell as usize];
            levels[level].items[*slot as usize] = index as u32;
            *slot += 1;
        }

        Self {
            origin: [world[0], world[1]],
            levels,
        }
    }

    /// Append to `out` every indexed item whose bounds intersect `query`.
    #[cfg(test)]
    pub(crate) fn query(&self, query: &Bounds, bounds: &[Bounds], out: &mut Vec<u32>) {
        self.query_with_limit(query, bounds, out, usize::MAX);
    }

    /// A finite cell limit samples overcrowded drawing cells in painter order.
    /// Picking and selection use the exact query.
    pub(crate) fn query_with_limit(
        &self,
        query: &Bounds,
        bounds: &[Bounds],
        out: &mut Vec<u32>,
        cell_limit: usize,
    ) {
        let mut append = |item: u32| {
            if intersects(&bounds[item as usize], query) {
                out.push(item);
            }
        };
        for grid in &self.levels {
            if grid.items.is_empty() {
                continue;
            }
            // Items on this level extend at most half a cell beyond their
            // centre cell, so expand the query by that much.
            let pad = grid.cell * 0.5;
            let to_cell = |value: f32, origin: f32, limit: usize| -> Option<usize> {
                let cell = ((value - origin) / grid.cell).floor();
                if cell < 0.0 {
                    None
                } else {
                    Some((cell as usize).min(limit - 1))
                }
            };
            let x0 = ((query[0] - pad - self.origin[0]) / grid.cell)
                .floor()
                .max(0.0) as usize;
            let y0 = ((query[1] - pad - self.origin[1]) / grid.cell)
                .floor()
                .max(0.0) as usize;
            let (Some(x1), Some(y1)) = (
                to_cell(query[2] + pad, self.origin[0], grid.cols),
                to_cell(query[3] + pad, self.origin[1], grid.rows),
            ) else {
                continue;
            };
            if x0 >= grid.cols || y0 >= grid.rows || x0 > x1 || y0 > y1 {
                continue;
            }
            for row in y0..=y1 {
                let row_start = row * grid.cols;
                let first = grid.starts[row_start + x0] as usize;
                let last = grid.starts[row_start + x1 + 1] as usize;
                if last - first <= cell_limit {
                    for &item in &grid.items[first..last] {
                        append(item);
                    }
                } else {
                    for cell in grid.starts[row_start + x0..=row_start + x1 + 1].windows(2) {
                        let items = &grid.items[cell[0] as usize..cell[1] as usize];
                        let stride = items.len().div_ceil(cell_limit).max(1);
                        for &item in items.iter().step_by(stride) {
                            append(item);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }
    }

    #[test]
    fn dense_drawing_query_keeps_a_representative_subset_of_exact_hits() {
        let bounds = vec![[0.0, 0.0, 2.0, 2.0]; 4_096];
        let grid = LooseGrid::build(&bounds, |_| true);
        let query = [0.0, 0.0, 2.0, 2.0];
        let (mut draw, mut exact) = (Vec::new(), Vec::new());
        grid.query_with_limit(&query, &bounds, &mut draw, 64);
        grid.query(&query, &bounds, &mut exact);
        assert_eq!(draw, (0..4096).step_by(64).collect::<Vec<_>>());
        assert_eq!(exact.len(), bounds.len());
    }

    #[test]
    fn grid_query_matches_brute_force_scan() {
        let mut rng = Rng(0x9e3779b97f4a7c15);
        let mut bounds = Vec::new();
        for index in 0..5000 {
            let x = rng.next() * 10_000.0 - 5000.0;
            let y = rng.next() * 6000.0 - 3000.0;
            // Mostly small items plus a few very long ones.
            let scale = if index % 97 == 0 { 4000.0 } else { 40.0 };
            let w = rng.next() * scale;
            let h = rng.next() * scale;
            bounds.push([x, y, x + w, y + h]);
        }
        bounds.push([f32::NAN, 0.0, 1.0, 1.0]);
        let grid = LooseGrid::build(&bounds, |index| index % 11 != 3);
        for _ in 0..400 {
            let x = rng.next() * 14_000.0 - 7000.0;
            let y = rng.next() * 9000.0 - 4500.0;
            let size = rng.next().powi(3) * 8000.0;
            let query = [x, y, x + size, y + size * 0.6];
            let mut found = Vec::new();
            grid.query(&query, &bounds, &mut found);
            found.sort_unstable();
            let expected: Vec<u32> = (0..bounds.len())
                .filter(|&index| {
                    index % 11 != 3
                        && is_finite(&bounds[index])
                        && intersects(&bounds[index], &query)
                })
                .map(|index| index as u32)
                .collect();
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn degenerate_grids_are_safe() {
        let empty = LooseGrid::build(&[], |_| true);
        let mut out = Vec::new();
        empty.query(&[0.0, 0.0, 1.0, 1.0], &[], &mut out);
        assert!(out.is_empty());
        let points = vec![[5.0, 5.0, 5.0, 5.0]; 10];
        let grid = LooseGrid::build(&points, |_| true);
        grid.query(&[4.0, 4.0, 6.0, 6.0], &points, &mut out);
        assert_eq!(out.len(), 10);
        out.clear();
        grid.query(&[6.0, 6.0, 7.0, 7.0], &points, &mut out);
        assert!(out.is_empty());
    }
}
