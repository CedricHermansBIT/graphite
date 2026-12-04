use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};

use crate::gfa::Strand;
use crate::graph::{EdgeKind, ViewGraph};
use crate::rust_layout;

pub type Pos2 = [f32; 2];

#[cfg(feature = "ogdf")]
unsafe extern "C" {
    fn bandage_initial_layout(
        count: usize,
        edge_count: usize,
        from: *const u32,
        to: *const u32,
        length: *const f32,
        xy: *mut f32,
    ) -> std::ffi::c_int;
}

// ── Physics constants ─────────────────────────────────────────────────────────

/// Bandage normalises the drawn graph to a mean node length of roughly 40,
/// samples long nodes every 20 units and uses 5-unit graph links. Graphite
/// keeps its own visible length scale, so convert those ratios back into
/// display units for the current graph.
const BANDAGE_MEAN_NODE_LENGTH: f32 = 40.0;
const BANDAGE_MIN_TOTAL_GRAPH_LENGTH: f32 = 500.0;
const BANDAGE_NODE_SEGMENT_LENGTH: f32 = 20.0;
const GRAPH_EDGE_RATIO: f32 = 5.0 / BANDAGE_NODE_SEGMENT_LENGTH;

/// Maximum physics nodes per GFA segment (caps very long contigs).
const MAX_PTS: usize = 64;
/// Use a center particle for short segments in the largest components.
const COMPACT_LAYOUT_MIN_SEGMENTS: usize = 4_000_000;
const COMPACT_LAYOUT_MAX_SPACING: f32 = 4.0;
#[cfg(target_arch = "wasm32")]
const MAX_WEB_PHYSICS_POINTS: usize = 3_000_000;

/// Stiffness for internal (within-segment) adjacent springs.
const SPRING_INTERNAL: f32 = 0.55;

/// Stiffness for bending springs (skip-one: i↔i+2). Resists chain folding.
/// Rest length = 2 × segment_spacing keeps the chain straight.
const SPRING_BEND: f32 = 0.45;

/// Across a known linear GFA junction, connect the two interior points as a
/// long skip spring. This preserves a gentle path through segment boundaries
/// after interactive dragging without making the component rigid.
const SPRING_LINEAR_BEND: f32 = 0.30;

/// Stiffness for graph-link springs — deliberately weak so repulsion can compete.
const SPRING_LINK: f32 = 0.05;

/// Extra damping during a grab. This scales each non-pinned displacement before
/// the normal temperature clamp, reducing oscillation without making followers
/// feel stuck.
const DRAG_DAMPING_SCALE: f32 = 0.75;

/// Low-pass the force during an active grab. Branch points can receive strong
/// competing spring forces; blending consecutive forces prevents those forces
/// from flipping direction abruptly while keeping sustained motion responsive.
const DRAG_FORCE_SMOOTHING: f32 = 0.35;

/// Keep the per-frame force response during a grab at the same movement scale
/// as the start of ordinary relaxation. The grabbed point itself still follows
/// the cursor exactly, but connected pieces no longer jump away under a much
/// larger drag-only temperature.
const DRAG_MOVE_LIMIT_SCALE: f32 = 0.25;

/// Bandage's "nearby pieces" drag uses an index-distance falloff with a default
/// strength of 100. Use the same curve for the dragged contig so it bends around
/// the grabbed point instead of translating as a rigid polyline.
const DRAG_FALLOFF_STRENGTH: f32 = 100.0;

/// Interactive manipulation uses Position-Based Dynamics rather than the
/// force-directed layout solver. Distance constraints are intentionally hard:
/// softness comes from bending and free graph junctions, not from stretching.
const PBD_ITERATIONS: usize = 12;
const PBD_BEND_STIFFNESS: f32 = 0.18;
const PBD_RING_AREA_STIFFNESS: f32 = 0.08;

/// A drag moves at most this many points. Large components admit whole
/// segments in order of distance from the grab, so the boundary only cuts links.
const DRAG_REGION_POINTS: usize = 16_384;

/// Component packing first builds a coarse rectangular arrangement, then
/// compacts it using rasterized component silhouettes. A landscape-ish target
/// avoids excessively tall overview layouts while still fitting portrait
/// windows well after "Fit".
const PACK_TARGET_ASPECT: f32 = 1.35;
const PACK_CELL_SCALE: f32 = 0.75;
const PACK_PADDING_CELLS: i32 = 1;

/// Sentinel for "no index" in the compact u32 tables below.
const NO_INDEX: u32 = u32::MAX;

/// Compressed sparse rows: row `r` holds `values[offsets[r]..offsets[r + 1]]`.
/// Replaces per-row `Vec`s, which cost a 24-byte header plus a heap block for
/// every node, particle or component on million-segment graphs.
#[derive(Default)]
struct Csr {
    offsets: Vec<u32>,
    values: Vec<u32>,
}

impl Csr {
    #[inline]
    fn row(&self, row: usize) -> &[u32] {
        &self.values[csr_range(&self.offsets, row)]
    }

    #[inline]
    fn row_len(&self, row: usize) -> usize {
        (self.offsets[row + 1] - self.offsets[row]) as usize
    }

    /// Stable counting sort of `(row, value)` pairs. `pairs` is called twice
    /// (count, then fill), so it must yield the same sequence both times.
    fn from_pairs<I>(rows: usize, pairs: impl Fn() -> I) -> Self
    where
        I: Iterator<Item = (usize, u32)>,
    {
        let mut offsets = vec![0u32; rows + 1];
        for (row, _) in pairs() {
            offsets[row + 1] += 1;
        }
        for row in 0..rows {
            offsets[row + 1] += offsets[row];
        }
        let mut cursor = offsets[..rows].to_vec();
        let mut values = vec![0u32; offsets[rows] as usize];
        for (row, value) in pairs() {
            values[cursor[row] as usize] = value;
            cursor[row] += 1;
        }
        Self { offsets, values }
    }

    /// Sort and deduplicate every row in place, compacting the storage.
    fn sort_dedup_rows(&mut self) {
        let rows = self.offsets.len() - 1;
        let mut write = 0usize;
        let mut read_start = 0usize;
        for row in 0..rows {
            let read_end = self.offsets[row + 1] as usize;
            self.values[read_start..read_end].sort_unstable();
            let row_start = write;
            for read in read_start..read_end {
                let value = self.values[read];
                if write == row_start || self.values[write - 1] != value {
                    self.values[write] = value;
                    write += 1;
                }
            }
            self.offsets[row] = row_start as u32;
            read_start = read_end;
        }
        self.offsets[rows] = write as u32;
        self.values.truncate(write);
        self.values.shrink_to_fit();
    }
}

#[inline]
fn csr_range(offsets: &[u32], row: usize) -> Range<usize> {
    offsets[row] as usize..offsets[row + 1] as usize
}

#[derive(Clone, Copy, Debug)]
struct HeapState {
    cost: f32,
    node: usize,
}

impl PartialEq for HeapState {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node && self.cost.to_bits() == other.cost.to_bits()
    }
}
impl Eq for HeapState {}
impl Ord for HeapState {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}
impl PartialOrd for HeapState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn polygon_signed_area(positions: &[Pos2], path: &[u32]) -> f32 {
    if path.len() < 3 {
        return 0.0;
    }
    let mut twice_area = 0.0_f32;
    for index in 0..path.len() {
        let a = positions[path[index] as usize];
        let b = positions[path[(index + 1) % path.len()] as usize];
        twice_area += a[0] * b[1] - b[0] * a[1];
    }
    twice_area * 0.5
}

fn preserve_ring_area(
    positions: &mut [Pos2],
    path: &[u32],
    target_area: f32,
    pinned: usize,
    stiffness: f32,
) {
    if path.len() < 3 || target_area.abs() <= 0.001 {
        return;
    }
    let current = polygon_signed_area(positions, path);
    if current.abs() <= 0.001 {
        return;
    }

    let mut center = [0.0_f32; 2];
    for &pi in path {
        center[0] += positions[pi as usize][0];
        center[1] += positions[pi as usize][1];
    }
    center[0] /= path.len() as f32;
    center[1] /= path.len() as f32;

    let desired_scale = (target_area.abs() / current.abs()).sqrt();
    let scale = (1.0 + (desired_scale - 1.0) * stiffness).clamp(0.95, 1.05);
    for &pi in path {
        let pi = pi as usize;
        if pi == pinned {
            continue;
        }
        positions[pi][0] = center[0] + (positions[pi][0] - center[0]) * scale;
        positions[pi][1] = center[1] + (positions[pi][1] - center[1]) * scale;
    }
}

#[derive(Clone, Debug)]
struct PackFootprint {
    width: i32,
    height: i32,
    /// Lowest and highest occupied cell in each footprint column. Packing only
    /// needs these two profiles; retaining every raster cell was a large source
    /// of allocation/hash overhead on assemblies with many components.
    bottom: Vec<i32>,
    top: Vec<i32>,
    /// Normalized-cell location corresponding to the component's bounding-box
    /// minimum. Padding can make this non-zero.
    anchor_x: i32,
    anchor_y: i32,
}

fn check_cancel(cancel: &AtomicBool) -> anyhow::Result<()> {
    anyhow::ensure!(!cancel.load(AtomicOrdering::Relaxed), "Layout cancelled");
    Ok(())
}

/// Preserve the exhaustive skyline heuristic and its leftmost tie-break while
/// avoiding work for candidates that already cannot beat the current minimum.
fn pack_profiles(
    footprints: &[PackFootprint],
    cancel: &AtomicBool,
) -> Result<Vec<(i32, i32)>, &'static str> {
    let envelope_area: f32 = footprints
        .iter()
        .map(|shape| shape.width as f32 * shape.height as f32)
        .sum();
    let max_width = footprints
        .iter()
        .map(|shape| shape.width)
        .max()
        .unwrap_or(1);
    let target_width = (envelope_area * PACK_TARGET_ASPECT)
        .sqrt()
        .ceil()
        .max(max_width as f32) as i32;
    let mut skyline = vec![0_i32; target_width.max(1) as usize];
    let mut placements = Vec::with_capacity(footprints.len());

    for shape in footprints {
        if cancel.load(AtomicOrdering::Relaxed) {
            return Err("Layout cancelled");
        }
        let max_x = (target_width - shape.width).max(0);
        let mut best_x = 0_i32;
        let mut best_y = i32::MAX;

        // For a fixed shape, resulting height is max(packed_height, y +
        // shape.height). Minimizing (height, y, x) is therefore identical to
        // minimizing (y, x); no second pass over the top profile is necessary.
        for candidate_x in 0..=max_x {
            if candidate_x & 1023 == 0 && cancel.load(AtomicOrdering::Relaxed) {
                return Err("Layout cancelled");
            }
            let mut candidate_y = 0_i32;
            for (column, (&bottom, &top)) in shape.bottom.iter().zip(&shape.top).enumerate() {
                if top < bottom {
                    continue;
                }
                candidate_y = candidate_y.max(skyline[candidate_x as usize + column] - bottom);
                if candidate_y >= best_y {
                    break;
                }
            }
            if candidate_y < best_y {
                best_x = candidate_x;
                best_y = candidate_y;
                // Zero is the global lower bound. Later x cannot improve it.
                if best_y == 0 {
                    break;
                }
            }
        }
        placements.push((best_x, best_y));
        for (column, (&bottom, &top)) in shape.bottom.iter().zip(&shape.top).enumerate() {
            if top >= bottom {
                let global_x = best_x as usize + column;
                skyline[global_x] = skyline[global_x].max(best_y + top + 1);
            }
        }
    }
    Ok(placements)
}

fn update_pack_profile(bottom: &mut [i32], top: &mut [i32], x: i32, y: i32) {
    if x < 0 || x as usize >= bottom.len() {
        return;
    }
    let x = x as usize;
    bottom[x] = bottom[x].min(y);
    top[x] = top[x].max(y);
}

fn rasterize_pack_segment_profile(
    bottom: &mut [i32],
    top: &mut [i32],
    a: Pos2,
    b: Pos2,
    lo: Pos2,
    cell_size: f32,
) {
    let ax = (a[0] - lo[0]) / cell_size;
    let ay = (a[1] - lo[1]) / cell_size;
    let bx = (b[0] - lo[0]) / cell_size;
    let by = (b[1] - lo[1]) / cell_size;
    let steps = ((bx - ax).abs().max((by - ay).abs()) * 2.0).ceil().max(1.0) as usize;
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        update_pack_profile(
            bottom,
            top,
            (ax + (bx - ax) * t).floor() as i32,
            (ay + (by - ay) * t).floor() as i32,
        );
    }
}

fn finish_pack_profile(mut bottom: Vec<i32>, mut top: Vec<i32>) -> PackFootprint {
    if !bottom.iter().zip(&top).any(|(&lo, &hi)| lo <= hi) {
        bottom[0] = 0;
        top[0] = 0;
    }

    let padding = PACK_PADDING_CELLS.max(0);
    let raw_width = bottom.len();
    let width = raw_width as i32 + 2 * padding;
    let mut padded_bottom = vec![i32::MAX; width as usize];
    let mut padded_top = vec![i32::MIN; width as usize];

    for source_x in 0..raw_width {
        if bottom[source_x] > top[source_x] {
            continue;
        }
        for dx in -padding..=padding {
            let target_x = source_x as i32 + padding + dx;
            let target = target_x as usize;
            padded_bottom[target] = padded_bottom[target].min(bottom[source_x] - padding);
            padded_top[target] = padded_top[target].max(top[source_x] + padding);
        }
    }

    let min_y = padded_bottom
        .iter()
        .zip(&padded_top)
        .filter_map(|(&lo, &hi)| (lo <= hi).then_some(lo))
        .min()
        .unwrap_or(0);
    let max_y = padded_bottom
        .iter()
        .zip(&padded_top)
        .filter_map(|(&lo, &hi)| (lo <= hi).then_some(hi))
        .max()
        .unwrap_or(0);

    for x in 0..padded_bottom.len() {
        if padded_bottom[x] <= padded_top[x] {
            padded_bottom[x] -= min_y;
            padded_top[x] -= min_y;
        } else {
            padded_bottom[x] = 0;
            padded_top[x] = -1;
        }
    }

    PackFootprint {
        width,
        height: max_y - min_y + 1,
        bottom: padded_bottom,
        top: padded_top,
        anchor_x: padding,
        anchor_y: -min_y,
    }
}

fn bandage_equivalent_spacing(graph: &ViewGraph) -> f32 {
    if graph.nodes.is_empty() {
        return BANDAGE_NODE_SEGMENT_LENGTH;
    }
    let total_visual = graph
        .nodes
        .iter()
        .map(|node| node.visual_len.max(1.0) as f64)
        .sum::<f64>();
    let target_total = ((graph.nodes.len() as f64) * BANDAGE_MEAN_NODE_LENGTH as f64)
        .max(BANDAGE_MIN_TOTAL_GRAPH_LENGTH as f64);
    let scale_to_bandage = target_total / total_visual.max(1.0);
    (BANDAGE_NODE_SEGMENT_LENGTH / scale_to_bandage as f32).max(0.5)
}

fn satisfy_distance_constraint(
    positions: &mut [Pos2],
    a: usize,
    b: usize,
    wanted: f32,
    pinned: usize,
    stiffness: f32,
) {
    satisfy_distance_between(positions, a, b, wanted, a == pinned, b == pinned, stiffness);
}

/// Move the free ends of `[a, b]` towards length `wanted`; fixed ends stay.
fn satisfy_distance_between(
    positions: &mut [Pos2],
    a: usize,
    b: usize,
    wanted: f32,
    fixed_a: bool,
    fixed_b: bool,
    stiffness: f32,
) {
    let pa = positions[a];
    let pb = positions[b];
    let dx = pb[0] - pa[0];
    let dy = pb[1] - pa[1];
    let distance = (dx * dx + dy * dy).sqrt();
    if distance <= 0.001 {
        return;
    }

    let error = (distance - wanted) * stiffness;
    let correction = [dx / distance * error, dy / distance * error];

    match (fixed_a, fixed_b) {
        (true, false) => {
            positions[b][0] -= correction[0];
            positions[b][1] -= correction[1];
        }
        (false, true) => {
            positions[a][0] += correction[0];
            positions[a][1] += correction[1];
        }
        (false, false) => {
            positions[a][0] += correction[0] * 0.5;
            positions[a][1] += correction[1] * 0.5;
            positions[b][0] -= correction[0] * 0.5;
            positions[b][1] -= correction[1] * 0.5;
        }
        (true, true) => {}
    }
}

/// Place a chain outwards from a fixed point, keeping the directions from
/// the PBD solution and restoring the original length of each step.
fn place_drag_chain<'a>(
    mut candidate: Pos2,
    steps: impl Iterator<Item = (&'a mut Pos2, &'a f32)>,
    mut direction: Pos2,
) {
    let mut placed = candidate;
    for (point, &length) in steps {
        let dx = point[0] - candidate[0];
        let dy = point[1] - candidate[1];
        candidate = *point;
        let norm = (dx * dx + dy * dy).sqrt();
        if norm > f32::EPSILON {
            direction = [dx / norm, dy / norm];
        }
        placed = [
            placed[0] + direction[0] * length,
            placed[1] + direction[1] * length,
        ];
        *point = placed;
    }
}

fn layout_hash(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^ (value >> 31)
}

fn unit_hash(value: u64) -> f32 {
    ((layout_hash(value) >> 40) as u32) as f32 / 16_777_215.0
}

#[allow(clippy::too_many_arguments)]
fn seed_linear_component(
    comp: &[u32],
    component_index: usize,
    graph: &ViewGraph,
    ends: &Csr,
    node_pts_start: &[usize],
    node_pts_count: &[usize],
    positions: &mut [Pos2],
    physics_spacing: f32,
    graph_edge_desired: f32,
) {
    let Some(mut entry) = comp
        .iter()
        .flat_map(|&node| [2 * node as usize, 2 * node as usize + 1])
        .filter(|&endpoint| ends.row_len(endpoint) == 0)
        .min()
    else {
        return;
    };

    let seed = layout_hash(
        (component_index as u64).rotate_left(23)
            ^ entry as u64
            ^ (comp.len() as u64).rotate_left(41),
    );
    let phase = unit_hash(seed ^ 0xD2B7_4407_B1CE_6E93) * std::f32::consts::TAU;
    let phase2 = unit_hash(seed ^ 0x69D5_7FC8_A2E4_7301) * std::f32::consts::TAU;
    let turn_amplitude = 0.14 + 0.10 * unit_hash(seed ^ 0xA24B_AED4_963E_E407);
    let secondary_amplitude = 0.025 + 0.035 * unit_hash(seed ^ 0x9FB2_1C65_1E98_DF25);
    let wavelength = physics_spacing * (7.0 + 3.0 * unit_hash(seed ^ 0x31D0_8C59_EA22_4A9B));

    let mut position = [0.0_f32, 0.0_f32];
    let mut distance = 0.0_f32;
    let advance = |step: f32, position: &mut Pos2, distance: &mut f32| {
        if step <= 0.0 {
            return;
        }
        let midpoint = *distance + step * 0.5;
        let theta = turn_amplitude * (std::f32::consts::TAU * midpoint / wavelength + phase).sin()
            + secondary_amplitude
                * (std::f32::consts::TAU * midpoint / (wavelength * 0.57) + phase2).sin();
        position[0] += step * theta.cos();
        position[1] += step * theta.sin();
        *distance += step;
    };

    let mut visited = 0usize;
    while visited < comp.len() {
        let node = entry / 2;
        let count = node_pts_count[node];
        let start = node_pts_start[node];
        let segment_step = if count > 1 {
            graph.nodes[node].visual_len / (count - 1) as f32
        } else {
            0.0
        };

        for j in 0..count {
            let index = if entry % 2 == 0 { j } else { count - 1 - j };
            positions[start + index] = position;
            if j + 1 < count {
                advance(segment_step, &mut position, &mut distance);
            }
        }

        visited += 1;
        let exit = entry ^ 1;
        if ends.row_len(exit) == 0 {
            break;
        }
        advance(graph_edge_desired, &mut position, &mut distance);
        entry = ends.row(exit)[0] as usize;
    }
}
// ── Layout ───────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayoutBackend {
    #[cfg(feature = "ogdf")]
    Bandage,
    Rust,
    #[cfg(feature = "gpu")]
    Gpu,
}

impl LayoutBackend {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            #[cfg(feature = "ogdf")]
            "bandage" | "ogdf" => Some(Self::Bandage),
            "rust" => Some(Self::Rust),
            #[cfg(feature = "gpu")]
            "gpu" => Some(Self::Gpu),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            #[cfg(feature = "ogdf")]
            Self::Bandage => "bandage",
            Self::Rust => "rust",
            #[cfg(feature = "gpu")]
            Self::Gpu => "gpu",
        }
    }
}

/// Physics point where an edge leaves `node` on `strand`.
#[inline]
fn edge_from_point(starts: &[usize], counts: &[usize], node: usize, strand: Strand) -> usize {
    match strand {
        Strand::Forward => starts[node] + counts[node] - 1,
        Strand::Reverse => starts[node],
    }
}

/// Physics point where an edge enters `node` on `strand`.
#[inline]
fn edge_to_point(starts: &[usize], counts: &[usize], node: usize, strand: Strand) -> usize {
    match strand {
        Strand::Forward => starts[node],
        Strand::Reverse => starts[node] + counts[node] - 1,
    }
}

fn link_desired(kind: EdgeKind, graph_edge_desired: f32) -> f32 {
    match kind {
        EdgeKind::Jump {
            distance: Some(distance),
            ..
        } if distance > 0 => graph_edge_desired + distance as f32 * 0.1,
        _ => graph_edge_desired,
    }
}

/// Force-directed springs in SoA layout. Only the fallback relaxation in
/// [`Layout::step`] uses them, so they are built on first use rather than for
/// every layout (they were ~45 bytes per physics point).
struct Springs {
    a: Vec<u32>,
    b: Vec<u32>,
    desired: Vec<f32>,
    stiff: Vec<f32>,
}

impl Springs {
    fn build(graph: &ViewGraph, starts: &[usize], counts: &[usize], topo: &Topology) -> Self {
        let n = starts.len();
        let graph_edge_desired = topo.physics_spacing * GRAPH_EDGE_RATIO;
        let mut springs = Self {
            a: Vec::new(),
            b: Vec::new(),
            desired: Vec::new(),
            stiff: Vec::new(),
        };
        let mut push = |a: usize, b: usize, desired: f32, stiff: f32| {
            springs.a.push(a as u32);
            springs.b.push(b as u32);
            springs.desired.push(desired);
            springs.stiff.push(stiff);
        };
        for ni in 0..n {
            if topo.node_fixed(ni) {
                continue;
            }
            let vl = graph.nodes[ni].visual_len;
            let npts = counts[ni];
            let seg_len = if npts > 1 { vl / (npts - 1) as f32 } else { vl };
            let ps = starts[ni];
            for j in 0..npts.saturating_sub(1) {
                push(ps + j, ps + j + 1, seg_len, SPRING_INTERNAL);
            }
            for j in 0..npts.saturating_sub(2) {
                push(ps + j, ps + j + 2, seg_len * 2.0, SPRING_BEND);
            }
        }
        for edge in &graph.edges {
            let (u, v) = (edge.from, edge.to);
            if u >= n || v >= n || topo.node_fixed(u) {
                continue;
            }
            let pu = edge_from_point(starts, counts, u, edge.from_strand);
            let pv = edge_to_point(starts, counts, v, edge.to_strand);
            let desired = link_desired(edge.kind, graph_edge_desired);
            push(pu, pv, desired, SPRING_LINK);
            if topo.linear[topo.node_component(u)] && u != v {
                let u_inner = if pu == starts[u] { pu + 1 } else { pu - 1 };
                let v_inner = if pv == starts[v] { pv + 1 } else { pv - 1 };
                let u_step = graph.nodes[u].visual_len / (counts[u] - 1) as f32;
                let v_step = graph.nodes[v].visual_len / (counts[v] - 1) as f32;
                push(
                    u_inner,
                    v_inner,
                    u_step + desired + v_step,
                    SPRING_LINEAR_BEND,
                );
            }
        }
        springs.a.shrink_to_fit();
        springs.b.shrink_to_fit();
        springs.desired.shrink_to_fit();
        springs.stiff.shrink_to_fit();
        springs
    }
}

/// Immutable interaction topology of one view graph. The UI snapshot, the
/// background worker and runner restarts after undo share one copy through an
/// `Arc`; only positions and small scratch state are per copy.
struct Topology {
    physics_spacing: f32,
    /// Physics point → owning view node.
    phys_to_node: Vec<u32>,
    /// Physics point → index within its node's chain (saturating at 255).
    phys_chain_idx: Vec<u8>,
    /// View node → component.
    comp_ids: Vec<u32>,
    /// Component → nodes, in discovery order.
    components: Csr,
    circular: Vec<bool>,
    linear: Vec<bool>,
    fixed: Vec<bool>,
    /// Number of points in non-fixed components (the force-directed set).
    active_count: usize,
    /// Generic PBD interaction graph used for linear, branched, circular and
    /// isolated components. Distance constraints include both within-contig
    /// links and GFA links; bend constraints exist only inside contigs.
    /// Constraints are grouped by component, keeping creation order inside
    /// each component, so a component's constraints are one contiguous range.
    pbd_distances: Vec<[u32; 2]>,
    pbd_distance_offsets: Vec<u32>,
    pbd_bends: Vec<[u32; 2]>,
    pbd_bend_offsets: Vec<u32>,
    /// Per particle: `[neighbour, distance constraint]` pairs.
    pbd_adjacency_offsets: Vec<u32>,
    pbd_adjacency: Vec<[u32; 2]>,
    /// Ordered closed paths of circular components (empty rows otherwise).
    ring_paths: Csr,
    springs: OnceLock<Springs>,
}

impl Topology {
    fn empty() -> Self {
        Self {
            physics_spacing: BANDAGE_NODE_SEGMENT_LENGTH,
            phys_to_node: Vec::new(),
            phys_chain_idx: Vec::new(),
            comp_ids: Vec::new(),
            components: Csr {
                offsets: vec![0],
                values: Vec::new(),
            },
            circular: Vec::new(),
            linear: Vec::new(),
            fixed: Vec::new(),
            active_count: 0,
            pbd_distances: Vec::new(),
            pbd_distance_offsets: vec![0],
            pbd_bends: Vec::new(),
            pbd_bend_offsets: vec![0],
            pbd_adjacency_offsets: vec![0],
            pbd_adjacency: Vec::new(),
            ring_paths: Csr {
                offsets: vec![0],
                values: Vec::new(),
            },
            springs: OnceLock::new(),
        }
    }

    #[inline]
    fn component_count(&self) -> usize {
        self.circular.len()
    }

    #[inline]
    fn component_nodes(&self, ci: usize) -> &[u32] {
        self.components.row(ci)
    }

    #[inline]
    fn node_component(&self, node: usize) -> usize {
        self.comp_ids[node] as usize
    }

    #[inline]
    fn point_component(&self, pi: usize) -> usize {
        self.comp_ids[self.phys_to_node[pi] as usize] as usize
    }

    #[inline]
    fn node_fixed(&self, node: usize) -> bool {
        self.fixed[self.node_component(node)]
    }

    #[inline]
    fn distance_range(&self, ci: usize) -> Range<usize> {
        csr_range(&self.pbd_distance_offsets, ci)
    }

    #[inline]
    fn bend_range(&self, ci: usize) -> Range<usize> {
        csr_range(&self.pbd_bend_offsets, ci)
    }

    #[inline]
    fn adjacency(&self, pi: usize) -> &[[u32; 2]] {
        &self.pbd_adjacency[csr_range(&self.pbd_adjacency_offsets, pi)]
    }
}

/// PBD rest geometry captured from settled positions. It is replaced (never
/// mutated in place) when positions are restored, so the shared topology needs
/// no copy-on-write.
#[derive(Default)]
struct PbdRest {
    distances: Vec<f32>,
    bends: Vec<f32>,
    ring_area: Vec<f32>,
}

/// Per-copy interaction scratch. Buffers are allocated on first use: the UI
/// snapshot never relaxes and only allocates `drag_lra` when the user grabs.
#[derive(Clone, Default)]
struct Scratch {
    drag_anchor: Option<usize>,
    drag_component: Option<usize>,
    drag_lra: Vec<f32>,
    drag_region: Option<DragRegion>,
    /// Reusable displacement buffer — zeroed at the start of each step.
    disp: Vec<Pos2>,
    /// Low-pass filtered drag force from the previous iteration. This smooths
    /// competing spring directions at branch points without reducing the
    /// long-range pull on connected segments.
    prev_drag_force: Vec<Pos2>,
    grid: GridIndex,
}

/// What the current grab may move (see [`DRAG_REGION_POINTS`]). A local
/// region holds nearby segments in their entirety. Points outside those
/// segments stay put. Local regions are solved on a dense copy of their
/// points, which keeps the solve in cache.
#[derive(Clone)]
struct DragRegion {
    local: bool,
    /// Global indices of the solved points: the `movable` region points
    /// (the grabbed one first), then the fixed far ends of boundary
    /// constraints. Empty unless local.
    points: Vec<u32>,
    movable: usize,
    /// LRA limit of each movable point.
    limits: Vec<f32>,
    /// Constraints with a movable end, as local indices and rest length, in
    /// component order.
    distances: Vec<([u32; 2], f32)>,
    bends: Vec<([u32; 2], f32)>,
    /// Dense positions of `points`, reused between drag frames.
    buffer: Vec<Pos2>,
    /// View nodes whose geometry the grab can change, ascending.
    nodes: Arc<[usize]>,
}

/// How much geometry a filter rebuild could take from a [`LayoutCache`].
#[derive(Clone, Debug, Default)]
pub struct ReuseReport {
    pub reused_components: usize,
    pub components: usize,
    /// Per view node: its points were copied from the cache.
    pub node_reused: Vec<bool>,
}

struct SolverSamples {
    /// Inclusive ranges of solver particles in view-node order. A singleton
    /// range is a center particle for a short segment.
    endpoints: Vec<[u32; 2]>,
    sample_count: usize,
    edges: Vec<rust_layout::Edge>,
    component_offsets: Option<Vec<usize>>,
}

impl ReuseReport {
    pub fn reused_any(&self) -> bool {
        self.reused_components > 0
    }
}

#[derive(Clone)]
pub struct Layout {
    /// All physics-node positions, packed by segment.
    pub positions: Vec<Pos2>,

    /// For GFA node `ni`:
    ///   physics nodes at positions[node_pts_start[ni] .. node_pts_start[ni]+node_pts_count[ni]]
    pub node_pts_start: Arc<[usize]>,
    pub node_pts_count: Arc<[usize]>,

    topo: Arc<Topology>,
    rest: Arc<PbdRest>,
    scratch: Scratch,
    user_positioned: bool,

    revision: usize,
    pub iteration: usize,
    pub converged: bool,
}

impl Layout {
    // ── Accessors ─────────────────────────────────────────────────────────────

    #[inline]
    pub fn num_nodes(&self) -> usize {
        self.node_pts_start.len()
    }

    pub fn revision(&self) -> usize {
        self.revision
    }

    /// Return the physics point on a visible contig that is closest to the
    /// world-space cursor. Grab mode must use this rather than always taking
    /// the first point of the contig, otherwise every drag is effectively an
    /// endpoint drag even when the user clicks the middle of a segment.
    pub fn nearest_physics_point(&self, node: usize, pos: Pos2) -> Option<usize> {
        if node >= self.num_nodes() {
            return None;
        }
        let start = self.node_pts_start[node];
        let count = self.node_pts_count[node];
        (start..start + count).min_by(|&a, &b| {
            let da = {
                let dx = self.positions[a][0] - pos[0];
                let dy = self.positions[a][1] - pos[1];
                dx * dx + dy * dy
            };
            let db = {
                let dx = self.positions[b][0] - pos[0];
                let dy = self.positions[b][1] - pos[1];
                dx * dx + dy * dy
            };
            da.total_cmp(&db)
        })
    }

    /// First physics-node position of segment `ni`.
    #[inline]
    pub fn start(&self, ni: usize) -> Pos2 {
        self.positions[self.node_pts_start[ni]]
    }

    /// Last physics-node position of segment `ni`.
    #[inline]
    pub fn end(&self, ni: usize) -> Pos2 {
        let s = self.node_pts_start[ni];
        let c = self.node_pts_count[ni];
        self.positions[s + c - 1]
    }

    /// Midpoint physics-node position of segment `ni`.
    #[inline]
    pub fn center(&self, ni: usize) -> Pos2 {
        let s = self.node_pts_start[ni];
        let c = self.node_pts_count[ni];
        self.positions[s + c / 2]
    }

    /// Outward endpoint for a given strand (Forward = end, Reverse = start).
    #[cfg(test)]
    #[inline]
    pub fn strand_endpoint(&self, ni: usize, strand: Strand) -> Pos2 {
        match strand {
            Strand::Forward => self.end(ni),
            Strand::Reverse => self.start(ni),
        }
    }

    /// Position at a fractional distance along the displayed segment polyline.
    ///
    /// This follows the current drawn geometry rather than assuming physics
    /// points stayed evenly spaced after layout/dragging.
    pub fn point_at_fraction(&self, ni: usize, fraction: f32) -> Pos2 {
        let points = self.pts(ni);
        if points.is_empty() {
            return [0.0, 0.0];
        }
        if points.len() == 1 {
            return points[0];
        }

        let fraction = fraction.clamp(0.0, 1.0);
        let mut total = 0.0_f32;
        for pair in points.windows(2) {
            let dx = pair[1][0] - pair[0][0];
            let dy = pair[1][1] - pair[0][1];
            total += (dx * dx + dy * dy).sqrt();
        }
        if total <= f32::EPSILON {
            return points[0];
        }

        let target = fraction * total;
        let mut travelled = 0.0_f32;
        for pair in points.windows(2) {
            let dx = pair[1][0] - pair[0][0];
            let dy = pair[1][1] - pair[0][1];
            let segment = (dx * dx + dy * dy).sqrt();
            if travelled + segment >= target && segment > f32::EPSILON {
                let t = ((target - travelled) / segment).clamp(0.0, 1.0);
                return [pair[0][0] + dx * t, pair[0][1] + dy * t];
            }
            travelled += segment;
        }
        *points.last().unwrap()
    }

    /// Slice of all physics-node positions belonging to segment `ni`.
    #[inline]
    pub fn pts(&self, ni: usize) -> &[Pos2] {
        let s = self.node_pts_start[ni];
        let c = self.node_pts_count[ni];
        &self.positions[s..s + c]
    }

    /// Heap bytes held by this copy and by the topology it shares, for
    /// memory diagnostics: `(per_copy, shared)`.
    #[cfg(test)]
    pub fn heap_bytes(&self) -> (usize, usize) {
        fn v<T>(x: &Vec<T>) -> usize {
            x.capacity() * std::mem::size_of::<T>()
        }
        let s = &self.scratch;
        let grid = s.grid.heads.capacity() * (std::mem::size_of::<((u32, i32, i32), u32)>() + 1)
            + v(&s.grid.entries);
        let per_copy =
            v(&self.positions) + v(&s.drag_lra) + v(&s.disp) + v(&s.prev_drag_force) + grid;
        let t = &*self.topo;
        let csr = |c: &Csr| v(&c.offsets) + v(&c.values);
        let springs = t
            .springs
            .get()
            .map_or(0, |s| v(&s.a) + v(&s.b) + v(&s.desired) + v(&s.stiff));
        let shared = (self.node_pts_start.len() + self.node_pts_count.len()) * 8
            + v(&t.phys_to_node)
            + v(&t.phys_chain_idx)
            + v(&t.comp_ids)
            + csr(&t.components)
            + v(&t.circular) * 3
            + v(&t.pbd_distances)
            + v(&t.pbd_distance_offsets)
            + v(&t.pbd_bends)
            + v(&t.pbd_bend_offsets)
            + v(&t.pbd_adjacency_offsets)
            + v(&t.pbd_adjacency)
            + csr(&t.ring_paths)
            + springs
            + v(&self.rest.distances)
            + v(&self.rest.bends)
            + v(&self.rest.ring_area);
        (per_copy, shared)
    }

    // ── Constructor ───────────────────────────────────────────────────────────

    #[cfg(test)]
    pub fn new_with_graph(graph: &ViewGraph) -> Self {
        Self::new_with_graph_backend(graph, LayoutBackend::Rust)
    }

    #[cfg(test)]
    pub fn new_with_graph_backend(graph: &ViewGraph, backend: LayoutBackend) -> Self {
        Self::try_new_with_graph_backend(graph, backend, &AtomicBool::new(false))
            .expect("uncancelled layout initialization")
    }

    /// The optional native OGDF call can only be cancelled before/after it
    /// returns. The Rust solver checks cancellation throughout its work.
    pub fn try_new_with_graph_backend(
        graph: &ViewGraph,
        backend: LayoutBackend,
        cancel: &AtomicBool,
    ) -> anyhow::Result<Self> {
        Self::initialize(graph, backend, cancel, None, None).map(|(layout, _)| layout)
    }

    /// Lay out a filtered view, copying the cached geometry of every component
    /// whose segments were all laid out together before (same coordinate
    /// frame, same point counts). Only the remaining components are solved;
    /// then everything is packed. Deterministic for a given graph and cache.
    pub fn try_new_reusing(
        graph: &ViewGraph,
        backend: LayoutBackend,
        cancel: &AtomicBool,
        cache: &LayoutCache,
    ) -> anyhow::Result<(Self, ReuseReport)> {
        Self::initialize(graph, backend, cancel, None, Some(cache))
    }

    /// Rebuild interaction topology without solving or packing saved geometry.
    pub fn try_from_positions(
        graph: &ViewGraph,
        positions: &[Pos2],
        cancel: &AtomicBool,
    ) -> anyhow::Result<Self> {
        Self::initialize(graph, LayoutBackend::Rust, cancel, Some(positions), None)
            .map(|(layout, _)| layout)
    }

    fn empty() -> Self {
        Self {
            positions: Vec::new(),
            node_pts_start: Arc::from(Vec::new()),
            node_pts_count: Arc::from(Vec::new()),
            topo: Arc::new(Topology::empty()),
            rest: Arc::new(PbdRest::default()),
            scratch: Scratch::default(),
            user_positioned: false,
            revision: 0,
            iteration: 0,
            converged: false,
        }
    }

    fn initialize(
        graph: &ViewGraph,
        backend: LayoutBackend,
        cancel: &AtomicBool,
        saved_positions: Option<&[Pos2]>,
        cache: Option<&LayoutCache>,
    ) -> anyhow::Result<(Self, ReuseReport)> {
        check_cancel(cancel)?;
        let n = graph.nodes.len();
        if n == 0 {
            anyhow::ensure!(
                saved_positions.is_none_or(|p| p.is_empty()),
                "Saved layout has an incompatible position count"
            );
            return Ok((Self::empty(), ReuseReport::default()));
        }
        anyhow::ensure!(
            n < (NO_INDEX / 2) as usize,
            "Graph has too many segments for the layout index width"
        );
        let valid_edges = || graph.edges.iter().filter(move |e| e.from < n && e.to < n);

        // ── Connected components ──────────────────────────────────────────────
        // Neighbour order follows edge order, matching the former
        // Vec-per-node adjacency so traversal (and the layout) is unchanged.
        let adjacency = Csr::from_pairs(n, || {
            valid_edges().flat_map(|e| [(e.from, e.to as u32), (e.to, e.from as u32)])
        });
        check_cancel(cancel)?;
        let mut visited = vec![false; n];
        let mut comp_offsets = vec![0u32];
        let mut comp_nodes: Vec<u32> = Vec::with_capacity(n);
        let mut stack: Vec<u32> = Vec::new();
        for i in 0..n {
            if i & 1023 == 0 {
                check_cancel(cancel)?;
            }
            if visited[i] {
                continue;
            }
            stack.push(i as u32);
            while let Some(v) = stack.pop() {
                let v = v as usize;
                if visited[v] {
                    continue;
                }
                visited[v] = true;
                comp_nodes.push(v as u32);
                for &nb in adjacency.row(v) {
                    if !visited[nb as usize] {
                        stack.push(nb);
                    }
                }
            }
            comp_offsets.push(comp_nodes.len() as u32);
        }
        drop(visited);
        drop(stack);
        // ViewGraph already groups components in the user-selected order.
        // The scan above discovers them in that same order; preserve it for
        // top-left to bottom-right packing.
        let components = Csr {
            offsets: comp_offsets,
            values: comp_nodes,
        };
        let component_count = components.offsets.len() - 1;
        let mut comp_ids = vec![0u32; n];
        for ci in 0..component_count {
            for &v in components.row(ci) {
                comp_ids[v as usize] = ci as u32;
            }
        }

        // Endpoint adjacency preserves GFA orientation and recognises self-loops
        // and two-segment circles as well as ordinary rings.
        let mut ends = Csr::from_pairs(2 * n, || {
            valid_edges().flat_map(|e| {
                let a = 2 * e.from + usize::from(matches!(e.from_strand, Strand::Forward));
                let b = 2 * e.to + usize::from(matches!(e.to_strand, Strand::Reverse));
                [(a, b as u32), (b, a as u32)]
            })
        });
        ends.sort_dedup_rows();
        check_cancel(cancel)?;
        let circular: Vec<bool> = (0..component_count)
            .map(|ci| {
                components.row(ci).iter().all(|&v| {
                    let v = v as usize;
                    ends.row_len(2 * v) == 1 && ends.row_len(2 * v + 1) == 1
                })
            })
            .collect();
        let linear: Vec<bool> = (0..component_count)
            .map(|ci| {
                let mut open_ends = 0usize;
                let no_branches = components.row(ci).iter().all(|&v| {
                    let v = v as usize;
                    for endpoint in [2 * v, 2 * v + 1] {
                        open_ends += usize::from(ends.row_len(endpoint) == 0);
                        if ends.row_len(endpoint) > 1 {
                            return false;
                        }
                    }
                    true
                });
                no_branches && open_ends == 2
            })
            .collect();
        let fixed: Vec<bool> = (0..component_count)
            .map(|ci| {
                let comp = components.row(ci);
                circular[ci] || (comp.len() == 1 && adjacency.row_len(comp[0] as usize) == 0)
            })
            .collect();

        // ── Physics-node count per segment ────────────────────────────────────
        // Match Bandage's ceil(drawn_len / nodeSegmentLength) + 1 sampling,
        // translated back into Graphite's visible coordinate scale. Even short
        // circular contigs need enough samples to look round.
        let point_counts = |spacing: f32| -> Vec<usize> {
            let mut counts: Vec<usize> = graph
                .nodes
                .iter()
                .map(|node| ((node.visual_len / spacing).ceil() as usize + 1).clamp(2, MAX_PTS))
                .collect();
            for (ci, &is_circular) in circular.iter().enumerate() {
                if is_circular {
                    let comp = components.row(ci);
                    for &v in comp {
                        let v = v as usize;
                        counts[v] = counts[v].max((32 / comp.len()).clamp(2, 32));
                    }
                }
            }
            counts
        };

        // A rebuild keeps the previous spacing when it can reuse geometry, so
        // reused and newly solved components share one visual scale and the
        // cached point counts stay valid. Otherwise this is a fresh layout.
        let mut reused: Vec<bool> = Vec::new();
        let mut chosen = None;
        if let Some(cache) = cache
            && saved_positions.is_none()
        {
            let counts = point_counts(cache.physics_spacing);
            let flags = cache.reusable_components(graph, &components, &counts);
            if flags.iter().any(|&flag| flag) {
                reused = flags;
                chosen = Some((cache.physics_spacing, counts));
            }
        }
        let (physics_spacing, node_pts_count) = match chosen {
            Some(chosen) => chosen,
            None => {
                let spacing = bandage_equivalent_spacing(graph);
                (spacing, point_counts(spacing))
            }
        };
        let is_reused = |ci: usize| reused.get(ci).copied().unwrap_or(false);
        let graph_edge_desired = physics_spacing * GRAPH_EDGE_RATIO;

        let mut node_pts_start = vec![0usize; n];
        let mut total_pts = 0usize;
        for v in 0..n {
            node_pts_start[v] = total_pts;
            total_pts += node_pts_count[v];
        }
        anyhow::ensure!(
            total_pts < NO_INDEX as usize,
            "This graph needs {total_pts} layout points, above the index width"
        );
        #[cfg(target_arch = "wasm32")]
        anyhow::ensure!(
            total_pts <= MAX_WEB_PHYSICS_POINTS,
            "This graph needs {total_pts} layout points, above the browser limit of {MAX_WEB_PHYSICS_POINTS}; use desktop Graphite"
        );
        check_cancel(cancel)?;

        let mut positions = vec![[0.0; 2]; total_pts];
        if saved_positions.is_none() {
            // Allocate traversal state once, not once per component.
            let mut depth = vec![usize::MAX; n];
            let mut reverse = vec![false; n];
            for ci in 0..component_count {
                check_cancel(cancel)?;
                let comp = components.row(ci);
                if is_reused(ci) {
                    let cache = cache.expect("reused components imply a cache");
                    for &v in comp {
                        let v = v as usize;
                        let start = node_pts_start[v];
                        cache.copy_points(
                            graph.nodes[v].seg_idx,
                            &mut positions[start..start + node_pts_count[v]],
                        );
                    }
                } else if circular[ci] {
                    let circumference: f32 = comp
                        .iter()
                        .map(|&v| {
                            graph.nodes[v as usize].visual_len.max(physics_spacing)
                                + graph_edge_desired
                        })
                        .sum();
                    let radius = circumference / std::f32::consts::TAU;
                    let mut entry = comp[0] as usize * 2;
                    let mut distance = 0.0;
                    for _ in 0..comp.len() {
                        let v = entry / 2;
                        let len = graph.nodes[v].visual_len.max(physics_spacing);
                        let count = node_pts_count[v];
                        for j in 0..count {
                            let angle = (distance + len * j as f32 / (count - 1) as f32) / radius;
                            let index = if entry.is_multiple_of(2) {
                                j
                            } else {
                                count - 1 - j
                            };
                            positions[node_pts_start[v] + index] =
                                [radius * angle.cos(), radius * angle.sin()];
                        }
                        distance += len + graph_edge_desired;
                        entry = ends.row(entry ^ 1)[0] as usize;
                    }
                } else if linear[ci] {
                    seed_linear_component(
                        comp,
                        ci,
                        graph,
                        &ends,
                        &node_pts_start,
                        &node_pts_count,
                        &mut positions,
                        physics_spacing,
                        graph_edge_desired,
                    );
                } else {
                    // Start branching components at a tip; use compact,
                    // length-aware BFS columns for branching components.
                    let root = *comp
                        .iter()
                        .min_by_key(|&&v| adjacency.row_len(v as usize))
                        .unwrap() as usize;
                    reverse[root] = ends.row_len(2 * root + 1) == 0 && ends.row_len(2 * root) != 0;
                    let mut queue = vec![root];
                    depth[root] = 0;
                    let mut head = 0;
                    let mut widths: Vec<f32> = Vec::new();
                    let mut counts: Vec<usize> = Vec::new();
                    while head < queue.len() {
                        if head & 1023 == 0 {
                            check_cancel(cancel)?;
                        }
                        let v = queue[head];
                        head += 1;
                        let d = depth[v];
                        if widths.len() <= d {
                            widths.push(0.0);
                            counts.push(0);
                        }
                        widths[d] = widths[d].max(graph.nodes[v].visual_len);
                        counts[d] += 1;
                        for endpoint in [2 * v, 2 * v + 1] {
                            for &entry in ends.row(endpoint) {
                                let entry = entry as usize;
                                let nb = entry / 2;
                                if depth[nb] == usize::MAX {
                                    depth[nb] = d + 1;
                                    reverse[nb] = entry % 2 == 1;
                                    queue.push(nb);
                                }
                            }
                        }
                    }
                    let area: f32 = widths
                        .iter()
                        .zip(&counts)
                        .map(|(&w, &count)| {
                            (w + physics_spacing) * physics_spacing * 2.0 * count as f32
                        })
                        .sum();
                    let max_rows = (area.sqrt() / (physics_spacing * 2.0)).ceil().max(1.0) as usize;
                    let mut x = vec![0.0; widths.len()];
                    for d in 1..x.len() {
                        x[d] = x[d - 1]
                            + counts[d - 1].div_ceil(max_rows) as f32
                                * (widths[d - 1] + physics_spacing);
                    }
                    let mut rows = vec![0; widths.len()];
                    for v in queue {
                        let d = depth[v];
                        let column = rows[d] / max_rows;
                        let y = ((rows[d] % max_rows) as f32
                            - (counts[d].min(max_rows) - 1) as f32 * 0.5)
                            * physics_spacing
                            * 2.0;
                        rows[d] += 1;
                        let count = node_pts_count[v];
                        for j in 0..count {
                            let index = if reverse[v] { count - 1 - j } else { j };
                            positions[node_pts_start[v] + index] = [
                                x[d] + column as f32 * (widths[d] + physics_spacing)
                                    + graph.nodes[v].visual_len * j as f32 / (count - 1) as f32,
                                y,
                            ];
                        }
                    }
                }
            }
        }

        // Circular components get an ordered closed path for a weak area
        // preservation constraint. Branched cyclic components deliberately do
        // not: their topology is handled by generic graph constraints instead.
        let ring_paths = {
            let mut offsets = Vec::with_capacity(component_count + 1);
            offsets.push(0u32);
            let mut values = Vec::new();
            for (ci, &is_circular) in circular.iter().enumerate() {
                let comp = components.row(ci);
                if is_circular && !comp.is_empty() {
                    let mut entry = comp[0] as usize * 2;
                    for _ in 0..comp.len() {
                        let node = entry / 2;
                        let start = node_pts_start[node];
                        let range = (start..start + node_pts_count[node]).map(|p| p as u32);
                        if entry.is_multiple_of(2) {
                            values.extend(range);
                        } else {
                            values.extend(range.rev());
                        }
                        entry = ends.row(entry ^ 1)[0] as usize;
                    }
                }
                offsets.push(values.len() as u32);
            }
            Csr { offsets, values }
        };
        // Release the construction-only adjacency before the solver allocates.
        drop(ends);
        drop(adjacency);
        check_cancel(cancel)?;

        // ── Build phys_to_node and phys_chain_idx lookups ────────────────────
        let mut phys_to_node: Vec<u32> = vec![0u32; total_pts];
        let mut phys_chain_idx: Vec<u8> = vec![0u8; total_pts];
        for ni in 0..n {
            let s = node_pts_start[ni];
            let c = node_pts_count[ni];
            for j in 0..c {
                phys_to_node[s + j] = ni as u32;
                phys_chain_idx[s + j] = j.min(255) as u8;
            }
        }
        check_cancel(cancel)?;

        // ── Generic PBD interaction topology ────────────────────────────────
        // This graph is independent of the FMMM/Rust layout solver. It is used
        // only while the user manipulates a component. Within-contig pairs are
        // unique by construction; graph links are deduplicated against them and
        // against each other, keeping the first occurrence.
        let mut link_constraints: Vec<[u32; 3]> = Vec::new();
        {
            let mut seen = ahash::AHashSet::<u64>::new();
            for edge in valid_edges() {
                let a = edge_from_point(
                    &node_pts_start,
                    &node_pts_count,
                    edge.from,
                    edge.from_strand,
                );
                let b = edge_to_point(&node_pts_start, &node_pts_count, edge.to, edge.to_strand);
                if a == b {
                    continue;
                }
                let (lo, hi) = (a.min(b), a.max(b));
                if hi == lo + 1 && phys_to_node[lo] == phys_to_node[hi] {
                    continue;
                }
                if seen.insert(((lo as u64) << 32) | hi as u64) {
                    link_constraints.push([comp_ids[edge.from], a as u32, b as u32]);
                }
            }
        }
        check_cancel(cancel)?;
        let mut distance_offsets = vec![0usize; component_count + 1];
        let mut bend_offsets = vec![0usize; component_count + 1];
        for v in 0..n {
            let ci = comp_ids[v] as usize;
            distance_offsets[ci + 1] += node_pts_count[v] - 1;
            bend_offsets[ci + 1] += node_pts_count[v].saturating_sub(2);
        }
        for constraint in &link_constraints {
            distance_offsets[constraint[0] as usize + 1] += 1;
        }
        for ci in 0..component_count {
            distance_offsets[ci + 1] += distance_offsets[ci];
            bend_offsets[ci + 1] += bend_offsets[ci];
        }
        let distance_total = distance_offsets[component_count];
        anyhow::ensure!(
            distance_total < NO_INDEX as usize,
            "Graph has too many layout constraints"
        );
        let mut pbd_distances = vec![[0u32; 2]; distance_total];
        let mut pbd_bends = vec![[0u32; 2]; bend_offsets[component_count]];
        let mut distance_cursor = distance_offsets[..component_count].to_vec();
        let mut bend_cursor = bend_offsets[..component_count].to_vec();
        for v in 0..n {
            let ci = comp_ids[v] as usize;
            let start = node_pts_start[v];
            let count = node_pts_count[v];
            for j in 0..count - 1 {
                pbd_distances[distance_cursor[ci]] = [(start + j) as u32, (start + j + 1) as u32];
                distance_cursor[ci] += 1;
            }
            for j in 0..count.saturating_sub(2) {
                pbd_bends[bend_cursor[ci]] = [(start + j) as u32, (start + j + 2) as u32];
                bend_cursor[ci] += 1;
            }
        }
        for [ci, a, b] in link_constraints {
            let ci = ci as usize;
            pbd_distances[distance_cursor[ci]] = [a, b];
            distance_cursor[ci] += 1;
        }
        drop(distance_cursor);
        drop(bend_cursor);
        let to_u32 = |offsets: Vec<usize>| offsets.into_iter().map(|o| o as u32).collect();
        let pbd_distance_offsets: Vec<u32> = to_u32(distance_offsets);
        let pbd_bend_offsets: Vec<u32> = to_u32(bend_offsets);

        // Particle adjacency through distance constraints, in constraint order.
        let mut pbd_adjacency_offsets = vec![0u32; total_pts + 1];
        for &[a, b] in &pbd_distances {
            pbd_adjacency_offsets[a as usize + 1] += 1;
            pbd_adjacency_offsets[b as usize + 1] += 1;
        }
        for pi in 0..total_pts {
            pbd_adjacency_offsets[pi + 1] += pbd_adjacency_offsets[pi];
        }
        let mut cursor = pbd_adjacency_offsets[..total_pts].to_vec();
        let mut pbd_adjacency = vec![[0u32; 2]; pbd_adjacency_offsets[total_pts] as usize];
        for (index, &[a, b]) in pbd_distances.iter().enumerate() {
            pbd_adjacency[cursor[a as usize] as usize] = [b, index as u32];
            cursor[a as usize] += 1;
            pbd_adjacency[cursor[b as usize] as usize] = [a, index as u32];
            cursor[b as usize] += 1;
        }
        drop(cursor);
        check_cancel(cancel)?;

        let active_count = (0..component_count)
            .filter(|&ci| !fixed[ci])
            .flat_map(|ci| components.row(ci))
            .map(|&v| node_pts_count[v as usize])
            .sum();

        let mut report = ReuseReport {
            reused_components: reused.iter().filter(|&&flag| flag).count(),
            components: component_count,
            node_reused: Vec::new(),
        };
        if report.reused_any() {
            report.node_reused = comp_ids.iter().map(|&ci| is_reused(ci as usize)).collect();
        }

        let topo = Topology {
            physics_spacing,
            phys_to_node,
            phys_chain_idx,
            comp_ids,
            components,
            circular,
            linear,
            fixed,
            active_count,
            pbd_distances,
            pbd_distance_offsets,
            pbd_bends,
            pbd_bend_offsets,
            pbd_adjacency_offsets,
            pbd_adjacency,
            ring_paths,
            springs: OnceLock::new(),
        };
        let mut layout = Self {
            positions,
            node_pts_start: Arc::from(node_pts_start),
            node_pts_count: Arc::from(node_pts_count),
            topo: Arc::new(topo),
            rest: Arc::new(PbdRest::default()),
            scratch: Scratch::default(),
            user_positioned: false,
            revision: 0,
            iteration: 0,
            converged: false,
        };
        check_cancel(cancel)?;
        if let Some(positions) = saved_positions {
            layout.restore_positions(positions)?;
            check_cancel(cancel)?;
            return Ok((layout, report));
        }
        layout.converged = match backend {
            #[cfg(feature = "ogdf")]
            LayoutBackend::Bandage => layout.seed_with_bandage(graph, &reused),
            LayoutBackend::Rust => layout.seed_with_rust(graph, cancel, &reused)?,
            #[cfg(feature = "gpu")]
            LayoutBackend::Gpu => layout.seed_with_gpu(graph, cancel, &reused)?,
        };
        check_cancel(cancel)?;
        layout.orient_tall_components(&reused);
        layout.pack_components_cancellable(cancel)?;
        layout.refresh_pbd_rest_geometry();
        check_cancel(cancel)?;
        Ok((layout, report))
    }

    /// Components left out of the generic solver: linear and fixed ones are
    /// seeded directly, reused ones keep their cached geometry.
    fn solver_skips(&self, ci: usize, reused: &[bool]) -> bool {
        self.topo.fixed[ci] || self.topo.linear[ci] || reused.get(ci).copied().unwrap_or(false)
    }

    /// Preprocess the view into the springs and particle ranges used by the
    /// initial layout. Larger components can solve short segments as centers.
    fn solver_samples(
        &self,
        graph: &ViewGraph,
        cancel: &AtomicBool,
        reused: &[bool],
        min_compact_segments: Option<usize>,
    ) -> anyhow::Result<Option<SolverSamples>> {
        let topo = &*self.topo;
        let active: usize = (0..topo.component_count())
            .filter(|&ci| !topo.fixed[ci] && !reused.get(ci).copied().unwrap_or(false))
            .flat_map(|ci| topo.component_nodes(ci))
            .map(|&v| self.node_pts_count[v as usize])
            .sum();
        if active == 0 {
            return Ok(None);
        }
        let max_samples = if active > 100_000 { 2 } else { MAX_PTS };
        let mut endpoints = vec![[NO_INDEX; 2]; self.num_nodes()];
        let mut sample_count = 0;
        let mut edges = Vec::new();
        let mut component_offsets = Some(vec![0]);
        let mut last_component = None;
        let mut compact_segments = 0;
        let compact_length = topo.physics_spacing * COMPACT_LAYOUT_MAX_SPACING;

        for (v, endpoint) in endpoints.iter_mut().enumerate() {
            if v & 1023 == 0 {
                check_cancel(cancel)?;
            }
            let component = topo.node_component(v);
            if self.solver_skips(component, reused) {
                continue;
            }
            let count = self.node_pts_count[v];
            let length = graph.nodes[v].visual_len;
            let compact = length <= compact_length
                && min_compact_segments
                    .is_some_and(|minimum| topo.component_nodes(component).len() >= minimum);
            let samples = if compact { 1 } else { count.min(max_samples) };
            compact_segments += usize::from(compact);
            let start = sample_count;
            if let Some(last) = last_component
                && last != component
            {
                if last > component {
                    // Views constructed directly can interleave components.
                    component_offsets = None;
                } else if let Some(offsets) = &mut component_offsets {
                    offsets.push(start);
                }
            }
            last_component = Some(component);
            for j in 1..samples {
                let previous = (j - 1) * (count - 1) / (samples - 1);
                let current = j * (count - 1) / (samples - 1);
                edges.push(rust_layout::Edge {
                    a: (start + j - 1) as u32,
                    b: (start + j) as u32,
                    desired: length * (current - previous) as f32 / (count - 1) as f32,
                });
            }
            sample_count += samples;
            *endpoint = [start as u32, (sample_count - 1) as u32];
        }
        if sample_count == 0 {
            return Ok(None);
        }

        // A center spring includes the distance through each compact segment
        // from its center to the end attached to the GFA link.
        let graph_edge_desired = topo.physics_spacing * GRAPH_EDGE_RATIO;
        for (index, edge) in graph.edges.iter().enumerate() {
            if index & 4095 == 0 {
                check_cancel(cancel)?;
            }
            let (Some(&from), Some(&to)) = (endpoints.get(edge.from), endpoints.get(edge.to))
            else {
                continue;
            };
            let a = from[usize::from(edge.from_strand == Strand::Forward)];
            let b = to[usize::from(edge.to_strand == Strand::Reverse)];
            if a == NO_INDEX || b == NO_INDEX || a == b {
                continue;
            }
            let mut desired = link_desired(edge.kind, graph_edge_desired);
            if from[0] == from[1] {
                desired += graph.nodes[edge.from].visual_len * 0.5;
            }
            if to[0] == to[1] {
                desired += graph.nodes[edge.to].visual_len * 0.5;
            }
            edges.push(rust_layout::Edge { a, b, desired });
        }
        if let Some(offsets) = &mut component_offsets {
            offsets.push(sample_count);
        }
        log::debug!(
            "Initial layout uses {sample_count} particles, {} springs and {compact_segments} compact segments",
            edges.len(),
        );
        Ok(Some(SolverSamples {
            endpoints,
            sample_count,
            edges,
            component_offsets,
        }))
    }

    /// Reconstruct display and drag geometry from the solver particles.
    fn apply_samples(
        &mut self,
        graph: &ViewGraph,
        endpoints: &[[u32; 2]],
        output: &[Pos2],
        cancel: &AtomicBool,
    ) -> anyhow::Result<()> {
        let mut axes = Vec::new();
        if endpoints.iter().any(|&[a, b]| a != NO_INDEX && a == b) {
            axes.resize(output.len(), [0.0; 2]);
            for (index, edge) in graph.edges.iter().enumerate() {
                if index & 4095 == 0 {
                    check_cancel(cancel)?;
                }
                let (Some(&from), Some(&to)) = (endpoints.get(edge.from), endpoints.get(edge.to))
                else {
                    continue;
                };
                if from[0] == NO_INDEX
                    || to[0] == NO_INDEX
                    || (from[0] != from[1] && to[0] != to[1])
                {
                    continue;
                }
                let from_end = usize::from(edge.from_strand == Strand::Forward);
                let to_end = usize::from(edge.to_strand == Strand::Reverse);
                let a = from[from_end] as usize;
                let b = to[to_end] as usize;
                let delta = [output[b][0] - output[a][0], output[b][1] - output[a][1]];
                let magnitude = delta[0].hypot(delta[1]);
                if magnitude > 1e-4 {
                    let unit = [delta[0] / magnitude, delta[1] / magnitude];
                    if from[0] == from[1] {
                        let sign = if from_end == 1 { 1.0 } else { -1.0 };
                        axes[a][0] += sign * unit[0];
                        axes[a][1] += sign * unit[1];
                    }
                    if to[0] == to[1] {
                        let sign = if to_end == 1 { -1.0 } else { 1.0 };
                        axes[b][0] += sign * unit[0];
                        axes[b][1] += sign * unit[1];
                    }
                }
            }
        }

        for (node, &[a, b]) in endpoints.iter().enumerate() {
            if node & 1023 == 0 {
                check_cancel(cancel)?;
            }
            if a == NO_INDEX {
                continue;
            }
            let (first, last) = (a as usize, b as usize);
            let start = self.node_pts_start[node];
            let count = self.node_pts_count[node];
            let positions = &mut self.positions[start..start + count];
            if first == last {
                let center = output[first];
                let axis = axes[first];
                let magnitude = axis[0].hypot(axis[1]);
                let half = graph.nodes[node].visual_len * 0.5;
                let offset = if magnitude > 1e-4 {
                    [axis[0] / magnitude * half, axis[1] / magnitude * half]
                } else {
                    [half, 0.0]
                };
                for (i, point) in positions.iter_mut().enumerate() {
                    let t = 2.0 * i as f32 / (count - 1) as f32 - 1.0;
                    *point = [center[0] + t * offset[0], center[1] + t * offset[1]];
                }
            } else {
                let spans = last - first;
                for i in first..last {
                    let lo = (i - first) * (count - 1) / spans;
                    let hi = (i + 1 - first) * (count - 1) / spans;
                    for (offset, point) in positions[lo..=hi].iter_mut().enumerate() {
                        let t = offset as f32 / (hi - lo) as f32;
                        *point = [
                            output[i][0] * (1.0 - t) + output[i + 1][0] * t,
                            output[i][1] * (1.0 - t) + output[i + 1][1] * t,
                        ];
                    }
                }
            }
        }
        Ok(())
    }

    /// Use Bandage's bundled OGDF FMMM implementation on connected, non-ring
    /// polylines. Isolated contigs and explicit circles need no force solve.
    #[cfg(feature = "ogdf")]
    fn seed_with_bandage(&mut self, graph: &ViewGraph, reused: &[bool]) -> bool {
        let cancel = AtomicBool::new(false);
        let Ok(Some(SolverSamples {
            endpoints,
            sample_count,
            edges,
            ..
        })) = self.solver_samples(graph, &cancel, reused, None)
        else {
            return true;
        };
        let mut output = vec![[0.0_f32; 2]; sample_count];
        let mut from = Vec::with_capacity(edges.len());
        let mut to = Vec::with_capacity(edges.len());
        let mut lengths = Vec::with_capacity(edges.len());
        for edge in edges {
            from.push(edge.a);
            to.push(edge.b);
            lengths.push(edge.desired);
        }
        // SAFETY: buffers have the declared lengths, endpoint indices refer to
        // output, and the C++ boundary catches exceptions and retains no pointers.
        let status = unsafe {
            bandage_initial_layout(
                output.len(),
                from.len(),
                from.as_ptr(),
                to.as_ptr(),
                lengths.as_ptr(),
                output.as_mut_ptr().cast::<f32>(),
            )
        };
        if status != 0 || !output.iter().flatten().all(|v| v.is_finite()) {
            log::warn!("Bandage FMMM initialization failed ({status}); using fallback placement");
            return false;
        }
        self.apply_samples(graph, &endpoints, &output, &cancel)
            .is_ok()
    }

    /// Use Graphite's Rust multilevel Barnes-Hut backend.
    fn seed_with_rust(
        &mut self,
        graph: &ViewGraph,
        cancel: &AtomicBool,
        reused: &[bool],
    ) -> anyhow::Result<bool> {
        self.seed_with_rust_inner(graph, cancel, None, reused)
    }

    #[cfg(feature = "gpu")]
    fn seed_with_gpu(
        &mut self,
        graph: &ViewGraph,
        cancel: &AtomicBool,
        reused: &[bool],
    ) -> anyhow::Result<bool> {
        let gpu = crate::gpu_layout::GpuRepulsion::new()?;
        self.seed_with_rust_inner(graph, cancel, Some(&gpu), reused)
    }

    fn seed_with_rust_inner(
        &mut self,
        graph: &ViewGraph,
        cancel: &AtomicBool,
        gpu: Option<&crate::gpu_layout::GpuRepulsion>,
        reused: &[bool],
    ) -> anyhow::Result<bool> {
        check_cancel(cancel)?;
        let Some(SolverSamples {
            endpoints,
            sample_count,
            edges,
            component_offsets,
        }) = self.solver_samples(graph, cancel, reused, Some(COMPACT_LAYOUT_MIN_SEGMENTS))?
        else {
            return Ok(true);
        };
        let mut output = vec![[0.0_f32; 2]; sample_count];
        if let Err(error) = rust_layout::initial_layout_cancellable_with_gpu(
            edges,
            component_offsets.as_deref(),
            &mut output,
            cancel,
            gpu,
        ) {
            check_cancel(cancel)?;
            if gpu.is_some() {
                anyhow::bail!("GPU initial layout failed: {error}");
            }
            log::warn!("Rust initial layout failed ({error}); using fallback placement");
            return Ok(false);
        }
        self.apply_samples(graph, &endpoints, &output, cancel)?;
        check_cancel(cancel)?;
        Ok(true)
    }

    /// Positions of every particle of component `ci`, for the given closure.
    #[inline]
    fn for_component_points(
        topo: &Topology,
        starts: &[usize],
        counts: &[usize],
        ci: usize,
        mut f: impl FnMut(usize),
    ) {
        for &v in topo.component_nodes(ci) {
            let start = starts[v as usize];
            for pi in start..start + counts[v as usize] {
                f(pi);
            }
        }
    }

    /// Rotate tall solved components by 90 degrees before packing. Bandage
    /// performs a more expensive angle sweep for the same purpose; this cheap
    /// pass keeps elongated components horizontal in the overview. Reused
    /// components keep the orientation the user already saw.
    fn orient_tall_components(&mut self, reused: &[bool]) {
        let topo = Arc::clone(&self.topo);
        for ci in 0..topo.component_count() {
            if reused.get(ci).copied().unwrap_or(false) {
                continue;
            }
            let mut lo = [f32::INFINITY; 2];
            let mut hi = [f32::NEG_INFINITY; 2];
            let positions = &self.positions;
            Self::for_component_points(
                &topo,
                &self.node_pts_start,
                &self.node_pts_count,
                ci,
                |pi| {
                    let p = positions[pi];
                    lo[0] = lo[0].min(p[0]);
                    lo[1] = lo[1].min(p[1]);
                    hi[0] = hi[0].max(p[0]);
                    hi[1] = hi[1].max(p[1]);
                },
            );
            if hi[1] - lo[1] <= hi[0] - lo[0] {
                continue;
            }
            let positions = &mut self.positions;
            Self::for_component_points(
                &topo,
                &self.node_pts_start,
                &self.node_pts_count,
                ci,
                |pi| {
                    let p = &mut positions[pi];
                    let old_x = p[0];
                    p[0] = -p[1];
                    p[1] = old_x;
                },
            );
        }
    }

    /// Hybrid component packing:
    ///
    /// 1. Rasterize the actual component silhouette.
    /// 2. Reduce each silhouette to per-column bottom/top profiles.
    /// 3. Place profiles with a shape-aware skyline, pruning losing candidates.
    ///    Circular assemblies use a filled ellipse footprint, protecting
    ///    their interior while allowing unrelated components to occupy the
    ///    otherwise wasted corners of their bounding square.
    ///
    /// This keeps the predictable speed of rectangular packing while avoiding
    /// the large empty rows caused by circles and irregular branched graphs.
    fn pack_components(&mut self) {
        self.pack_components_cancellable(&AtomicBool::new(false))
            .expect("uncancelled component packing");
    }

    fn pack_components_cancellable(&mut self, cancel: &AtomicBool) -> anyhow::Result<()> {
        check_cancel(cancel)?;
        let topo = Arc::clone(&self.topo);
        let component_count = topo.component_count();
        if component_count == 0 {
            return Ok(());
        }

        let cell_size = (topo.physics_spacing * PACK_CELL_SCALE).max(1.0);

        let mut bounds: Vec<(Pos2, Pos2)> = Vec::with_capacity(component_count);
        for ci in 0..component_count {
            if ci & 1023 == 0 {
                check_cancel(cancel)?;
            }
            let mut lo = [f32::INFINITY; 2];
            let mut hi = [f32::NEG_INFINITY; 2];
            let positions = &self.positions;
            Self::for_component_points(
                &topo,
                &self.node_pts_start,
                &self.node_pts_count,
                ci,
                |pi| {
                    let p = positions[pi];
                    lo[0] = lo[0].min(p[0]);
                    lo[1] = lo[1].min(p[1]);
                    hi[0] = hi[0].max(p[0]);
                    hi[1] = hi[1].max(p[1]);
                },
            );
            bounds.push((lo, hi));
        }

        let mut footprints = Vec::with_capacity(component_count);
        for (ci, &(lo, hi)) in bounds.iter().enumerate() {
            check_cancel(cancel)?;
            let raw_width = (((hi[0] - lo[0]) / cell_size).ceil() as usize + 1).max(1);
            let mut bottom = vec![i32::MAX; raw_width];
            let mut top = vec![i32::MIN; raw_width];

            if topo.circular[ci] {
                // Build the filled ellipse directly as a pair of column
                // profiles. This is O(diameter), instead of inserting every
                // interior cell into a HashSet (O(area)).
                let width_cells = (raw_width - 1).max(1) as f32;
                let height_cells = ((hi[1] - lo[1]) / cell_size).ceil().max(1.0);
                let cx = width_cells * 0.5;
                let cy = height_cells * 0.5;
                let rx = cx.max(0.5);
                let ry = cy.max(0.5);

                for x in 0..raw_width {
                    if x & 1023 == 0 {
                        check_cancel(cancel)?;
                    }
                    let nx = (x as f32 - cx) / rx;
                    if nx.abs() > 1.0 {
                        continue;
                    }
                    let extent = ry * (1.0 - nx * nx).max(0.0).sqrt();
                    bottom[x] = (cy - extent).floor() as i32;
                    top[x] = (cy + extent).ceil() as i32;
                }
            } else {
                // Rasterize straight into the per-column profiles. No per-cell
                // HashSet is needed because the skyline packer only consumes
                // the lower and upper envelope of each footprint.
                for index in topo.distance_range(ci) {
                    if index & 1023 == 0 {
                        check_cancel(cancel)?;
                    }
                    let [a, b] = topo.pbd_distances[index];
                    rasterize_pack_segment_profile(
                        &mut bottom,
                        &mut top,
                        self.positions[a as usize],
                        self.positions[b as usize],
                        lo,
                        cell_size,
                    );
                }

                // Defensive fallback for degenerate components.
                if !bottom.iter().zip(&top).any(|(&a, &b)| a <= b) {
                    let positions = &self.positions;
                    Self::for_component_points(
                        &topo,
                        &self.node_pts_start,
                        &self.node_pts_count,
                        ci,
                        |pi| {
                            let p = positions[pi];
                            update_pack_profile(
                                &mut bottom,
                                &mut top,
                                ((p[0] - lo[0]) / cell_size).floor() as i32,
                                ((p[1] - lo[1]) / cell_size).floor() as i32,
                            );
                        },
                    );
                }
            }

            footprints.push(finish_pack_profile(bottom, top));
        }

        // Fast shape-aware skyline packing. A skyline stores only the highest
        // occupied cell in each output column. Together with each shape's
        // bottom/top profiles, the lowest non-overlapping y for a candidate x
        // is computed directly in O(width).
        let placements = pack_profiles(&footprints, cancel).map_err(anyhow::Error::msg)?;

        // Convert cell placements back to world-space translations.
        for ci in 0..component_count {
            if ci & 1023 == 0 {
                check_cancel(cancel)?;
            }
            let (lo, _) = bounds[ci];
            let shape = &footprints[ci];
            let (px, py) = placements[ci];
            let new_lo = [
                (px + shape.anchor_x) as f32 * cell_size,
                (py + shape.anchor_y) as f32 * cell_size,
            ];
            let delta = [new_lo[0] - lo[0], new_lo[1] - lo[1]];
            let positions = &mut self.positions;
            Self::for_component_points(
                &topo,
                &self.node_pts_start,
                &self.node_pts_count,
                ci,
                |pi| {
                    positions[pi][0] += delta[0];
                    positions[pi][1] += delta[1];
                },
            );
        }
        Ok(())
    }

    /// Restore positions only after validation; failed restores leave the layout
    /// untouched. Manual placement remains settled and is never repacked.
    pub fn restore_positions(&mut self, positions: &[Pos2]) -> anyhow::Result<()> {
        anyhow::ensure!(
            positions.len() == self.positions.len(),
            "Saved layout has an incompatible position count"
        );
        anyhow::ensure!(
            positions.iter().flatten().all(|v| v.is_finite()),
            "Saved layout contains non-finite coordinates"
        );
        self.positions.copy_from_slice(positions);
        self.refresh_pbd_rest_geometry();
        self.user_positioned = true;
        self.scratch.drag_component = None;
        self.scratch.drag_anchor = None;
        self.scratch.drag_region = None;
        self.scratch.drag_lra.fill(f32::INFINITY);
        self.scratch.disp.fill([0.0; 2]);
        self.scratch.prev_drag_force.fill([0.0; 2]);
        self.iteration = 0;
        self.converged = true;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// Capture the final layout geometry as the rest state for interactive
    /// PBD manipulation. This runs after FMMM/Rust placement, orientation and
    /// packing so the first grab never snaps to a different spring geometry.
    fn refresh_pbd_rest_geometry(&mut self) {
        let positions = &self.positions;
        let topo = &*self.topo;
        let length = |&[a, b]: &[u32; 2]| {
            let a = positions[a as usize];
            let b = positions[b as usize];
            (b[0] - a[0]).hypot(b[1] - a[1]).max(0.001)
        };
        self.rest = Arc::new(PbdRest {
            distances: topo.pbd_distances.iter().map(length).collect(),
            bends: topo.pbd_bends.iter().map(length).collect(),
            ring_area: (0..topo.component_count())
                .map(|ci| polygon_signed_area(positions, topo.ring_paths.row(ci)))
                .collect(),
        });
    }

    /// Start or retarget a PBD grab and compute Long Range Attachment limits.
    /// The LRA radius for every particle is its shortest rest-length path from
    /// the grabbed particle through the component's constraint graph.
    fn prepare_pbd_drag(&mut self, pi: usize) -> Option<usize> {
        if pi >= self.positions.len() {
            return None;
        }
        let topo = &*self.topo;
        let ci = topo.point_component(pi);
        let scratch = &mut self.scratch;
        if scratch.drag_anchor == Some(pi)
            && scratch.drag_component == Some(ci)
            && scratch.drag_region.is_some()
        {
            return Some(ci);
        }

        scratch.drag_component = Some(ci);
        scratch.drag_anchor = Some(pi);
        let mut component_points = 0;
        let local = !topo.component_nodes(ci).iter().all(|&node| {
            component_points += self.node_pts_count[node as usize];
            component_points <= DRAG_REGION_POINTS
        });
        let lra = &mut scratch.drag_lra;
        if lra.len() == self.positions.len() {
            lra.fill(f32::INFINITY);
        } else {
            *lra = vec![f32::INFINITY; self.positions.len()];
        }
        lra[pi] = 0.0;

        // Reserve room for all points of a segment on first reaching it.
        // Only traverse admitted segments so a fixed boundary can split links
        // but can never pin one end of a movable segment.
        let mut segments = ahash::AHashSet::new();
        let mut remaining = DRAG_REGION_POINTS;
        let mut settled: Vec<(u32, f32)> = Vec::new();
        let mut touched: Vec<u32> = Vec::new();
        let mut heap = BinaryHeap::new();
        heap.push(HeapState {
            cost: 0.0,
            node: pi,
        });

        while let Some(HeapState { cost, node }) = heap.pop() {
            if cost > lra[node] {
                continue;
            }
            if local {
                let segment = topo.phys_to_node[node] as usize;
                if !segments.contains(&segment) {
                    let count = self.node_pts_count[segment];
                    if count > remaining {
                        continue;
                    }
                    remaining -= count;
                    segments.insert(segment);
                }
                settled.push((node as u32, cost));
            }
            for &[next, constraint] in topo.adjacency(node) {
                let next = next as usize;
                if topo.point_component(next) != ci {
                    continue;
                }
                let next_cost = cost + self.rest.distances[constraint as usize];
                if next_cost < lra[next] {
                    if local && lra[next] == f32::INFINITY {
                        touched.push(next as u32);
                    }
                    lra[next] = next_cost;
                    heap.push(HeapState {
                        cost: next_cost,
                        node: next,
                    });
                }
            }
        }

        let region = if local {
            for &point in &touched {
                lra[point as usize] = f32::INFINITY;
            }
            for &(point, cost) in &settled {
                lra[point as usize] = cost;
            }
            let rest = &*self.rest;
            let mut points: Vec<u32> = settled.iter().map(|&(point, _)| point).collect();
            let mut local_index: ahash::AHashMap<u32, u32> = points
                .iter()
                .enumerate()
                .map(|(index, &point)| (point, index as u32))
                .collect();
            let mut local_pair = |[a, b]: [u32; 2]| {
                [a, b].map(|point| {
                    *local_index.entry(point).or_insert_with(|| {
                        points.push(point);
                        (points.len() - 1) as u32
                    })
                })
            };
            let mut distance_ids: Vec<u32> = settled
                .iter()
                .flat_map(|&(point, _)| topo.adjacency(point as usize))
                .map(|&[_, constraint]| constraint)
                .collect();
            distance_ids.sort_unstable();
            distance_ids.dedup();
            let distances = distance_ids
                .into_iter()
                .map(|index| {
                    let index = index as usize;
                    (local_pair(topo.pbd_distances[index]), rest.distances[index])
                })
                .collect();
            let mut nodes: Vec<_> = segments.into_iter().collect();
            nodes.sort_unstable();
            // Bends are ordered by their first point within a component.
            let range = topo.bend_range(ci);
            let component_bends = &topo.pbd_bends[range.clone()];
            let mut bends = Vec::new();
            for &node in &nodes {
                let count = self.node_pts_count[node].saturating_sub(2);
                if count == 0 {
                    continue;
                }
                let start = self.node_pts_start[node] as u32;
                let offset = component_bends.partition_point(|pair| pair[0] < start);
                let lengths = &rest.bends[range.start + offset..range.start + offset + count];
                bends.extend(
                    component_bends[offset..offset + count]
                        .iter()
                        .zip(lengths)
                        .map(|(&pair, &length)| (local_pair(pair), length)),
                );
            }
            DragRegion {
                local,
                points,
                movable: settled.len(),
                limits: settled.iter().map(|&(_, cost)| cost).collect(),
                distances,
                bends,
                buffer: Vec::new(),
                nodes: nodes.into(),
            }
        } else {
            let mut nodes: Vec<usize> = topo
                .component_nodes(ci)
                .iter()
                .map(|&v| v as usize)
                .collect();
            nodes.sort_unstable();
            DragRegion {
                local,
                points: Vec::new(),
                movable: 0,
                limits: Vec::new(),
                distances: Vec::new(),
                bends: Vec::new(),
                buffer: Vec::new(),
                nodes: nodes.into(),
            }
        };
        scratch.drag_region = Some(region);

        Some(ci)
    }

    /// View nodes the grab of physics point `pi` can move, once a drag of
    /// that point has started.
    pub fn drag_nodes(&self, pi: usize) -> Option<&Arc<[usize]>> {
        (self.scratch.drag_anchor == Some(pi))
            .then_some(self.scratch.drag_region.as_ref())
            .flatten()
            .map(|region| &region.nodes)
    }

    /// Capture the positions that a grab can change before applying its first move.
    pub(crate) fn drag_edit_positions(&mut self, pi: usize) -> Vec<(usize, Pos2)> {
        let Some(ci) = self.prepare_pbd_drag(pi) else {
            return Vec::new();
        };
        let region = self.scratch.drag_region.as_ref().unwrap();
        if region.local {
            return region.points[..region.movable]
                .iter()
                .map(|&point| (point as usize, self.positions[point as usize]))
                .collect();
        }
        let mut before = Vec::new();
        Self::for_component_points(
            &self.topo,
            &self.node_pts_start,
            &self.node_pts_count,
            ci,
            |point| before.push((point, self.positions[point])),
        );
        before
    }

    /// PBD over a local region: like [`Self::drag_pbd_to`], but only the
    /// region's points move and its boundary constraints pull against fixed
    /// outside points. The grabbed point is local index 0.
    fn drag_local_region(&mut self, region: &mut DragRegion, pos: Pos2) {
        let DragRegion {
            points,
            movable,
            limits,
            distances,
            bends,
            buffer,
            ..
        } = region;
        let movable = *movable;
        buffer.clear();
        buffer.extend(points.iter().map(|&point| self.positions[point as usize]));
        let fixed = |point: u32| point == 0 || point as usize >= movable;
        let project_lra = |buffer: &mut [Pos2]| {
            let anchor = buffer[0];
            for (position, &max_distance) in buffer[1..movable].iter_mut().zip(&limits[1..]) {
                let dx = position[0] - anchor[0];
                let dy = position[1] - anchor[1];
                let distance = (dx * dx + dy * dy).sqrt();
                if distance > max_distance && distance > 0.001 {
                    let scale = max_distance / distance;
                    *position = [anchor[0] + dx * scale, anchor[1] + dy * scale];
                }
            }
        };
        let satisfy = |buffer: &mut [Pos2], &([a, b], wanted): &([u32; 2], f32), stiffness| {
            satisfy_distance_between(
                buffer,
                a as usize,
                b as usize,
                wanted,
                fixed(a),
                fixed(b),
                stiffness,
            );
        };
        for _ in 0..PBD_ITERATIONS {
            buffer[0] = pos;
            project_lra(buffer);
            for constraint in distances.iter() {
                satisfy(buffer, constraint, 1.0);
            }
            for constraint in distances.iter().rev() {
                satisfy(buffer, constraint, 1.0);
            }
            for constraint in bends.iter() {
                satisfy(buffer, constraint, PBD_BEND_STIFFNESS);
            }
            buffer[0] = pos;
            project_lra(buffer);
        }
        buffer[0] = pos;
        for (&point, &position) in points[..movable].iter().zip(buffer.iter()) {
            self.positions[point as usize] = position;
        }
    }

    fn project_lra(&mut self, ci: usize, pinned: usize) {
        let anchor = self.positions[pinned];
        let positions = &mut self.positions;
        let lra = &self.scratch.drag_lra;
        Self::for_component_points(
            &self.topo,
            &self.node_pts_start,
            &self.node_pts_count,
            ci,
            |pi| {
                if pi == pinned {
                    return;
                }
                let max_distance = lra[pi];
                if !max_distance.is_finite() {
                    return;
                }
                let dx = positions[pi][0] - anchor[0];
                let dy = positions[pi][1] - anchor[1];
                let distance = (dx * dx + dy * dy).sqrt();
                if distance > max_distance && distance > 0.001 {
                    let scale = max_distance / distance;
                    positions[pi] = [anchor[0] + dx * scale, anchor[1] + dy * scale];
                }
            },
        );
    }

    /// Give segment lengths the last word when a finite drag solve cannot
    /// satisfy every constraint. The remaining extension goes into links.
    fn project_drag_segment_lengths(&mut self, pi: usize) {
        let region = self.scratch.drag_region.as_ref().unwrap();
        let grabbed_node = self.topo.phys_to_node[pi] as usize;
        for &node in region.nodes.iter() {
            let start = self.node_pts_start[node];
            let end = start + self.node_pts_count[node] - 1;
            // Intra-segment constraints are consecutive and are stored before
            // the link constraints in particle adjacency.
            let [next, constraint] = self.topo.adjacency(start)[0];
            debug_assert_eq!(next as usize, start + 1);
            let constraint = constraint as usize;
            let lengths = &self.rest.distances[constraint..constraint + end - start];
            let pivot = if node == grabbed_node {
                pi
            } else if self.scratch.drag_lra[start] <= self.scratch.drag_lra[end] {
                start
            } else {
                end
            };
            let (left, right) = self.positions[start..=end].split_at_mut(pivot - start);
            let (before, after) = lengths.split_at(pivot - start);
            let anchor = right[0];
            place_drag_chain(anchor, left.iter_mut().zip(before).rev(), [-1.0, 0.0]);
            place_drag_chain(anchor, right[1..].iter_mut().zip(after), [1.0, 0.0]);
        }
    }

    /// Generic Position-Based Dynamics manipulation for every component type.
    /// Distance and long-range attachment constraints pull linked segments
    /// along. Soft skip-one constraints resist bending within segments, and
    /// circular components weakly preserve their area. A final projection
    /// of the individual segments leaves any unresolved stretch in links.
    fn drag_pbd_to(&mut self, pos: Pos2, pi: usize) -> bool {
        let Some(ci) = self.prepare_pbd_drag(pi) else {
            return false;
        };

        self.user_positioned = true;
        if let Some(mut region) = self.scratch.drag_region.take_if(|region| region.local) {
            self.drag_local_region(&mut region, pos);
            self.scratch.drag_region = Some(region);
            self.project_drag_segment_lengths(pi);
            return true;
        }
        let topo = Arc::clone(&self.topo);
        let rest = Arc::clone(&self.rest);
        let distances = topo.distance_range(ci);
        let bends = topo.bend_range(ci);
        let ring = topo.ring_paths.row(ci);

        for _ in 0..PBD_ITERATIONS {
            self.positions[pi] = pos;

            // Global anti-stretch first, so distant branches respond
            // immediately instead of waiting for local corrections to travel.
            self.project_lra(ci, pi);

            for index in distances.clone() {
                let [a, b] = topo.pbd_distances[index];
                satisfy_distance_constraint(
                    &mut self.positions,
                    a as usize,
                    b as usize,
                    rest.distances[index],
                    pi,
                    1.0,
                );
            }
            for index in distances.clone().rev() {
                let [a, b] = topo.pbd_distances[index];
                satisfy_distance_constraint(
                    &mut self.positions,
                    a as usize,
                    b as usize,
                    rest.distances[index],
                    pi,
                    1.0,
                );
            }

            for index in bends.clone() {
                let [a, b] = topo.pbd_bends[index];
                satisfy_distance_constraint(
                    &mut self.positions,
                    a as usize,
                    b as usize,
                    rest.bends[index],
                    pi,
                    PBD_BEND_STIFFNESS,
                );
            }

            if !ring.is_empty() {
                preserve_ring_area(
                    &mut self.positions,
                    ring,
                    rest.ring_area[ci],
                    pi,
                    PBD_RING_AREA_STIFFNESS,
                );
            }

            self.positions[pi] = pos;
            self.project_lra(ci, pi);
        }

        self.project_drag_segment_lengths(pi);
        true
    }

    /// Apply and retain a manual move on the displayed layout.
    pub fn drag_preview_to(&mut self, pos: Pos2, pi: usize) {
        if !self.drag_pbd_to(pos, pi) {
            self.drag_to(pos, pi);
        }
        self.converged = true;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Move a whole contig (or a circular assembly) without stretching it.
    pub fn drag_to(&mut self, pos: Pos2, pi: usize) {
        if pi >= self.positions.len() {
            return;
        }
        self.user_positioned = true;
        let topo = Arc::clone(&self.topo);
        let v = topo.phys_to_node[pi] as usize;
        let ci = topo.node_component(v);
        self.scratch.drag_component = Some(ci);
        let delta = [
            pos[0] - self.positions[pi][0],
            pos[1] - self.positions[pi][1],
        ];
        if topo.circular[ci] {
            // Keep explicit circular assemblies intact when they are moved.
            let positions = &mut self.positions;
            Self::for_component_points(
                &topo,
                &self.node_pts_start,
                &self.node_pts_count,
                ci,
                |pi| {
                    positions[pi][0] += delta[0];
                    positions[pi][1] += delta[1];
                },
            );
        } else {
            // Match Bandage's "nearby pieces" feel for non-linear components:
            // the grabbed physics point follows the cursor exactly, while
            // progressively more distant points on the same contig move less.
            let start = self.node_pts_start[v];
            let count = self.node_pts_count[v];
            let grabbed_chain_idx = pi - start;
            for j in 0..count {
                let index_distance = j.abs_diff(grabbed_chain_idx) as f32;
                let drag_strength = 2.0_f32.powf(-index_distance.powf(1.8) / DRAG_FALLOFF_STRENGTH);
                let p = &mut self.positions[start + j];
                p[0] += delta[0] * drag_strength;
                p[1] += delta[1] * drag_strength;
            }
        }
    }

    // ── Force-directed step ───────────────────────────────────────────────────

    pub fn step(
        &mut self,
        graph: &ViewGraph,
        params: &LayoutParams,
        attractor: Option<([f32; 2], usize)>,
    ) {
        self.revision += 1;
        let total_pts = self.positions.len();
        if total_pts == 0 {
            self.converged = true;
            self.iteration += 1;
            return;
        }
        let attractor = attractor.filter(|(_, pi)| *pi < total_pts);
        if self.user_positioned && self.converged && attractor.is_none() {
            return;
        }
        if let Some((pos, pi)) = attractor {
            if !self.drag_pbd_to(pos, pi) {
                self.drag_to(pos, pi);
            }
            self.scratch.prev_drag_force.fill([0.0, 0.0]);
            self.iteration += 1;
            self.converged = false;
            return;
        } else if self.scratch.drag_component.take().is_some() {
            // PBD already leaves a valid constraint-satisfying geometry. Keep
            // the manual placement instead of waking FMMM/FR on release.
            self.scratch.drag_anchor = None;
            self.scratch.drag_region = None;
            self.scratch.drag_lra.fill(f32::INFINITY);
            self.scratch.prev_drag_force.fill([0.0, 0.0]);
            self.iteration += 1;
            self.converged = true;
            return;
        }

        let topo = Arc::clone(&self.topo);
        if topo.active_count == 0 || self.scratch.drag_component.is_some_and(|ci| topo.fixed[ci]) {
            self.iteration += 1;
            self.converged = attractor.is_none();
            return;
        }
        // The springs follow from the graph this layout was built for.
        let springs = (graph.nodes.len() == self.num_nodes()).then(|| {
            topo.springs.get_or_init(|| {
                Springs::build(graph, &self.node_pts_start, &self.node_pts_count, &topo)
            })
        });
        debug_assert!(springs.is_some(), "step() called with a different graph");
        let k = topo.physics_spacing;
        // Normal relaxation cools over time to settle the graph. During an
        // active grab, keep a larger non-decaying movement allowance so linked
        // segments can continue following even after a long or very large drag.
        let t0 = k * 0.25;
        let progress = (self.iteration as f32 / params.max_iter.max(1) as f32).clamp(0.0, 1.0);
        let temp = if attractor.is_some() {
            k * DRAG_MOVE_LIMIT_SCALE
        } else {
            t0 * (-5.0 * progress).exp().max(0.01)
        };

        let k2 = k * k;
        // cell_size = query_r so each query only checks 3×3 = 9 cells (was 15×15=225).
        let query_r = k * 3.0;
        let cell_size = query_r;
        #[cfg(test)]
        let profile_start = web_time::Instant::now();
        let Scratch {
            drag_component,
            disp,
            prev_drag_force,
            grid,
            ..
        } = &mut self.scratch;
        let drag_component = *drag_component;
        grid.rebuild(&self.positions, cell_size, &topo, drag_component);
        let grid = &*grid;

        #[cfg(test)]
        let grid_time = profile_start.elapsed();
        // ── Repulsion (parallel) ─────────────────────────────────────────────
        // Zero the reusable displacement buffer.
        disp.clear();
        disp.resize(total_pts, [0.0, 0.0]);
        if prev_drag_force.len() != total_pts {
            prev_drag_force.clear();
            prev_drag_force.resize(total_pts, [0.0, 0.0]);
        }

        let positions = &self.positions;
        let phys_to_node = &topo.phys_to_node;
        let phys_chain = &topo.phys_chain_idx;
        let comp_ids = &topo.comp_ids;
        let fixed = &topo.fixed;

        disp.par_iter_mut()
            .enumerate()
            .with_min_len(512)
            .for_each(|(pi, dpv)| {
                let ni = phys_to_node[pi] as usize;
                let ci = comp_ids[ni];
                if fixed[ci as usize] || drag_component.is_some_and(|d| d != ci as usize) {
                    return;
                }
                let ji = phys_chain[pi];
                let pv = positions[pi];
                grid.query_nearby(&pv, ci, |pj| {
                    if pj == pi {
                        return;
                    }
                    let nj = phys_to_node[pj] as usize;
                    if ci != comp_ids[nj] {
                        return;
                    }
                    if nj == ni {
                        // Skip pairs covered by adjacent/bending springs (chain dist < 3).
                        if phys_chain[pj].abs_diff(ji) < 3 {
                            return;
                        }
                    }
                    let dx = pv[0] - positions[pj][0];
                    let dy = pv[1] - positions[pj][1];
                    // FR repulsion: force = k²/dist in direction (dx,dy).
                    // Equivalent (no sqrt): fx = k²·dx/dist², fy = k²·dy/dist²
                    let dist2 = (dx * dx + dy * dy).max(1.0);
                    if dist2 > query_r * query_r {
                        return;
                    }
                    dpv[0] += k2 * dx / dist2;
                    dpv[1] += k2 * dy / dist2;
                });
            });

        #[cfg(test)]
        let repulsion_time = profile_start.elapsed();
        // ── Hookean springs (cache-friendly SoA, sequential) ─────────────────
        if let Some(springs) = springs {
            for i in 0..springs.a.len() {
                let pi = springs.a[i] as usize;
                let pj = springs.b[i] as usize;
                if drag_component.is_some_and(|ci| ci != topo.point_component(pi)) {
                    continue;
                }
                let desired = springs.desired[i];
                let stiff = springs.stiff[i];
                if attractor.is_some() && stiff == SPRING_LINEAR_BEND {
                    // The long cross-junction bend spring exists to restore the
                    // overview shape after editing. Applying it while the pointer
                    // is held makes neighbouring linear segments feel unnaturally
                    // rubber-banded to the grabbed contig.
                    continue;
                }
                let dx = positions[pj][0] - positions[pi][0];
                let dy = positions[pj][1] - positions[pi][1];
                let dist = (dx * dx + dy * dy).sqrt().max(0.001);
                let f = (dist - desired) * stiff;
                let fx = dx / dist * f;
                let fy = dy / dist * f;
                disp[pi][0] += fx;
                disp[pi][1] += fy;
                disp[pj][0] -= fx;
                disp[pj][1] -= fy;
            }
        }

        #[cfg(test)]
        let spring_time = profile_start.elapsed();
        // ── Pinned-node drag ─────────────────────────────────────────────────
        let grabbed_pi = if let Some((pos, pi)) = attractor {
            disp[pi] = [0.0, 0.0];
            Some((pos, pi))
        } else {
            None
        };

        // ── Clamp and apply ───────────────────────────────────────────────────
        let mut max_move = 0.0_f32;
        for pi in 0..total_pts {
            let ci = topo.point_component(pi);
            if topo.fixed[ci] || drag_component.is_some_and(|d| d != ci) {
                continue;
            }
            if attractor.is_some_and(|(_, grabbed)| pi == grabbed) {
                continue;
            }
            let raw_dx = disp[pi][0];
            let raw_dy = disp[pi][1];
            let (dx, dy) = if attractor.is_some() {
                let previous = prev_drag_force[pi];
                let filtered = [
                    previous[0] + (raw_dx - previous[0]) * DRAG_FORCE_SMOOTHING,
                    previous[1] + (raw_dy - previous[1]) * DRAG_FORCE_SMOOTHING,
                ];
                prev_drag_force[pi] = filtered;
                (
                    filtered[0] * DRAG_DAMPING_SCALE,
                    filtered[1] * DRAG_DAMPING_SCALE,
                )
            } else {
                prev_drag_force[pi] = [0.0, 0.0];
                (raw_dx, raw_dy)
            };
            let d = (dx * dx + dy * dy).sqrt().max(0.001);
            let clamped = d.min(temp);
            self.positions[pi][0] += dx / d * clamped;
            self.positions[pi][1] += dy / d * clamped;
            if clamped > max_move {
                max_move = clamped;
            }
        }
        if let Some((pos, pi)) = grabbed_pi {
            prev_drag_force[pi] = [0.0, 0.0];
            self.positions[pi] = pos;
        }

        #[cfg(test)]
        if self.iteration == 1 && std::env::var_os("GFA_PROFILE").is_some() {
            eprintln!(
                "grid {:?}, repulsion {:?}, springs {:?}, apply {:?}",
                grid_time,
                repulsion_time - grid_time,
                spring_time - repulsion_time,
                profile_start.elapsed() - spring_time
            );
        }
        self.iteration += 1;
        if attractor.is_some() {
            self.converged = false;
            return;
        }
        let min_iter = (params.max_iter / 4).max(50);
        self.converged = (self.iteration >= min_iter && max_move < k * 0.005)
            || self.iteration >= params.max_iter;
        if !self.user_positioned && (self.iteration.is_multiple_of(20) || self.converged) {
            self.pack_components();
        }
    }
}

// ── LayoutCache ──────────────────────────────────────────────────────────────

/// Geometry remembered per GFA segment across filter rebuilds.
///
/// Each cached segment belongs to a coordinate *frame*: the component it was
/// last laid out in. A rebuilt component can reuse cached points only when all
/// of its segments come from one frame with unchanged point counts, so pieces
/// of a split component keep their shape and a component that is restored
/// after loosening a filter again regains its original shape. Capturing keeps
/// a frame's original coordinates while its pieces were only translated by
/// packing, and starts a new frame once the user moved or re-solved them.
#[derive(Clone)]
pub struct LayoutCache {
    physics_spacing: f32,
    /// Per GFA segment: frame id, or `NO_INDEX` when never laid out.
    frame: Vec<u32>,
    /// Per GFA segment: first point in `points` and the point count.
    start: Vec<u32>,
    count: Vec<u8>,
    points: Vec<Pos2>,
    next_frame: u32,
}

impl LayoutCache {
    /// Remember the current layout of `view` (whose nodes index GFA segments
    /// `0..segment_count`), keeping older entries for segments not shown.
    pub fn capture(
        previous: Option<&LayoutCache>,
        segment_count: usize,
        view: &ViewGraph,
        layout: &Layout,
    ) -> Self {
        let previous = previous.filter(|cache| cache.frame.len() == segment_count);
        let consistent = layout.num_nodes() == view.nodes.len()
            && view.nodes.iter().all(|node| node.seg_idx < segment_count);
        let topo = &*layout.topo;
        let component_count = if consistent {
            topo.component_count()
        } else {
            0
        };

        // Decide per current component: keep the previous frame (pure
        // translation), take a new frame, or drop it (non-finite geometry).
        let mut next_frame = previous.map_or(0, |cache| cache.next_frame);
        let mut component_frame = vec![NO_INDEX; component_count];
        let mut keep_previous = vec![false; component_count];
        for ci in 0..component_count {
            let nodes = topo.component_nodes(ci);
            let finite = nodes.iter().all(|&v| {
                layout
                    .pts(v as usize)
                    .iter()
                    .flatten()
                    .all(|value| value.is_finite())
            });
            if !finite {
                continue;
            }
            if previous.is_some_and(|cache| cache.is_translation(view, layout, nodes)) {
                keep_previous[ci] = true;
                continue;
            }
            component_frame[ci] = next_frame;
            next_frame = next_frame.wrapping_add(1);
            if next_frame == NO_INDEX {
                next_frame = 0;
            }
        }

        let mut node_of_segment = Vec::new();
        if consistent {
            node_of_segment = vec![usize::MAX; segment_count];
            for (node, info) in view.nodes.iter().enumerate() {
                node_of_segment[info.seg_idx] = node;
            }
        }
        let mut cache = Self {
            physics_spacing: if component_count > 0 {
                topo.physics_spacing
            } else {
                previous.map_or(BANDAGE_NODE_SEGMENT_LENGTH, |cache| cache.physics_spacing)
            },
            frame: vec![NO_INDEX; segment_count],
            start: vec![0; segment_count],
            count: vec![0; segment_count],
            points: Vec::new(),
            next_frame,
        };
        let expected_points = layout.positions.len() + previous.map_or(0, |prev| prev.points.len());
        cache.points.reserve(expected_points.min(NO_INDEX as usize));
        for segment in 0..segment_count {
            let current = node_of_segment
                .get(segment)
                .copied()
                .filter(|&node| node != usize::MAX);
            match current {
                Some(node) => {
                    let ci = topo.node_component(node);
                    if keep_previous[ci] {
                        cache.push_from(previous.expect("kept frame"), segment);
                    } else if component_frame[ci] != NO_INDEX {
                        cache.push(segment, component_frame[ci], layout.pts(node));
                    }
                }
                None => {
                    if let Some(previous) = previous
                        && previous.frame[segment] != NO_INDEX
                    {
                        cache.push_from(previous, segment);
                    }
                }
            }
        }
        cache.points.shrink_to_fit();
        cache
    }

    fn push(&mut self, segment: usize, frame: u32, points: &[Pos2]) {
        if self.points.len() + points.len() >= NO_INDEX as usize || points.len() > u8::MAX as usize
        {
            return;
        }
        self.frame[segment] = frame;
        self.start[segment] = self.points.len() as u32;
        self.count[segment] = points.len() as u8;
        self.points.extend_from_slice(points);
    }

    fn push_from(&mut self, previous: &LayoutCache, segment: usize) {
        self.push(
            segment,
            previous.frame[segment],
            previous.segment_points(segment),
        );
    }

    fn segment_points(&self, segment: usize) -> &[Pos2] {
        let start = self.start[segment] as usize;
        &self.points[start..start + self.count[segment] as usize]
    }

    /// Whether the current geometry of a component equals cached geometry of
    /// one frame up to a translation (as packing produces).
    fn is_translation(&self, view: &ViewGraph, layout: &Layout, nodes: &[u32]) -> bool {
        let first = nodes[0] as usize;
        let first_segment = view.nodes[first].seg_idx;
        let frame = self.frame[first_segment];
        if frame == NO_INDEX || self.count[first_segment] as usize != layout.node_pts_count[first] {
            return false;
        }
        let old = self.segment_points(first_segment)[0];
        let now = layout.start(first);
        let delta = [now[0] - old[0], now[1] - old[1]];
        nodes.iter().all(|&v| {
            let v = v as usize;
            let segment = view.nodes[v].seg_idx;
            self.frame[segment] == frame
                && self.count[segment] as usize == layout.node_pts_count[v]
                && layout
                    .pts(v)
                    .iter()
                    .zip(self.segment_points(segment))
                    .all(|(now, old)| {
                        (0..2).all(|d| {
                            let expected = old[d] + delta[d];
                            let tolerance =
                                8.0 * f32::EPSILON * (now[d].abs() + old[d].abs() + delta[d].abs())
                                    + 1.0e-6;
                            (now[d] - expected).abs() <= tolerance
                        })
                    })
        })
    }

    /// Components (rows of `components`) whose geometry can be copied.
    fn reusable_components(
        &self,
        graph: &ViewGraph,
        components: &Csr,
        counts: &[usize],
    ) -> Vec<bool> {
        (0..components.offsets.len() - 1)
            .map(|ci| {
                let mut frame = NO_INDEX;
                components.row(ci).iter().all(|&v| {
                    let v = v as usize;
                    let segment = graph.nodes[v].seg_idx;
                    if segment >= self.frame.len() || self.frame[segment] == NO_INDEX {
                        return false;
                    }
                    if frame == NO_INDEX {
                        frame = self.frame[segment];
                    }
                    self.frame[segment] == frame && self.count[segment] as usize == counts[v]
                })
            })
            .collect()
    }

    fn copy_points(&self, segment: usize, target: &mut [Pos2]) {
        target.copy_from_slice(self.segment_points(segment));
    }

    #[cfg(test)]
    pub fn heap_bytes(&self) -> usize {
        self.frame.capacity() * 4
            + self.start.capacity() * 4
            + self.count.capacity()
            + self.points.capacity() * 8
    }
}

// ── LayoutParams ─────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct LayoutParams {
    pub max_iter: usize,
}

impl Default for LayoutParams {
    fn default() -> Self {
        Self { max_iter: 600 }
    }
}

// ── GridIndex ────────────────────────────────────────────────────────────────
// Hashed cells: expected linear build and constant-time cell lookup.
// Dense cells still require pairwise near-field interactions.

#[derive(Clone, Default)]
struct GridIndex {
    heads: ahash::AHashMap<(u32, i32, i32), u32>,
    // Flat linked buckets avoid a heap allocation for every occupied cell.
    entries: Vec<(u32, u32)>,
    cell_size: f32,
}

impl GridIndex {
    fn rebuild(
        &mut self,
        positions: &[Pos2],
        cell_size: f32,
        topo: &Topology,
        component_filter: Option<usize>,
    ) {
        self.heads.clear();
        self.entries.clear();
        self.cell_size = cell_size;
        for (pi, p) in positions.iter().enumerate() {
            let ci = topo.point_component(pi);
            if topo.fixed[ci] || component_filter.is_some_and(|filter| filter != ci) {
                continue;
            }
            let key = (
                ci as u32,
                (p[0] / cell_size).floor() as i32,
                (p[1] / cell_size).floor() as i32,
            );
            let prev = self
                .heads
                .insert(key, self.entries.len() as u32)
                .unwrap_or(NO_INDEX);
            self.entries.push((pi as u32, prev));
        }
    }
    fn query_nearby(&self, p: &Pos2, component: u32, mut f: impl FnMut(usize)) {
        let cx = (p[0] / self.cell_size).floor() as i32;
        let cy = (p[1] / self.cell_size).floor() as i32;
        for dx in -1..=1 {
            for dy in -1..=1 {
                let mut current = self
                    .heads
                    .get(&(component, cx + dx, cy + dy))
                    .copied()
                    .unwrap_or(NO_INDEX);
                while current != NO_INDEX {
                    let (pi, next) = self.entries[current as usize];
                    f(pi as usize);
                    current = next;
                }
            }
        }
    }
}

// ── LayoutRunner ─────────────────────────────────────────────────────────────

/// The only state the worker hands back to the UI: positions and progress.
/// The topology is already shared, so no other copy of the layout exists.
#[cfg(not(target_arch = "wasm32"))]
struct Published {
    positions: Vec<Pos2>,
    revision: usize,
    iteration: usize,
    converged: bool,
}

#[cfg(not(target_arch = "wasm32"))]
struct RunnerShared {
    published: Mutex<Published>,
    running: AtomicBool,
}

#[cfg(not(target_arch = "wasm32"))]
impl RunnerShared {
    fn publish(&self, local: &Layout) {
        if let Ok(mut shared) = self.published.lock() {
            shared.positions.clone_from(&local.positions);
            shared.revision = local.revision;
            shared.iteration = local.iteration;
            shared.converged = local.converged;
        }
    }

    fn run(
        &self,
        graph: &ViewGraph,
        params: &LayoutParams,
        local: &mut Layout,
        publish_interval: std::time::Duration,
    ) {
        let mut published = web_time::Instant::now();
        while !local.converged && self.running.load(AtomicOrdering::Relaxed) {
            local.step(graph, params, None);
            if local.converged || published.elapsed() >= publish_interval {
                self.publish(local);
                published = web_time::Instant::now();
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct LayoutRunner {
    shared: Arc<RunnerShared>,
}

#[cfg(not(target_arch = "wasm32"))]
impl LayoutRunner {
    /// Run `local` on a worker thread. `local` should be a clone of the UI
    /// snapshot: both share the topology, so only positions are duplicated.
    pub fn from_layout(
        graph: Arc<ViewGraph>,
        params: LayoutParams,
        mut local: Layout,
        publish_interval: std::time::Duration,
    ) -> Self {
        // Nothing is published until the worker steps; the UI snapshot already
        // holds the starting positions.
        let shared = Arc::new(RunnerShared {
            published: Mutex::new(Published {
                positions: Vec::new(),
                revision: local.revision,
                iteration: local.iteration,
                converged: local.converged,
            }),
            running: AtomicBool::new(true),
        });
        let worker = Arc::clone(&shared);
        std::thread::spawn(move || {
            worker.run(&graph, &params, &mut local, publish_interval);
            worker.running.store(false, AtomicOrdering::Relaxed);
        });
        Self { shared }
    }

    /// True when the worker has published positions the target lacks.
    pub fn snapshot_changed(&self, target: &Layout) -> bool {
        self.shared.published.try_lock().is_ok_and(|shared| {
            target.revision != shared.revision && shared.positions.len() == target.positions.len()
        })
    }

    pub fn update_snapshot(&self, target: &mut Layout) -> bool {
        if let Ok(shared) = self.shared.published.try_lock() {
            if target.revision == shared.revision
                || shared.positions.len() != target.positions.len()
            {
                return false;
            }
            target.positions.clone_from(&shared.positions);
            target.revision = shared.revision;
            target.iteration = shared.iteration;
            target.converged = shared.converged;
            return true;
        }
        false
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Drop for LayoutRunner {
    fn drop(&mut self) {
        self.shared.running.store(false, AtomicOrdering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeInfo, NodeInfo};

    #[test]
    fn compact_solver_reconstructs_short_segments_at_their_original_length() {
        use Strand::Forward as F;
        let graph = graph(
            &[1200.0, 60.0, 60.0, 60.0, 60.0, 60.0, 60.0, 60.0],
            &[
                (0, F, 1, F),
                (1, F, 2, F),
                (1, F, 3, F),
                (2, F, 4, F),
                (2, F, 5, F),
                (5, F, 6, F),
                (5, F, 7, F),
            ],
        );
        let mut layout = Layout::new_with_graph(&graph);
        let cancel = AtomicBool::new(false);
        let ordinary = layout
            .solver_samples(&graph, &cancel, &[], None)
            .unwrap()
            .unwrap();
        let compact = layout
            .solver_samples(&graph, &cancel, &[], Some(1))
            .unwrap()
            .unwrap();
        assert_eq!(
            ordinary.sample_count - compact.sample_count,
            7 * (layout.node_pts_count[1] - 1)
        );
        let [first, last] = compact.endpoints[0];
        assert!(first < last);
        let [middle, same] = compact.endpoints[1];
        assert_eq!(middle, same);
        let link = compact
            .edges
            .iter()
            .find(|edge| edge.a == last && edge.b == middle)
            .unwrap();
        assert_eq!(
            link.desired,
            layout.topo.physics_spacing * GRAPH_EDGE_RATIO + 30.0
        );

        let mut output = vec![[0.0, 0.0]; compact.sample_count];
        for i in first..=last {
            output[i as usize][0] = -1250.0 + 1200.0 * (i - first) as f32 / (last - first) as f32;
        }
        for (i, &[node, _]) in compact.endpoints[2..].iter().enumerate() {
            output[node as usize] = [100.0 + 60.0 * i as f32, 0.0];
        }
        layout
            .apply_samples(&graph, &compact.endpoints, &output, &cancel)
            .unwrap();
        assert_eq!(layout.start(1), [-30.0, 0.0]);
        assert_eq!(layout.end(1), [30.0, 0.0]);
        assert_eq!(layout.start(0), [-1250.0, 0.0]);
        assert_eq!(layout.end(0), [-50.0, 0.0]);
    }

    fn graph(lengths: &[f32], links: &[(usize, Strand, usize, Strand)]) -> ViewGraph {
        ViewGraph {
            nodes: lengths
                .iter()
                .enumerate()
                .map(|(i, &len)| NodeInfo {
                    seg_idx: i,
                    name: Arc::from(i.to_string()),
                    length: (len * 10.0) as usize,
                    depth: None,
                    read_count: None,
                    visual_len: len,
                })
                .collect(),
            edges: links
                .iter()
                .map(|&(from, from_strand, to, to_strand)| EdgeInfo {
                    from,
                    from_strand,
                    to,
                    to_strand,
                    kind: EdgeKind::Link,
                })
                .collect(),
            seg_to_node: (0..lengths.len()).map(|i| (i, i)).collect(),
            components: Vec::new(),
        }
    }

    /// Component node lists (as the former `Layout::components`).
    fn components(layout: &Layout) -> Vec<Vec<usize>> {
        (0..layout.topo.component_count())
            .map(|ci| {
                layout
                    .topo
                    .component_nodes(ci)
                    .iter()
                    .map(|&v| v as usize)
                    .collect()
            })
            .collect()
    }

    fn particles(layout: &Layout, ci: usize) -> Vec<usize> {
        let mut out = Vec::new();
        Layout::for_component_points(
            &layout.topo,
            &layout.node_pts_start,
            &layout.node_pts_count,
            ci,
            |pi| out.push(pi),
        );
        out
    }

    fn assert_separated(layout: &Layout) {
        let bounds: Vec<_> = components(layout)
            .iter()
            .map(|comp| {
                let mut lo = [f32::INFINITY; 2];
                let mut hi = [f32::NEG_INFINITY; 2];
                for &v in comp {
                    for p in layout.pts(v) {
                        for d in 0..2 {
                            lo[d] = lo[d].min(p[d]);
                            hi[d] = hi[d].max(p[d]);
                        }
                    }
                }
                (lo, hi)
            })
            .collect();
        for i in 0..bounds.len() {
            for j in 0..i {
                let (a, b) = bounds[i];
                let (c, d) = bounds[j];
                assert!(b[0] < c[0] || d[0] < a[0] || b[1] < c[1] || d[1] < a[1]);
            }
        }
    }

    fn assert_lra_limits(layout: &Layout, ci: usize, anchor: Pos2) {
        for pi in particles(layout, ci) {
            let limit = layout.scratch.drag_lra[pi];
            if !limit.is_finite() {
                continue;
            }
            let dx = layout.positions[pi][0] - anchor[0];
            let dy = layout.positions[pi][1] - anchor[1];
            assert!(
                dx.hypot(dy) <= limit * 1.001 + 0.01,
                "LRA limit exceeded for particle {pi}"
            );
        }
    }

    fn assert_drag_segment_lengths(layout: &Layout, ci: usize) {
        for index in layout.topo.distance_range(ci) {
            let [a, b] = layout.topo.pbd_distances[index];
            if b != a + 1
                || layout.topo.phys_to_node[a as usize] != layout.topo.phys_to_node[b as usize]
            {
                continue;
            }
            let rest = layout.rest.distances[index];
            let a = layout.positions[a as usize];
            let b = layout.positions[b as usize];
            let length = (b[0] - a[0]).hypot(b[1] - a[1]);
            assert!(
                (length - rest).abs() <= 0.02 + rest * 0.001,
                "intra-segment length changed from {rest} to {length}"
            );
        }
    }

    fn reference_pack_profiles(shapes: &[PackFootprint]) -> Vec<(i32, i32)> {
        let area: f32 = shapes.iter().map(|s| (s.width * s.height) as f32).sum();
        let width = (area * PACK_TARGET_ASPECT).sqrt().ceil() as i32;
        let width = width.max(shapes.iter().map(|s| s.width).max().unwrap());
        let mut skyline = vec![0; width as usize];
        let mut reference = Vec::new();
        let mut packed_height = 0;
        for shape in shapes {
            let (height, y, x) = (0..=width - shape.width)
                .map(|x| {
                    let y = (0..shape.width as usize)
                        .filter(|&c| shape.bottom[c] <= shape.top[c])
                        .map(|c| skyline[x as usize + c] - shape.bottom[c])
                        .max()
                        .unwrap_or(0)
                        .max(0);
                    let height = (0..shape.width as usize)
                        .filter(|&c| shape.bottom[c] <= shape.top[c])
                        .map(|c| y + shape.top[c] + 1)
                        .max()
                        .unwrap_or(0)
                        .max(packed_height);
                    (height, y, x)
                })
                .min()
                .unwrap();
            reference.push((x, y));
            for c in 0..shape.width as usize {
                if shape.bottom[c] <= shape.top[c] {
                    skyline[x as usize + c] = skyline[x as usize + c].max(y + shape.top[c] + 1);
                }
            }
            packed_height = height;
        }
        reference
    }

    /// Induced subgraph keeping `keep` (indices into `full`), with segment
    /// indices preserved as ViewGraph::from_gfa would.
    fn subset(full: &ViewGraph, keep: &[usize]) -> ViewGraph {
        let nodes: Vec<NodeInfo> = keep.iter().map(|&i| full.nodes[i].clone()).collect();
        let seg_to_node: crate::graph::SegmentNodeMap = nodes
            .iter()
            .enumerate()
            .map(|(ni, node)| (node.seg_idx, ni))
            .collect();
        let edges = full
            .edges
            .iter()
            .filter_map(|e| {
                Some(EdgeInfo {
                    from: *seg_to_node.get(&full.nodes[e.from].seg_idx)?,
                    to: *seg_to_node.get(&full.nodes[e.to].seg_idx)?,
                    ..*e
                })
            })
            .collect();
        ViewGraph {
            nodes,
            edges,
            seg_to_node,
            components: Vec::new(),
        }
    }

    /// Points of `segment` in `layout` relative to the first point of `origin`.
    fn relative(view: &ViewGraph, layout: &Layout, origin: usize, segment: usize) -> Vec<Pos2> {
        let base = layout.start(view.seg_to_node[&origin]);
        layout
            .pts(view.seg_to_node[&segment])
            .iter()
            .map(|p| [p[0] - base[0], p[1] - base[1]])
            .collect()
    }

    fn assert_same_shape(a: (&ViewGraph, &Layout), b: (&ViewGraph, &Layout), segments: &[usize]) {
        for &segment in segments {
            let left = relative(a.0, a.1, segments[0], segment);
            let right = relative(b.0, b.1, segments[0], segment);
            for (p, q) in left.iter().zip(&right) {
                assert!(
                    (p[0] - q[0]).abs() < 0.01 && (p[1] - q[1]).abs() < 0.01,
                    "segment {segment} changed shape: {p:?} vs {q:?}"
                );
            }
        }
    }

    /// Linear 0-1-2-3, branched 4..=7, ring 8..=10, singletons 11 and 12.
    fn mixed_graph() -> ViewGraph {
        use Strand::Forward as F;
        graph(
            &[
                900.0, 700.0, 800.0, 600.0, 500.0, 500.0, 500.0, 500.0, 400.0, 400.0, 400.0,
                3000.0, 120.0,
            ],
            &[
                (0, F, 1, F),
                (1, F, 2, F),
                (2, F, 3, F),
                (4, F, 5, F),
                (4, F, 6, F),
                (4, F, 7, F),
                (8, F, 9, F),
                (9, F, 10, F),
                (10, F, 8, F),
            ],
        )
    }

    #[test]
    fn filter_rebuild_reuses_geometry_deterministically() {
        let cancel = AtomicBool::new(false);
        let full = mixed_graph();
        let first = Layout::new_with_graph(&full);
        let cache = LayoutCache::capture(None, full.nodes.len(), &full, &first);

        // Drop the branched component and one singleton.
        let filtered = subset(&full, &[0, 1, 2, 3, 8, 9, 10, 11]);
        let (a, report) =
            Layout::try_new_reusing(&filtered, LayoutBackend::Rust, &cancel, &cache).unwrap();
        let (b, _) =
            Layout::try_new_reusing(&filtered, LayoutBackend::Rust, &cancel, &cache).unwrap();
        assert_eq!(a.positions, b.positions, "rebuild must be deterministic");
        assert_eq!(report.reused_components, report.components);
        assert!(report.node_reused.iter().all(|&reused| reused));
        assert_same_shape((&full, &first), (&filtered, &a), &[0, 1, 2, 3]);
        assert_same_shape((&full, &first), (&filtered, &a), &[8, 9, 10]);
        assert_separated(&a);

        // Loosening the filter again restores every component, including the
        // ones that were hidden, from the cache.
        let cache = LayoutCache::capture(Some(&cache), full.nodes.len(), &filtered, &a);
        let (again, report) =
            Layout::try_new_reusing(&full, LayoutBackend::Rust, &cancel, &cache).unwrap();
        assert_eq!(report.reused_components, report.components);
        assert_same_shape((&full, &first), (&full, &again), &[4, 5, 6, 7]);
        assert_same_shape((&full, &first), (&full, &again), &[0, 1, 2, 3]);
        assert_separated(&again);
    }

    #[test]
    fn split_pieces_keep_their_frame_and_merge_back() {
        let cancel = AtomicBool::new(false);
        let full = mixed_graph();
        let first = Layout::new_with_graph(&full);
        let cache = LayoutCache::capture(None, full.nodes.len(), &full, &first);

        // Removing segment 1 splits the chain into {0} and {2, 3}.
        let split = subset(&full, &[0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let (pieces, report) =
            Layout::try_new_reusing(&split, LayoutBackend::Rust, &cancel, &cache).unwrap();
        assert_eq!(report.reused_components, report.components);
        assert_same_shape((&full, &first), (&split, &pieces), &[2, 3]);

        let cache = LayoutCache::capture(Some(&cache), full.nodes.len(), &split, &pieces);
        let (merged, report) =
            Layout::try_new_reusing(&full, LayoutBackend::Rust, &cancel, &cache).unwrap();
        assert_eq!(report.reused_components, report.components);
        assert_same_shape((&full, &first), (&full, &merged), &[0, 1, 2, 3]);
    }

    #[test]
    fn edited_and_unseen_components_are_handled() {
        let cancel = AtomicBool::new(false);
        let full = mixed_graph();
        // Start from a filtered view: the branched component was never laid out.
        let filtered = subset(&full, &[0, 1, 2, 3, 8, 9, 10, 11, 12]);
        let mut first = Layout::new_with_graph(&filtered);
        let grabbed = first.node_pts_start[filtered.seg_to_node[&1]];
        let target = [
            first.positions[grabbed][0] + 300.0,
            first.positions[grabbed][1] - 90.0,
        ];
        first.drag_preview_to(target, grabbed);
        let cache = LayoutCache::capture(None, full.nodes.len(), &filtered, &first);

        let (rebuilt, report) =
            Layout::try_new_reusing(&full, LayoutBackend::Rust, &cancel, &cache).unwrap();
        assert_eq!(report.reused_components + 1, report.components);
        assert!(!report.node_reused[full.seg_to_node[&4]]);
        // The user's drag survives the rebuild.
        assert_same_shape((&filtered, &first), (&full, &rebuilt), &[0, 1, 2, 3]);
        assert_separated(&rebuilt);

        // Nothing reusable: identical to a fresh layout.
        let empty = LayoutCache::capture(
            None,
            full.nodes.len(),
            &subset(&full, &[]),
            &Layout::empty(),
        );
        let (fresh, report) =
            Layout::try_new_reusing(&full, LayoutBackend::Rust, &cancel, &empty).unwrap();
        assert!(!report.reused_any());
        assert_eq!(fresh.positions, Layout::new_with_graph(&full).positions);
    }

    #[test]
    fn fallback_runner_publishes_final_layout_and_stops() {
        use Strand::Forward as F;
        use std::time::Duration;
        let graph = Arc::new(graph(
            &[1200.0, 1200.0, 1200.0],
            &[(0, F, 1, F), (1, F, 2, F)],
        ));
        let mut snapshot = Layout::new_with_graph(&graph);
        assert!(snapshot.converged);
        snapshot.converged = false;
        let local = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.topo, &local.topo));
        assert!(Arc::ptr_eq(&snapshot.node_pts_start, &local.node_pts_start));
        assert!(snapshot.scratch.disp.is_empty() && snapshot.scratch.drag_lra.is_empty());

        let runner = LayoutRunner::from_layout(
            graph,
            LayoutParams::default(),
            local,
            Duration::from_secs(60),
        );
        let start = web_time::Instant::now();
        while runner.shared.running.load(AtomicOrdering::Relaxed) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "runner timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(runner.snapshot_changed(&snapshot));
        assert!(runner.update_snapshot(&mut snapshot));
        assert!(snapshot.converged);
    }

    #[test]
    fn skyline_matches_exhaustive_placements_without_overlap() {
        // Mixed widths, sloped envelopes and empty columns exercise shapes
        // for which rectangular bounding boxes are deliberately too strict.
        let shapes: Vec<_> = (0..180)
            .map(|i| {
                let width = 1 + i % 23;
                let mut bottom = Vec::new();
                let mut top = Vec::new();
                for x in 0..width {
                    let lo = (i * 7 + x * 3) % 11;
                    bottom.push(lo);
                    top.push(if x > 0 && (i + x) % 5 == 0 {
                        lo - 1
                    } else {
                        lo + (i % 9)
                    });
                }
                finish_pack_profile(bottom, top)
            })
            .collect();
        let reference = reference_pack_profiles(&shapes);
        let placements = pack_profiles(&shapes, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            placements, reference,
            "packing order and tie-breaks changed"
        );
        let mut occupied = std::collections::HashSet::new();
        for (shape, &(x, y)) in shapes.iter().zip(&placements) {
            for c in 0..shape.width as usize {
                for row in shape.bottom[c]..=shape.top[c] {
                    assert!(
                        occupied.insert((x + c as i32, y + row)),
                        "component envelopes overlap"
                    );
                }
            }
        }
        assert_eq!(placements[0], (0, 0));
        assert!(pack_profiles(&shapes, &AtomicBool::new(true)).is_err());
    }

    #[test]
    #[ignore = "performance comparison; run with benchmarks/benchmark_packing.py"]
    fn packing_benchmark() {
        use web_time::Instant;
        let repeats = std::env::var("GRAPHITE_PACKING_REPEATS")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 10);
        for count in [1_000usize, 10_000, 50_000] {
            let shapes: Vec<_> = (0..count)
                .map(|i| {
                    let width = 7 + i % 19;
                    finish_pack_profile(
                        (0..width).map(|x| ((x + i) % 4) as i32).collect(),
                        (0..width).map(|x| (6 + (x + i) % 5) as i32).collect(),
                    )
                })
                .collect();
            let mut before = Vec::new();
            let mut after = Vec::new();
            for _ in 0..repeats {
                let start = Instant::now();
                let reference = std::hint::black_box(reference_pack_profiles(&shapes));
                before.push(start.elapsed().as_secs_f64() * 1000.0);
                let start = Instant::now();
                let optimized =
                    std::hint::black_box(pack_profiles(&shapes, &AtomicBool::new(false)).unwrap());
                after.push(start.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(reference, optimized);
            }
            before.sort_by(f64::total_cmp);
            after.sort_by(f64::total_cmp);
            println!(
                "PACKING components={count} repeats={repeats} reference_ms={:.3} optimized_ms={:.3} speedup={:.2} identical=true",
                before[repeats / 2],
                after[repeats / 2],
                before[repeats / 2] / after[repeats / 2]
            );
        }
    }

    #[test]
    fn cancelled_initialization_and_validated_restore() {
        use Strand::Forward as F;
        let graph = graph(&[100.0, 200.0, 300.0], &[(0, F, 1, F)]);
        let cancelled = AtomicBool::new(true);
        assert!(
            Layout::try_new_with_graph_backend(&graph, LayoutBackend::Rust, &cancelled).is_err()
        );
        let mut layout = Layout::new_with_graph(&graph);
        let before = layout.positions.clone();
        assert!(
            layout
                .restore_positions(&before[..before.len() - 1])
                .is_err()
        );
        let mut invalid = before.clone();
        invalid[0][0] = f32::NAN;
        assert!(layout.restore_positions(&invalid).is_err());
        assert_eq!(
            layout.positions, before,
            "invalid restore mutated the layout"
        );

        let saved: Vec<_> = before
            .iter()
            .map(|p| [p[0] - 900.0, p[1] + 230.0])
            .collect();
        let mut restored =
            Layout::try_from_positions(&graph, &saved, &AtomicBool::new(false)).unwrap();
        assert_eq!(restored.positions, saved);
        assert!(restored.converged && restored.user_positioned);
        restored.step(&graph, &LayoutParams::default(), None);
        assert_eq!(
            restored.positions, saved,
            "saved positions were repacked or relaxed"
        );
        let grabbed = restored.node_pts_start[0];
        assert!(restored.drag_pbd_to([saved[grabbed][0] + 20.0, saved[grabbed][1]], grabbed));
        assert!(restored.positions.iter().flatten().all(|p| p.is_finite()));
    }

    #[test]
    fn packing_preserves_view_graph_component_order() {
        use Strand::Forward as F;
        let graph = graph(&[100.0, 100.0, 100.0], &[(1, F, 2, F)]);
        let layout = Layout::new_with_graph(&graph);

        let components = components(&layout);
        assert_eq!(components[0], vec![0]);
        assert_eq!(components[1].len(), 2);
        assert!(components[1].contains(&1));
        assert!(components[1].contains(&2));
    }

    #[test]
    fn oriented_rings_and_long_singletons_remain_separate() {
        use Strand::{Forward as F, Reverse as R};
        let graph = graph(
            &[800.0, 1200.0, 2000.0, 3000.0, 100000.0, 50000.0],
            &[(0, F, 1, R), (1, R, 2, F), (2, F, 0, F), (3, F, 3, F)],
        );
        let mut layout = Layout::new_with_graph(&graph);
        assert_eq!(layout.topo.circular.iter().filter(|&&v| v).count(), 2);
        assert_separated(&layout);
        let expected_link = bandage_equivalent_spacing(&graph) * GRAPH_EDGE_RATIO;
        for e in &graph.edges {
            let a = layout.strand_endpoint(e.from, e.from_strand);
            let b = match e.to_strand {
                F => layout.start(e.to),
                R => layout.end(e.to),
            };
            let distance = (a[0] - b[0]).hypot(a[1] - b[1]);
            assert!(
                distance <= expected_link * 1.05 + 0.01,
                "ring link gap {distance} exceeds expected layout gap {expected_link}"
            );
        }
        let before = layout.pts(3).to_vec();
        for _ in 0..60 {
            layout.step(&graph, &LayoutParams { max_iter: 60 }, None);
        }
        for (a, b) in before.windows(2).zip(layout.pts(3).windows(2)) {
            assert!(
                ((a[0][0] - a[1][0]).hypot(a[0][1] - a[1][1])
                    - (b[0][0] - b[1][0]).hypot(b[0][1] - b[1][1]))
                .abs()
                    < 0.02
            );
        }
        assert_separated(&layout);
        assert!(layout.positions.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn two_node_cycle_and_duplicate_reverse_links() {
        use Strand::{Forward as F, Reverse as R};
        let graph = graph(&[600.0, 600.0], &[(0, F, 1, F), (1, F, 0, F), (1, R, 0, R)]);
        let layout = Layout::new_with_graph(&graph);
        assert!(layout.topo.circular[0]);
    }

    #[test]
    fn dragging_pins_target_and_flexes_contig() {
        let graph = graph(&[4000.0], &[]);
        let mut layout = Layout::new_with_graph(&graph);
        let before = layout.pts(0).to_vec();
        let start = layout.node_pts_start[0];
        let pi = start + layout.node_pts_count[0] / 2;
        let target = [
            layout.positions[pi][0] + 500.0,
            layout.positions[pi][1] + 250.0,
        ];
        layout.step(&graph, &LayoutParams::default(), Some((target, pi)));

        assert_eq!(layout.positions[pi], target);

        let grabbed_move = (layout.positions[pi][0] - before[pi - start][0])
            .hypot(layout.positions[pi][1] - before[pi - start][1]);
        let end_move = (layout.positions[start][0] - before[0][0])
            .hypot(layout.positions[start][1] - before[0][1]);

        assert!(
            end_move > 0.0,
            "the rest of the contig should follow the grab"
        );
        assert!(
            end_move < grabbed_move,
            "drag falloff should let the grabbed contig bend instead of translating rigidly"
        );
    }

    #[test]
    fn grab_uses_nearest_physics_point_not_contig_start() {
        let graph = graph(&[4000.0], &[]);
        let layout = Layout::new_with_graph(&graph);
        let start = layout.node_pts_start[0];
        let count = layout.node_pts_count[0];
        assert!(count >= 3);

        let middle = start + count / 2;
        let target = layout.positions[middle];
        assert_eq!(layout.nearest_physics_point(0, target), Some(middle));
    }

    #[test]
    fn pbd_linear_drag_respects_lra_and_local_lengths() {
        use Strand::Forward as F;
        let graph = graph(&[1200.0, 1200.0, 1200.0], &[(0, F, 1, F), (1, F, 2, F)]);
        let mut layout = Layout::new_with_graph(&graph);
        let ci = layout.topo.comp_ids[1] as usize;
        assert!(layout.topo.linear[ci]);

        let grabbed = layout.node_pts_start[1] + layout.node_pts_count[1] / 2;
        let target = [
            layout.positions[grabbed][0] + 600.0,
            layout.positions[grabbed][1] + 220.0,
        ];
        assert!(layout.drag_pbd_to(target, grabbed));
        assert_eq!(layout.positions[grabbed], target);

        assert_lra_limits(&layout, ci, target);
        assert_drag_segment_lengths(&layout, ci);
    }

    #[test]
    fn pbd_branched_drag_moves_followers_without_exploding() {
        use Strand::Forward as F;
        let graph = graph(
            &[1200.0, 1200.0, 1200.0, 1200.0],
            &[(0, F, 1, F), (0, F, 2, F), (0, F, 3, F)],
        );
        let mut layout = Layout::new_with_graph(&graph);
        let ci = layout.topo.comp_ids[0] as usize;
        assert!(!layout.topo.linear[ci]);

        let follower_before = layout.center(3);
        let grabbed = layout.node_pts_start[0] + layout.node_pts_count[0] / 2;
        let target = [
            layout.positions[grabbed][0] + 500.0,
            layout.positions[grabbed][1] + 200.0,
        ];
        assert!(layout.drag_pbd_to(target, grabbed));
        assert_eq!(layout.positions[grabbed], target);
        assert!(
            layout
                .positions
                .iter()
                .flatten()
                .all(|value| value.is_finite())
        );

        let follower_after = layout.center(3);
        assert!(
            (follower_after[0] - follower_before[0]).hypot(follower_after[1] - follower_before[1])
                > 0.1,
            "a connected branch should follow the grab"
        );

        assert_lra_limits(&layout, ci, target);
        assert_drag_segment_lengths(&layout, ci);
    }

    #[test]
    fn large_component_drag_moves_only_a_local_region() {
        use Strand::Forward as F;
        let n = 12_000;
        let lengths = vec![1200.0; n];
        let edges: Vec<_> = (0..n - 1).map(|i| (i, F, i + 1, F)).collect();
        let graph = graph(&lengths, &edges);
        let mut layout = Layout::new_with_graph(&graph);
        assert!(layout.positions.len() > DRAG_REGION_POINTS);
        let ci = layout.topo.comp_ids[n / 2] as usize;

        let before = layout.positions.clone();
        let grabbed = layout.node_pts_start[n / 2] + layout.node_pts_count[n / 2] / 2;
        let target = [before[grabbed][0] + 400.0, before[grabbed][1] + 150.0];
        assert!(layout.drag_pbd_to(target, grabbed));
        assert_eq!(layout.positions[grabbed], target);

        let moved: Vec<usize> = (0..before.len())
            .filter(|&pi| layout.positions[pi] != before[pi])
            .collect();
        assert!(moved.len() > 100, "the drag should pull its neighbourhood");
        assert!(moved.len() <= DRAG_REGION_POINTS);
        let nodes = layout.drag_nodes(grabbed).unwrap();
        assert!(nodes.len() < n);
        for &pi in &moved {
            let node = layout.topo.phys_to_node[pi] as usize;
            assert!(
                nodes.binary_search(&node).is_ok(),
                "moved point {pi} outside the reported nodes"
            );
        }
        assert_lra_limits(&layout, ci, target);
    }

    #[test]
    fn far_drag_stretches_links_instead_of_short_segments() {
        use Strand::Forward as F;
        let n = 9_000;
        let lengths: Vec<_> = (0..n)
            .map(|node| if node % 8 == 0 { 180.0 } else { 12.0 })
            .collect();
        let edges: Vec<_> = (0..n - 1).map(|i| (i, F, i + 1, F)).collect();
        let graph = graph(&lengths, &edges);
        let mut layout = Layout::new_with_graph(&graph);
        let grabbed = layout.node_pts_start[n / 2];
        let target = [
            layout.positions[grabbed][0],
            layout.positions[grabbed][1] + 250_000.0,
        ];
        layout.drag_preview_to(target, grabbed);
        assert_eq!(layout.positions[grabbed], target);
        let region = layout.scratch.drag_region.as_ref().unwrap();
        assert!(region.local);
        assert!(region.movable <= DRAG_REGION_POINTS);
        assert_eq!(
            region.movable,
            region
                .nodes
                .iter()
                .map(|&node| layout.node_pts_count[node])
                .sum::<usize>(),
            "the drag boundary must fall between complete segments"
        );

        let ci = layout.topo.point_component(grabbed);
        assert_drag_segment_lengths(&layout, ci);
        let stretched_link = layout.topo.distance_range(ci).any(|index| {
            let [a, b] = layout.topo.pbd_distances[index];
            let (a, b) = (a as usize, b as usize);
            let pa = layout.positions[a];
            let pb = layout.positions[b];
            layout.topo.phys_to_node[a] != layout.topo.phys_to_node[b]
                && (pa[0] - pb[0]).hypot(pa[1] - pb[1]) - layout.rest.distances[index] > 100.0
        });
        assert!(stretched_link, "the links must take up the extra distance");
    }

    #[test]
    fn pbd_circular_drag_preserves_lengths_and_open_area() {
        use Strand::Forward as F;
        let graph = graph(
            &[900.0, 900.0, 900.0],
            &[(0, F, 1, F), (1, F, 2, F), (2, F, 0, F)],
        );
        let mut layout = Layout::new_with_graph(&graph);
        let ci = layout.topo.comp_ids[0] as usize;
        assert!(layout.topo.circular[ci]);
        let initial_area = layout.rest.ring_area[ci].abs();
        assert!(initial_area > 0.01);

        let grabbed = layout.node_pts_start[0] + layout.node_pts_count[0] / 2;
        let target = [
            layout.positions[grabbed][0] + 250.0,
            layout.positions[grabbed][1] - 180.0,
        ];
        assert!(layout.drag_pbd_to(target, grabbed));
        assert_eq!(layout.positions[grabbed], target);

        assert_lra_limits(&layout, ci, target);
        assert_drag_segment_lengths(&layout, ci);
        assert!(
            layout
                .positions
                .iter()
                .flatten()
                .all(|value| value.is_finite())
        );

        let area = polygon_signed_area(&layout.positions, layout.topo.ring_paths.row(ci)).abs();
        assert!(
            area > initial_area * 0.35,
            "ring collapsed too far: area {area}, initial {initial_area}"
        );
    }

    #[test]
    fn drag_force_filter_smooths_direction_reversal() {
        let previous = [100.0_f32, 0.0];
        let raw = [-100.0_f32, 0.0];
        let filtered = [
            previous[0] + (raw[0] - previous[0]) * DRAG_FORCE_SMOOTHING,
            previous[1] + (raw[1] - previous[1]) * DRAG_FORCE_SMOOTHING,
        ];

        assert!(
            filtered[0] > 0.0,
            "one opposing sample should not immediately flip the filtered force"
        );
        assert!(filtered[0].abs() < previous[0].abs());
    }

    #[test]
    fn linked_segments_keep_following_during_long_far_drag() {
        use Strand::Forward as F;
        let graph = graph(&[1200.0, 1200.0, 1200.0], &[(0, F, 1, F), (1, F, 2, F)]);
        let mut layout = Layout::new_with_graph(&graph);

        let grabbed = layout.node_pts_start[0] + layout.node_pts_count[0] - 1;
        let follower_before = layout.center(2);
        let target = [
            layout.positions[grabbed][0] + 20_000.0,
            layout.positions[grabbed][1] + 4_000.0,
        ];

        // Keep holding the same far-away target long enough that the normal
        // relaxation temperature would have cooled almost completely.
        for _ in 0..200 {
            layout.step(&graph, &LayoutParams::default(), Some((target, grabbed)));
        }

        let follower_after = layout.center(2);
        let follower_move =
            (follower_after[0] - follower_before[0]).hypot(follower_after[1] - follower_before[1]);

        assert_eq!(layout.positions[grabbed], target);
        assert!(
            follower_move > 5_000.0,
            "linked segments should continue following a long drag; moved only {follower_move}"
        );
    }

    /// Opt-in memory accounting for a local assembly: heap bytes of the
    /// view graph, one layout copy, the shared topology and a rebuild cache.
    #[test]
    #[ignore = "set GFA_BENCH_PATH to a local GFA file"]
    fn memory_breakdown() {
        let path = std::env::var("GFA_BENCH_PATH").expect("GFA_BENCH_PATH is required");
        let gfa = crate::gfa::parse_gfa(&path).unwrap();
        let view = ViewGraph::from_gfa(&gfa, &crate::filter::FilterParams::default());
        let layout = Layout::new_with_graph(&view);
        let worker = layout.clone();
        let (per_copy, shared) = layout.heap_bytes();
        let cache = LayoutCache::capture(None, gfa.segments.len(), &view, &layout);
        let mb = |bytes: usize| bytes as f64 / 1.0e6;
        let segments = view.nodes.len().max(1) as f64;
        println!(
            "segments={} points={} per_copy={:.1}MB shared={:.1}MB ({:.1} B/segment) worker_copy={:.1}MB rebuild_cache={:.1}MB",
            view.nodes.len(),
            layout.positions.len(),
            mb(per_copy),
            mb(shared),
            shared as f64 / segments,
            mb(worker.heap_bytes().0),
            mb(cache.heap_bytes()),
        );
    }

    /// Opt-in benchmark against a local assembly, without opening a GUI.
    #[test]
    #[ignore = "set GFA_BENCH_PATH to a local GFA file"]
    fn benchmark_gfa() {
        let path = std::env::var("GFA_BENCH_PATH").expect("GFA_BENCH_PATH is required");
        let start = web_time::Instant::now();
        let parsed = crate::gfa::parse_gfa(&path).unwrap();
        let parse_time = start.elapsed();
        let graph = ViewGraph::from_gfa(&parsed, &crate::filter::FilterParams::default());
        let start = web_time::Instant::now();
        let mut layout = Layout::new_with_graph(&graph);
        let init = start.elapsed();
        let steps = std::env::var("GFA_BENCH_STEPS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let start = web_time::Instant::now();
        for _ in 0..steps {
            layout.step(&graph, &LayoutParams::default(), None);
        }
        eprintln!(
            "{}: {} segments, {} links, {} components, {} rings, {} physics points; parse {:?}, initial layout {:?}, {} steps {:?}",
            path,
            graph.nodes.len(),
            graph.edges.len(),
            layout.topo.component_count(),
            layout.topo.circular.iter().filter(|&&v| v).count(),
            layout.positions.len(),
            parse_time,
            init,
            steps,
            start.elapsed()
        );
        assert!(layout.positions.iter().flatten().all(|v| v.is_finite()));
        if let Ok(output) = std::env::var("GFA_BENCH_OUTPUT") {
            let file = std::io::BufWriter::new(std::fs::File::create(output).unwrap());
            serde_json::to_writer(
                file,
                &serde_json::json!({
                    "positions": layout.positions, "starts": &*layout.node_pts_start,
                    "counts": &*layout.node_pts_count, "components": layout.topo.comp_ids,
                    "circular": layout.topo.circular
                }),
            )
            .unwrap();
        }
    }

    #[test]
    fn large_connected_graph_stays_finite() {
        use Strand::Forward as F;
        let links: Vec<_> = (1..10000).map(|i| (i - 1, F, i, F)).collect();
        let graph = graph(&vec![200.0; 10000], &links);
        let start = web_time::Instant::now();
        let mut layout = Layout::new_with_graph(&graph);
        let init = start.elapsed();
        let start = web_time::Instant::now();
        for _ in 0..5 {
            layout.step(&graph, &LayoutParams::default(), None);
        }
        eprintln!(
            "10k connected segments: init {:?}, 5 steps {:?}",
            init,
            start.elapsed()
        );
        assert!(layout.positions.iter().flatten().all(|v| v.is_finite()));
        assert_eq!(layout.iteration, 5);
    }

    #[cfg(feature = "ogdf")]
    #[test]
    fn bandage_initialization_is_settled() {
        use Strand::Forward as F;
        let graph = graph(
            &[400.0; 5],
            &[
                (0, F, 1, F),
                (0, F, 2, F),
                (1, F, 3, F),
                (2, F, 3, F),
                (3, F, 4, F),
            ],
        );
        let layout = Layout::new_with_graph_backend(&graph, LayoutBackend::Bandage);
        assert!(layout.topo.active_count > 0);
        assert!(
            layout.converged,
            "native FMMM must succeed without falling back"
        );
        assert_eq!(layout.iteration, 0);
        assert!(layout.positions.iter().flatten().all(|v| v.is_finite()));
        let min_y = layout
            .positions
            .iter()
            .map(|p| p[1])
            .fold(f32::INFINITY, f32::min);
        let max_y = layout
            .positions
            .iter()
            .map(|p| p[1])
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(max_y - min_y > 100.0);
    }

    #[test]
    fn wide_branching_levels_are_compact() {
        use Strand::Forward as F;
        let links: Vec<_> = (1..1000).map(|i| (0, F, i, F)).collect();
        let graph = graph(&vec![200.0; 1000], &links);
        let layout = Layout::new_with_graph(&graph);
        let mut lo = [f32::INFINITY; 2];
        let mut hi = [f32::NEG_INFINITY; 2];
        for p in &layout.positions {
            for d in 0..2 {
                lo[d] = lo[d].min(p[d]);
                hi[d] = hi[d].max(p[d]);
            }
        }
        let ratio = (hi[0] - lo[0]) / (hi[1] - lo[1]);
        assert!((0.3..3.0).contains(&ratio), "aspect ratio {ratio}");
    }

    #[test]
    fn empty_and_many_components() {
        let empty = graph(&[], &[]);
        let mut layout = Layout::new_with_graph(&empty);
        layout.step(&empty, &LayoutParams::default(), None);
        let graph = graph(&vec![200.0; 10000], &[]);
        let start = web_time::Instant::now();
        let mut layout = Layout::new_with_graph(&graph);
        let init = start.elapsed();
        let start = web_time::Instant::now();
        for _ in 0..5 {
            layout.step(&graph, &LayoutParams::default(), None);
        }
        eprintln!(
            "10k components: init {:?}, 5 steps {:?}",
            init,
            start.elapsed()
        );
        assert_eq!(
            layout.positions.len(),
            layout.node_pts_count.iter().sum::<usize>()
        );
        assert!(
            layout.positions.len() >= 20_000,
            "each visible contig should retain at least its two endpoints"
        );
        assert!(layout.positions.iter().flatten().all(|v| v.is_finite()));
    }
}
