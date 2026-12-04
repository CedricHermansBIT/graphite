//! Rendering: draws the assembly graph onto an egui canvas.
//!
//! Per frame the renderer asks a spatial index for the segments and links that
//! intersect the viewport (O(visible), not O(graph)), then appends their
//! geometry to a few anti-aliased meshes:
//!  - links: lines whose width grows with zoom; jump links are dashed;
//!  - segments: a darker rim under the fill, mitred joins, Catmull–Rom
//!    smoothing when zoomed in, and a pointed strand arrow at the end;
//!  - segments smaller than a few pixels: one dot per 3×3-pixel cell.
//!
//! Labels are placed greedily (selected > hovered > longest on screen) on a
//! screen-space occupancy grid, so they never overlap.

mod colormap;
mod geometry;
mod labels;
mod overlay;
mod spatial;

#[cfg(test)]
mod canvas_bench;

#[cfg(test)]
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use egui::{Color32, FontId, Painter, Pos2, Rect, Stroke, Vec2, vec2};
use rayon::prelude::*;
use web_time::Instant;

pub(crate) use colormap::{depth_color_on, length_color_on};
use geometry::{MeshBuilder, clip_segment, smooth_into, split_arrow};
pub(crate) use labels::{LabelPlacer, MAX_LABEL_CHARS, truncate_label};
use overlay::{CONTAINMENT_COLOR, OverlayCache, PATH_COLOR, WALK_COLOR, step_points};
use spatial::{Bounds, EMPTY_BOUNDS, LooseGrid, intersects, is_finite, union};

use crate::filter::ColorMode;
use crate::gfa::{GfaGraph, Strand};
use crate::graph::{EdgeInfo, EdgeKind, NodeInfo, ViewGraph};
use crate::layout::Layout;
use crate::selection::Selection;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

fn points_bounds(points: &[[f32; 2]]) -> Bounds {
    let mut bounds = EMPTY_BOUNDS;
    for point in points {
        bounds = [
            bounds[0].min(point[0]),
            bounds[1].min(point[1]),
            bounds[2].max(point[0]),
            bounds[3].max(point[1]),
        ];
    }
    bounds
}

fn edge_endpoints(layout: &Layout, edge: &EdgeInfo) -> Option<([f32; 2], [f32; 2])> {
    if edge.from >= layout.num_nodes() || edge.to >= layout.num_nodes() {
        return None;
    }
    // Forward exits from the last physics point, reverse from the first.
    let from = match edge.from_strand {
        Strand::Forward => layout.end(edge.from),
        Strand::Reverse => layout.start(edge.from),
    };
    let to = match edge.to_strand {
        Strand::Forward => layout.start(edge.to),
        Strand::Reverse => layout.end(edge.to),
    };
    Some((from, to))
}

fn edge_bounds(layout: &Layout, edge: &EdgeInfo) -> Bounds {
    edge_endpoints(layout, edge).map_or([f32::NAN; 4], |(a, b)| {
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[0].max(b[0]),
            a[1].max(b[1]),
        ]
    })
}

/// Geometry derived from layout positions and reused while only pan/zoom
/// changes. While a segment is dragged, only the segments the drag can move
/// and their links are updated (see [`RenderCache::update_nodes`]).
pub struct RenderCache {
    pub revision: usize,
    node_count: usize,
    edge_count: usize,
    point_count: usize,
    node_bounds: Vec<Bounds>,
    edge_bounds: Vec<Bounds>,
    world_bounds: Bounds,
    node_grid: LooseGrid,
    edge_grid: LooseGrid,
    /// Spatial representatives for the fitted overview, in painter order.
    overview_nodes: Vec<u32>,
    overview_edges: Vec<u32>,
    /// Finer representatives for views up to [`NEAR_OVERVIEW_SCALE`] times
    /// closer than the fitted overview.
    near_nodes: Vec<u32>,
    near_edges: Vec<u32>,
    /// Items whose geometry changed after the grids were built. They are
    /// skipped in grid results and tested from these short lists instead.
    node_moved: Vec<bool>,
    moved_nodes: Vec<u32>,
    edge_moved: Vec<bool>,
    moved_edges: Vec<u32>,
    /// Node → incident edges (CSR).
    node_edges: (Vec<u32>, Vec<u32>),
    generation: u64,
    built_at: Instant,
    build_ms: f32,
    missing_depth: bool,
    missing_read_count: bool,
    pub(crate) overlay: OverlayCache,
}

impl RenderCache {
    pub fn new(graph: &ViewGraph, layout: &Layout) -> Self {
        let start = Instant::now();
        let num_nodes = layout.num_nodes();
        let node_bounds: Vec<Bounds> = (0..graph.nodes.len())
            .into_par_iter()
            .with_min_len(4096)
            .map(|node| {
                if node < num_nodes {
                    points_bounds(layout.pts(node))
                } else {
                    EMPTY_BOUNDS
                }
            })
            .collect();
        let edge_bounds: Vec<Bounds> = graph
            .edges
            .par_iter()
            .with_min_len(4096)
            .map(|edge| edge_bounds(layout, edge))
            .collect();
        let world_bounds = node_bounds
            .iter()
            .filter(|bounds| is_finite(bounds))
            .fold(EMPTY_BOUNDS, |acc, bounds| union(acc, *bounds));
        let representatives = |scale| {
            if graph.nodes.len() < OVERVIEW_MIN_NODES {
                return (Vec::new(), Vec::new());
            }
            rayon::join(
                || overview_node_representatives(layout, &node_bounds, world_bounds, scale),
                || overview_edge_representatives(&edge_bounds, world_bounds, scale),
            )
        };
        let ((node_grid, edge_grid), ((overview_nodes, overview_edges), (near_nodes, near_edges))) =
            rayon::join(
                || {
                    rayon::join(
                        || LooseGrid::build(&node_bounds, |_| true),
                        || LooseGrid::build(&edge_bounds, |_| true),
                    )
                },
                || {
                    rayon::join(
                        || representatives(1),
                        || representatives(NEAR_OVERVIEW_SCALE),
                    )
                },
            );
        let (node_edges, (missing_depth, missing_read_count)) = rayon::join(
            || Self::index_incident_edges(graph),
            || {
                rayon::join(
                    || graph.nodes.par_iter().any(|node| node.depth.is_none()),
                    || graph.nodes.par_iter().any(|node| node.read_count.is_none()),
                )
            },
        );
        Self {
            revision: layout.revision(),
            node_count: graph.nodes.len(),
            edge_count: graph.edges.len(),
            point_count: layout.positions.len(),
            node_moved: vec![false; node_bounds.len()],
            edge_moved: vec![false; edge_bounds.len()],
            node_bounds,
            edge_bounds,
            world_bounds,
            node_grid,
            edge_grid,
            overview_nodes,
            overview_edges,
            near_nodes,
            near_edges,
            moved_nodes: Vec::new(),
            moved_edges: Vec::new(),
            node_edges,
            generation: next_generation(),
            built_at: Instant::now(),
            build_ms: start.elapsed().as_secs_f32() * 1000.0,
            missing_depth,
            missing_read_count,
            overlay: OverlayCache::default(),
        }
    }

    /// Whether this cache describes `graph` and `layout` (same element counts).
    pub(crate) fn is_compatible(&self, graph: &ViewGraph, layout: &Layout) -> bool {
        self.node_count == graph.nodes.len()
            && self.edge_count == graph.edges.len()
            && self.point_count == layout.positions.len()
    }

    /// Changes whenever any cached geometry changes.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// A running layout moves everything; rebuild at most every four build
    /// durations so rebuilding costs ≤ 20% of the frame budget.
    pub(crate) fn rebuild_due(&self) -> bool {
        self.built_at.elapsed().as_secs_f32() * 1000.0 >= self.build_ms * 4.0
    }

    /// Once many items moved, a full rebuild is cheaper than the side lists.
    pub(crate) fn needs_rebuild(&self) -> bool {
        self.moved_nodes.len() > 50_000.max(self.node_count / 8)
    }

    pub(crate) fn missing_values(&self, mode: &ColorMode) -> bool {
        match mode {
            ColorMode::Depth => self.missing_depth,
            ColorMode::ReadCount => self.missing_read_count,
            _ => false,
        }
    }

    fn index_incident_edges(graph: &ViewGraph) -> (Vec<u32>, Vec<u32>) {
        let node_count = graph.nodes.len();
        let mut starts = vec![0u32; node_count + 1];
        for edge in &graph.edges {
            for node in [edge.from, edge.to] {
                if node < node_count {
                    starts[node + 1] += 1;
                }
            }
        }
        for index in 1..starts.len() {
            starts[index] += starts[index - 1];
        }
        let mut cursor = starts.clone();
        let mut list = vec![0u32; starts[node_count] as usize];
        for (index, edge) in graph.edges.iter().enumerate() {
            for node in [edge.from, edge.to] {
                if node < node_count {
                    list[cursor[node] as usize] = index as u32;
                    cursor[node] += 1;
                }
            }
        }
        (starts, list)
    }

    /// Recompute geometry for `nodes` and their links after they moved.
    pub(crate) fn update_nodes(&mut self, graph: &ViewGraph, layout: &Layout, nodes: &[usize]) {
        let (starts, list) = &self.node_edges;
        for &node in nodes {
            if node >= self.node_count || node >= layout.num_nodes() {
                continue;
            }
            let bounds = points_bounds(layout.pts(node));
            self.node_bounds[node] = bounds;
            self.world_bounds = union(self.world_bounds, bounds);
            if !self.node_moved[node] {
                self.node_moved[node] = true;
                self.moved_nodes.push(node as u32);
            }
            for &edge in &list[starts[node] as usize..starts[node + 1] as usize] {
                let edge = edge as usize;
                self.edge_bounds[edge] = edge_bounds(layout, &graph.edges[edge]);
                if !self.edge_moved[edge] {
                    self.edge_moved[edge] = true;
                    self.moved_edges.push(edge as u32);
                }
            }
        }
        self.revision = layout.revision();
        self.generation = next_generation();
    }

    fn query_nodes(&self, view: &Bounds, out: &mut Vec<u32>) {
        self.query_nodes_for_drawing(view, out, usize::MAX);
    }

    fn query_nodes_for_drawing(&self, view: &Bounds, out: &mut Vec<u32>, cell_limit: usize) {
        self.node_grid
            .query_with_limit(view, &self.node_bounds, out, cell_limit);
        if !self.moved_nodes.is_empty() {
            out.retain(|&node| !self.node_moved[node as usize]);
            out.extend(
                self.moved_nodes
                    .iter()
                    .filter(|&&node| intersects(&self.node_bounds[node as usize], view)),
            );
        }
    }

    fn query_edges(&self, view: &Bounds, out: &mut Vec<u32>, cell_limit: usize) {
        self.edge_grid
            .query_with_limit(view, &self.edge_bounds, out, cell_limit);
        if !self.moved_edges.is_empty() {
            out.retain(|&edge| !self.edge_moved[edge as usize]);
            out.extend(
                self.moved_edges
                    .iter()
                    .filter(|&&edge| intersects(&self.edge_bounds[edge as usize], view)),
            );
        }
    }
}

/// Zoomed out, many nodes land in the same few pixels. Keep one
/// representative per world-space cell (`scale` times finer than a fitted
/// 1280×720 view needs), but retain long segments whose geometry spans a
/// cell. Selection is added at draw time.
fn overview_node_representatives(
    layout: &Layout,
    bounds: &[Bounds],
    world: Bounds,
    scale: usize,
) -> Vec<u32> {
    let grid_width = 384 * scale;
    let grid_height = 256 * scale;
    if !is_finite(&world) {
        return Vec::new();
    }
    let cell_w = (world[2] - world[0]).max(1.0) / grid_width as f32;
    let cell_h = (world[3] - world[1]).max(1.0) / grid_height as f32;
    let mut grid = vec![u32::MAX; grid_width * grid_height];
    let mut nodes = Vec::new();
    for (node, b) in bounds.iter().enumerate() {
        if !is_finite(b) {
            continue;
        }
        if b[2] - b[0] > cell_w || b[3] - b[1] > cell_h {
            nodes.push(node as u32);
            continue;
        }
        let point = layout.center(node);
        let x = ((point[0] - world[0]) / cell_w) as usize;
        let y = ((point[1] - world[1]) / cell_h) as usize;
        let cell = &mut grid[y.min(grid_height - 1) * grid_width + x.min(grid_width - 1)];
        if *cell == u32::MAX {
            *cell = node as u32;
        }
    }
    nodes.extend(grid.into_iter().filter(|&node| node != u32::MAX));
    nodes.sort_unstable();
    nodes
}

fn overview_edge_representatives(bounds: &[Bounds], world: Bounds, scale: usize) -> Vec<u32> {
    // A compact layout can make tens of thousands of links exceed one screen
    // pixel at fit zoom. Retain the longest link in each roughly 2.5-pixel
    // cell and direction class for a 1280x720 viewport (`scale` times finer).
    const DIRECTIONS: usize = 2;
    let grid_width = 512 * scale;
    let grid_height = 288 * scale;
    if !is_finite(&world) {
        return Vec::new();
    }
    let span_sq = |b: &Bounds| {
        let (dx, dy) = (b[2] - b[0], b[3] - b[1]);
        dx * dx + dy * dy
    };
    let cell_w = (world[2] - world[0]).max(1.0) / grid_width as f32;
    let cell_h = (world[3] - world[1]).max(1.0) / grid_height as f32;
    let mut slots = vec![u32::MAX; grid_width * grid_height * DIRECTIONS];
    for (index, b) in bounds.iter().enumerate() {
        let span = span_sq(b);
        if !span.is_finite() {
            continue;
        }
        let x = (((b[0] + b[2]) * 0.5 - world[0]) / cell_w) as usize;
        let y = (((b[1] + b[3]) * 0.5 - world[1]) / cell_h) as usize;
        let direction = usize::from(b[2] - b[0] < b[3] - b[1]);
        let cell =
            (y.min(grid_height - 1) * grid_width + x.min(grid_width - 1)) * DIRECTIONS + direction;
        let slot = &mut slots[cell];
        if *slot == u32::MAX || span > span_sq(&bounds[*slot as usize]) {
            *slot = index as u32;
        }
    }
    let mut selected: Vec<u32> = slots
        .into_iter()
        .filter(|&index| index != u32::MAX)
        .collect();
    selected.sort_unstable();
    selected
}

/// The near overview's representative grids are this many times finer than
/// the fitted overview's, and serve views up to that much closer.
const NEAR_OVERVIEW_SCALE: usize = 4;
const OVERVIEW_MIN_NODES: usize = 100_000;
/// Limit work when many pieces of a very large graph occupy a single
/// index cell. Geometry with its own cell keeps its full detail.
const DENSE_INDEX_THRESHOLD: usize = 2_000_000;
const DRAW_ITEMS_PER_CELL: usize = 256;
const DIRECT_HIGHLIGHT_LIMIT: usize = 4_096;

/// Node and link representatives to draw instead of every visible item, for
/// large graphs seen from far enough out.
fn overview_representatives(
    cache: &RenderCache,
    viewport: Rect,
    zoom: f32,
    node_count: usize,
) -> Option<(&[u32], &[u32])> {
    let w = cache.world_bounds;
    let fit_zoom = (viewport.width() * 0.85 / (w[2] - w[0]).max(1.0))
        .min(viewport.height() * 0.85 / (w[3] - w[1]).max(1.0));
    if node_count < OVERVIEW_MIN_NODES {
        None
    } else if zoom <= fit_zoom * 1.05 {
        Some((&cache.overview_nodes, &cache.overview_edges))
    } else if zoom <= fit_zoom * 1.05 * NEAR_OVERVIEW_SCALE as f32 {
        Some((&cache.near_nodes, &cache.near_edges))
    } else {
        None
    }
}

/// A screen-sized occupancy map avoids a million hash probes at overview zoom.
struct DotCells {
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    cell: f32,
    occupied: Vec<u8>,
}

impl DotCells {
    fn new(viewport: Rect) -> Self {
        Self::with_cell_size(viewport, 3.0)
    }

    fn with_cell_size(viewport: Rect, cell: f32) -> Self {
        const MARGIN: f32 = 45.0; // larger than the maximum dot radius
        let left = ((viewport.left() - MARGIN) / cell).floor() as i32;
        let top = ((viewport.top() - MARGIN) / cell).floor() as i32;
        let right = ((viewport.right() + MARGIN) / cell).floor() as i32;
        let bottom = ((viewport.bottom() + MARGIN) / cell).floor() as i32;
        let width = (right - left + 1).max(0) as usize;
        let height = (bottom - top + 1).max(0) as usize;
        Self {
            left,
            top,
            width,
            height,
            cell,
            occupied: vec![0; width.saturating_mul(height)],
        }
    }

    fn insert(&mut self, point: Pos2) -> bool {
        self.insert_bits(point, 1)
    }

    /// Mark `bits` in the cell under `point`; false if any was already set
    /// or the point lies outside the map.
    fn insert_bits(&mut self, point: Pos2, bits: u8) -> bool {
        let x = (point.x / self.cell).floor() as i32 - self.left;
        let y = (point.y / self.cell).floor() as i32 - self.top;
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return false;
        }
        let cell = &mut self.occupied[y as usize * self.width + x as usize];
        if *cell & bits != 0 {
            return false;
        }
        *cell |= bits;
        true
    }
}

pub struct RenderParams {
    pub zoom: f32,
    pub pan: Vec2,
    pub color_mode: ColorMode,
    pub show_labels: bool,
    pub edge_opacity: f32,
    pub edge_visible_min_zoom: f32,
    pub min_depth_color: f32,
    pub max_depth_color: f32,
    pub min_length_color: f32,
    pub max_length_color: f32,
    pub node_scale: f32,
    pub canvas_foreground: Color32,
    pub canvas_background: Color32,
    /// Theme-aware highlight for selected segments and links.
    pub selection_color: Color32,
    /// Neutral color for segments whose color-mode value is missing.
    pub missing_color: Color32,
    /// Dim the base graph so an active path/walk overlay stands out.
    pub dim_base: bool,
}

impl Default for RenderParams {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Vec2::ZERO,
            color_mode: ColorMode::Depth,
            show_labels: true,
            edge_opacity: 0.6,
            edge_visible_min_zoom: 0.0,
            min_depth_color: 0.0,
            max_depth_color: 100.0,
            min_length_color: 1.0,
            max_length_color: 100_000.0,
            node_scale: 1.0,
            canvas_foreground: Color32::from_rgb(190, 205, 226),
            canvas_background: Color32::from_rgb(20, 22, 28),
            selection_color: Color32::from_rgb(255, 72, 170),
            missing_color: Color32::from_rgb(118, 126, 140),
            dim_base: false,
        }
    }
}

impl RenderParams {
    /// Segment half-width in screen points; grows modestly with zoom so
    /// segments stay visible when zoomed out.
    pub(crate) fn half_width(&self) -> f32 {
        (8.0 * self.node_scale * self.zoom.max(0.0).sqrt()).clamp(1.5, 40.0)
    }

    /// Link width in screen points.
    pub(crate) fn link_width(&self) -> f32 {
        (self.half_width() * 0.22).clamp(1.0, 4.0)
    }

    fn to_screen(&self, viewport: Rect) -> impl Fn([f32; 2]) -> Pos2 + Copy {
        let zoom = self.zoom;
        let offset = self.pan + viewport.center().to_vec2();
        move |world: [f32; 2]| Pos2::new(world[0] * zoom + offset.x, world[1] * zoom + offset.y)
    }

    /// World-space bounds of `viewport`, expanded by `margin_px` screen points.
    fn view_bounds(&self, viewport: Rect, margin_px: f32) -> Bounds {
        let zoom = self.zoom.max(1e-9);
        let offset = self.pan + viewport.center().to_vec2();
        [
            (viewport.left() - margin_px - offset.x) / zoom,
            (viewport.top() - margin_px - offset.y) / zoom,
            (viewport.right() + margin_px - offset.x) / zoom,
            (viewport.bottom() + margin_px - offset.y) / zoom,
        ]
    }
}

/// Per-frame interaction state that is not part of the render settings.
#[derive(Default)]
pub(crate) struct FrameOptions<'a> {
    pub(crate) hovered: Option<usize>,
    /// Screen regions (legend, minimap) that labels must avoid.
    pub(crate) reserved: &'a [Rect],
}

/// Draw without a cache (tests and benchmarks); visibility is scanned.
#[cfg_attr(not(test), allow(dead_code))]
pub fn draw_graph(
    painter: &Painter,
    viewport: Rect,
    graph: &ViewGraph,
    layout: &Layout,
    selection: &Selection,
    params: &RenderParams,
) {
    draw_graph_frame(
        painter,
        viewport,
        graph,
        layout,
        selection,
        params,
        None,
        &FrameOptions::default(),
    );
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn draw_graph_cached(
    painter: &Painter,
    viewport: Rect,
    graph: &ViewGraph,
    layout: &Layout,
    selection: &Selection,
    params: &RenderParams,
    cache: &RenderCache,
) {
    draw_graph_frame(
        painter,
        viewport,
        graph,
        layout,
        selection,
        params,
        Some(cache),
        &FrameOptions::default(),
    );
}

/// Visible node indices in ascending (painter) order. With `overview`
/// representatives, only those (plus selected and moved nodes) are drawn.
fn collect_nodes(
    cache: Option<&RenderCache>,
    graph: &ViewGraph,
    layout: &Layout,
    selection: &Selection,
    view: &Bounds,
    overview: Option<&[u32]>,
    out: &mut Vec<u32>,
) {
    let count = graph.nodes.len().min(layout.num_nodes());
    match (cache, overview) {
        (Some(cache), Some(representatives)) => {
            out.extend(
                representatives
                    .iter()
                    .filter(|&&node| intersects(&cache.node_bounds[node as usize], view)),
            );
            if count < DENSE_INDEX_THRESHOLD || selection.nodes.len() <= DIRECT_HIGHLIGHT_LIMIT {
                out.extend(selection.nodes.iter().map(|&node| node as u32));
            }
            out.extend_from_slice(&cache.moved_nodes);
            out.retain(|&node| (node as usize) < count);
            out.sort_unstable();
            out.dedup();
        }
        (Some(cache), None) => {
            let limit = if count >= DENSE_INDEX_THRESHOLD {
                DRAW_ITEMS_PER_CELL
            } else {
                usize::MAX
            };
            cache.query_nodes_for_drawing(view, out, limit);
            let direct_highlights = limit != usize::MAX
                && !selection.nodes.is_empty()
                && selection.nodes.len() <= DIRECT_HIGHLIGHT_LIMIT;
            if direct_highlights {
                out.extend(selection.nodes.iter().filter_map(|&node| {
                    (node < count && intersects(&cache.node_bounds[node], view))
                        .then_some(node as u32)
                }));
            }
            out.retain(|&node| (node as usize) < count);
            sort_ids(out);
            if direct_highlights {
                out.dedup();
            }
        }
        (None, _) => out.extend(
            (0..count)
                .filter(|&node| intersects(&points_bounds(layout.pts(node)), view))
                .map(|node| node as u32),
        ),
    }
}

fn collect_edges(
    cache: Option<&RenderCache>,
    graph: &ViewGraph,
    layout: &Layout,
    selection: &Selection,
    view: &Bounds,
    overview: Option<&[u32]>,
    out: &mut Vec<u32>,
) {
    match (cache, overview) {
        (Some(cache), Some(representatives)) => {
            out.extend(
                representatives
                    .iter()
                    .filter(|&&edge| intersects(&cache.edge_bounds[edge as usize], view)),
            );
            if !selection.edges.is_empty() {
                // Selected links stay visible even if another link
                // represents their overview cell.
                out.extend(graph.edges.iter().enumerate().filter_map(|(index, edge)| {
                    selection
                        .edges
                        .contains(&(edge.from, edge.to))
                        .then_some(index as u32)
                }));
            }
            out.extend_from_slice(&cache.moved_edges);
            out.sort_unstable();
            out.dedup();
        }
        (Some(cache), None) => {
            let limit = if graph.edges.len() >= DENSE_INDEX_THRESHOLD && selection.edges.is_empty()
            {
                DRAW_ITEMS_PER_CELL
            } else {
                usize::MAX
            };
            cache.query_edges(view, out, limit);
            sort_ids(out);
        }
        (None, _) => out.extend(
            graph
                .edges
                .iter()
                .enumerate()
                .filter(|(_, edge)| intersects(&edge_bounds(layout, edge), view))
                .map(|(index, _)| index as u32),
        ),
    }
}

/// Ascending painter order; zoomed-out views of large graphs hold millions.
fn sort_ids(ids: &mut [u32]) {
    if ids.len() > 65_536 {
        ids.par_sort_unstable();
    } else {
        ids.sort_unstable();
    }
}

/// Links shorter than this (screen points) are drawn once per occupancy cell
/// and direction: in dense views they pile up under the segments.
const SHORT_LINK: f32 = 4.0;

/// At extreme screen densities, limit the number of overlapping ribbons and
/// links sent to the GPU. The threshold scales with the viewport area.
fn dense_view(viewport: Rect, candidates: usize) -> bool {
    candidates > (viewport.area() / 16.0).max(25_000.0) as usize
}

fn direction_bit(delta: Vec2) -> u8 {
    let x = delta.x.abs();
    let y = delta.y.abs();
    if x > y * 2.0 {
        1
    } else if y > x * 2.0 {
        2
    } else if delta.x.is_sign_positive() == delta.y.is_sign_positive() {
        4
    } else {
        8
    }
}

/// Return the midpoint of the portion of a link inside the drawing region.
/// A link's box can overlap the viewport even when the link itself misses it.
fn visible_link_midpoint(a: Pos2, b: Pos2, region: Rect) -> Option<Pos2> {
    let (enter, exit) = clip_segment(a, b, region)?;
    Some(a + (b - a) * ((enter + exit) * 0.5))
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(
        channel(a.r(), b.r()),
        channel(a.g(), b.g()),
        channel(a.b(), b.b()),
    )
}

/// Opaque dimming toward the canvas: overlapping dimmed segments do not
/// produce darker spots, and hue is reduced so overlays stand out.
fn dim(color: Color32, background: Color32) -> Color32 {
    let grey = ((color.r() as u16 + color.g() as u16 + color.b() as u16) / 3) as u8;
    mix(
        mix(color, Color32::from_rgb(grey, grey, grey), 0.5),
        background,
        0.68,
    )
}

fn rim(color: Color32) -> Color32 {
    Color32::from_rgb(color.r() / 2, color.g() / 2, color.b() / 2)
}

struct LabelCandidate {
    node: u32,
    rank: u8,
    length: f32,
    anchor: Pos2,
    dimmed: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_graph_frame(
    painter: &Painter,
    viewport: Rect,
    graph: &ViewGraph,
    layout: &Layout,
    selection: &Selection,
    params: &RenderParams,
    cache: Option<&RenderCache>,
    frame: &FrameOptions<'_>,
) {
    let cache = cache.filter(|cache| {
        cache.node_count == graph.nodes.len() && cache.edge_count == graph.edges.len()
    });
    let lod = params.zoom;
    let to_screen = params.to_screen(viewport);
    let feather = 1.0 / painter.pixels_per_point().max(0.1);
    let half_h = params.half_width();
    let view = params.view_bounds(viewport, half_h + 4.0);
    let overview =
        cache.and_then(|cache| overview_representatives(cache, viewport, lod, graph.nodes.len()));
    let mut ids = Vec::new();

    // --- Links (under segments) ---
    if lod > params.edge_visible_min_zoom
        && (params.edge_opacity > 0.0 || !selection.edges.is_empty())
    {
        collect_edges(
            cache,
            graph,
            layout,
            selection,
            &view,
            overview.map(|(_, edges)| edges),
            &mut ids,
        );
        let mut links = MeshBuilder::new(feather, viewport);
        let mut selected_links = MeshBuilder::new(feather, viewport);
        let width = params.link_width();
        let alpha = params.edge_opacity.clamp(0.0, 1.0) * if params.dim_base { 0.35 } else { 1.0 };
        let color = params.canvas_foreground.gamma_multiply(alpha);
        // Without selected links, cached bounds reject sub-point and
        // overlapping short links before their endpoints are looked up.
        let prefilter = cache.filter(|_| selection.edges.is_empty());
        let mut short_links = DotCells::new(viewport);
        let dense = cache.is_some() && overview.is_none() && dense_view(viewport, ids.len());
        let mut dense_links = dense.then(|| DotCells::with_cell_size(viewport, 8.0));
        let link_region = viewport.expand(width + 4.0);
        for &index in &ids {
            if selection.edges.is_empty() && links.remaining_vertices() < 8 {
                break;
            }
            if let Some(cache) = prefilter {
                let b = cache.edge_bounds[index as usize];
                let (dx, dy) = ((b[2] - b[0]) * lod, (b[3] - b[1]) * lod);
                let length_sq = dx * dx + dy * dy;
                if length_sq.is_nan() || length_sq < 1.0 {
                    continue;
                }
                if length_sq < SHORT_LINK * SHORT_LINK {
                    let middle = to_screen([(b[0] + b[2]) * 0.5, (b[1] + b[3]) * 0.5]);
                    if !short_links.insert_bits(middle, if dx >= dy { 1 } else { 2 }) {
                        continue;
                    }
                }
            }
            let edge = &graph.edges[index as usize];
            let Some((a, b)) = edge_endpoints(layout, edge) else {
                continue;
            };
            let bounds = [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[0].max(b[0]),
                a[1].max(b[1]),
            ];
            if !intersects(&bounds, &view) {
                continue;
            }
            let (a, b) = (to_screen(a), to_screen(b));
            let is_selected =
                !selection.edges.is_empty() && selection.edges.contains(&(edge.from, edge.to));
            if !is_selected && (alpha == 0.0 || a.distance_sq(b) < 1.0) {
                continue;
            }
            if let Some(cells) = &mut dense_links {
                let Some(midpoint) = visible_link_midpoint(a, b, link_region) else {
                    continue;
                };
                let direction = direction_bit(b - a);
                let layer = if is_selected {
                    direction << 4
                } else {
                    direction
                };
                if !cells.insert_bits(midpoint, layer) {
                    continue;
                }
            }
            let (mesh, width, color) = if is_selected {
                (&mut selected_links, width + 1.5, params.selection_color)
            } else {
                (&mut links, width, color)
            };
            if matches!(edge.kind, EdgeKind::Jump { .. }) {
                mesh.dashed_line(a, b, width, color, 4.0 + 2.0 * width, 3.0 + width);
            } else {
                mesh.line(a, b, width, color);
            }
        }
        for mesh in [links, selected_links] {
            if !mesh.is_empty() {
                painter.add(egui::Shape::mesh(mesh.mesh));
            }
        }
    }

    // --- Segments ---
    ids.clear();
    collect_nodes(
        cache,
        graph,
        layout,
        selection,
        &view,
        overview.map(|(nodes, _)| nodes),
        &mut ids,
    );
    if let Some(node) = frame.hovered
        && let Err(index) = ids.binary_search(&(node as u32))
    {
        ids.insert(index, node as u32);
    }
    // Like road casings on a map: every rim is drawn before any fill, so
    // touching or overlapping segments merge into one outlined band instead
    // of leaving rim slivers ("whiskers") at each junction. Selected and
    // hovered segments get their own rim + fill layer on top.
    let mut base_rim = MeshBuilder::new(feather, viewport);
    let mut base = MeshBuilder::new(feather, viewport);
    let mut top_rim = MeshBuilder::new(feather, viewport);
    let mut top = MeshBuilder::new(feather, viewport);
    let mut occupied_dots = DotCells::new(viewport);
    let mut dense_nodes =
        (cache.is_some() && overview.is_none() && dense_view(viewport, ids.len()))
            .then(|| DotCells::with_cell_size(viewport, 8.0));
    let drawing_area = viewport.expand(half_h + 4.0);
    let mut screen = Vec::new();
    let mut smooth = Vec::new();
    let mut body = Vec::new();
    let mut candidates = Vec::new();
    let has_selection = !selection.nodes.is_empty();
    let rim_width = if half_h >= 2.5 { 1.2 } else { 0.0 };
    for &node_index in &ids {
        let ni = node_index as usize;
        let points = layout.pts(ni);
        let bounds = cache.map_or_else(|| points_bounds(points), |cache| cache.node_bounds[ni]);
        let (screen_min, screen_max) = (
            to_screen([bounds[0], bounds[1]]),
            to_screen([bounds[2], bounds[3]]),
        );
        let screen_bounds = Rect::from_min_max(screen_min, screen_max);
        if !screen_bounds.intersects(drawing_area) {
            continue;
        }
        let is_selected = has_selection && selection.nodes.contains(&ni);
        let is_hovered = frame.hovered == Some(ni);
        if !is_selected && !is_hovered && base.remaining_vertices() < 12 {
            continue;
        }
        if let Some(cells) = &mut dense_nodes {
            let at = screen_bounds.intersect(drawing_area).center();
            let direction =
                direction_bit(to_screen(points[points.len() - 1]) - to_screen(points[0]));
            let layer = if is_selected {
                direction << 4
            } else {
                direction
            };
            if !is_hovered && !cells.insert_bits(at, layer) {
                continue;
            }
        }
        let extent = (screen_max.x - screen_min.x).max(screen_max.y - screen_min.y);
        let as_dot = points.len() == 1 || extent < 3.0;
        // Most dots of a dense view land on an occupied cell: skip them
        // before looking up the segment's attributes.
        let center = as_dot.then(|| to_screen(points[points.len() / 2]));
        if let Some(center) = center
            && !(is_selected || is_hovered || occupied_dots.insert(center))
        {
            continue;
        }
        let node = &graph.nodes[ni];
        let dimmed = params.dim_base && !is_selected;
        let mut fill = node_color(node, params);
        if dimmed {
            fill = dim(fill, params.canvas_background);
        }
        let (rim_mesh, mesh) = if is_selected || is_hovered {
            (&mut top_rim, &mut top)
        } else {
            (&mut base_rim, &mut base)
        };

        if let Some(center) = center {
            mesh.dot(
                center,
                half_h,
                if is_selected {
                    params.selection_color
                } else {
                    fill
                },
            );
            continue;
        }

        // Screen polyline without sub-pixel steps.
        screen.clear();
        let mut total = 0.0;
        for (index, &point) in points.iter().enumerate() {
            let point = to_screen(point);
            match screen.last() {
                Some(&last) if index + 1 < points.len() && point.distance_sq(last) < 0.25 => {}
                Some(&last) => {
                    let step = point.distance(last);
                    if step < 0.05 {
                        screen.pop();
                        screen.push(point);
                    } else {
                        total += step;
                        screen.push(point);
                    }
                }
                None => screen.push(point),
            }
        }
        if screen.len() < 2 || total < 0.5 {
            mesh.dot(screen[0], half_h, fill);
            continue;
        }
        let polyline: &[Pos2] = if (dense_nodes.is_none() || is_hovered)
            && screen.len() >= 3
            && total / (screen.len() - 1) as f32 > 12.0
        {
            smooth.clear();
            smooth_into(&screen, 6.0, &mut smooth);
            &smooth
        } else {
            &screen
        };

        let (border, border_width) = if is_selected {
            (params.selection_color, 2.5)
        } else if is_hovered {
            (params.canvas_foreground, 1.5)
        } else {
            (rim(fill), rim_width)
        };
        let arrow_len = if lod > 0.15 {
            (2.0 * half_h).min(total * 0.45)
        } else {
            0.0
        };
        body.clear();
        let (arrow_base, tip) = if arrow_len > 1.0 {
            split_arrow(polyline, arrow_len, &mut body)
        } else {
            body.extend_from_slice(polyline);
            (Pos2::ZERO, Pos2::ZERO)
        };
        let has_arrow = arrow_len > 1.0 && body.len() >= 2;
        if !has_arrow && arrow_len > 1.0 {
            body.clear();
            body.extend_from_slice(polyline);
        }
        if border_width > 0.0 {
            // The rim extends behind the blunt start and around the tip.
            let first = body[0];
            let direction = (body[1] - first).normalized();
            body[0] = first - direction * border_width;
            let normal = rim_mesh.ribbon(&body, half_h + border_width, border, true, !has_arrow);
            body[0] = first;
            if has_arrow && let Some(normal) = normal {
                let length = arrow_base.distance(tip).max(1e-3);
                let slant = (length * length + half_h * half_h).sqrt();
                let axis = (tip - arrow_base) / length;
                rim_mesh.arrow_tip(
                    arrow_base,
                    normal,
                    half_h + border_width * slant / length,
                    tip + axis * (border_width * slant / half_h),
                    border,
                );
            }
        }
        if let Some(normal) = mesh.ribbon(&body, half_h, fill, true, !has_arrow)
            && has_arrow
        {
            mesh.arrow_tip(arrow_base, normal, half_h, tip, fill);
        }

        if params.show_labels && total >= 36.0 {
            candidates.push(LabelCandidate {
                node: node_index,
                rank: if is_selected {
                    0
                } else if is_hovered {
                    1
                } else {
                    2
                },
                length: total,
                anchor: point_at_half_length(polyline, total),
                dimmed,
            });
        }
    }
    for mesh in [base_rim, base, top_rim, top] {
        if !mesh.is_empty() {
            painter.add(egui::Shape::mesh(mesh.mesh));
        }
    }

    draw_canvas_labels(painter, viewport, graph, params, frame, half_h, candidates);
}

fn point_at_half_length(points: &[Pos2], total: f32) -> Pos2 {
    let mut remaining = total * 0.5;
    for pair in points.windows(2) {
        let length = pair[0].distance(pair[1]);
        if length >= remaining && length > 0.0 {
            return pair[0] + (pair[1] - pair[0]) * (remaining / length);
        }
        remaining -= length;
    }
    points[points.len() / 2]
}

fn draw_canvas_labels(
    painter: &Painter,
    viewport: Rect,
    graph: &ViewGraph,
    params: &RenderParams,
    frame: &FrameOptions<'_>,
    half_h: f32,
    mut candidates: Vec<LabelCandidate>,
) {
    if candidates.is_empty() {
        return;
    }
    const MAX_CANDIDATES: usize = 1500;
    const MAX_ATTEMPTS: usize = 600;
    let order = |a: &LabelCandidate, b: &LabelCandidate| {
        a.rank
            .cmp(&b.rank)
            .then(b.length.total_cmp(&a.length))
            .then(a.node.cmp(&b.node))
    };
    if candidates.len() > MAX_CANDIDATES {
        candidates.select_nth_unstable_by(MAX_CANDIDATES, order);
        candidates.truncate(MAX_CANDIDATES);
    }
    candidates.sort_unstable_by(order);

    let mut placer = LabelPlacer::new(viewport, 4.0);
    for &rect in frame.reserved {
        placer.block(rect);
    }
    let font = FontId::proportional((11.0 * params.zoom.max(0.0).sqrt()).clamp(10.0, 13.0));
    let halo = params.canvas_background.gamma_multiply(0.8);
    for candidate in candidates.iter().take(MAX_ATTEMPTS) {
        let name = &graph.nodes[candidate.node as usize].name;
        let color = if candidate.dimmed {
            params.canvas_foreground.gamma_multiply(0.6)
        } else {
            params.canvas_foreground
        };
        let galley = painter.layout_no_wrap(
            truncate_label(name, MAX_LABEL_CHARS).into_owned(),
            font.clone(),
            color,
        );
        let size = galley.size() + vec2(8.0, 3.0);
        if let Some(rect) = placer.place_near(candidate.anchor, size, half_h) {
            painter.rect_filled(rect, 3.0, halo);
            painter.galley(rect.min + vec2(4.0, 1.5), galley, color);
        }
    }
}

/// Draw parsed GFA1 metadata overlays on top of the base assembly graph.
///
/// Paths and walks highlight their oriented segment traversal. Containments
/// attach to the corresponding fractional position along the drawn container
/// polyline. Filtered-out segments are skipped rather than forcing them back
/// into the current view. Resolved steps are cached in `cache` per selected
/// overlay; without a cache they are resolved for this frame only.
#[allow(clippy::too_many_arguments)]
pub fn draw_gfa_overlays(
    painter: &Painter,
    viewport: Rect,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    cache: Option<&mut RenderCache>,
) {
    if selected_path.is_none() && selected_walk.is_none() && !show_containments {
        return;
    }
    let mut temporary = OverlayCache::default();
    let (overlay, generation) = match cache {
        Some(cache) if cache.is_compatible(graph, layout) => {
            let generation = cache.generation;
            (&mut cache.overlay, generation)
        }
        _ => (&mut temporary, 0),
    };
    overlay.update(
        gfa,
        graph,
        layout,
        selected_path,
        selected_walk,
        show_containments,
        generation,
    );
    let overlay = &*overlay;
    let to_screen = params.to_screen(viewport);
    let feather = 1.0 / painter.pixels_per_point().max(0.1);
    let view = params.view_bounds(viewport, 12.0);
    let mut mesh = MeshBuilder::new(feather, viewport);

    if show_containments {
        let color = CONTAINMENT_COLOR.gamma_multiply(0.85);
        for containment in &overlay.containments {
            if mesh.remaining_vertices() < 8 {
                break;
            }
            let a = layout.point_at_fraction(containment.container as usize, containment.fraction);
            let b = overlay::entry(
                layout,
                overlay::Step {
                    node: containment.contained,
                    reverse: containment.strand == Strand::Reverse,
                    jump_next: false,
                    gap_before: false,
                },
            );
            let bounds = [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[0].max(b[0]),
                a[1].max(b[1]),
            ];
            if !intersects(&bounds, &view) {
                continue;
            }
            let (a, b) = (to_screen(a), to_screen(b));
            mesh.dashed_line(a, b, 1.5, color, 2.0, 4.0);
            mesh.dot(a, 2.5, CONTAINMENT_COLOR);
        }
    }

    for (track, color, width) in [
        (&overlay.path, PATH_COLOR, 5.0),
        (&overlay.walk, WALK_COLOR, 4.0),
    ] {
        draw_track(
            &mut mesh, layout, params, &view, track, color, width, to_screen,
        );
    }
    if !mesh.is_empty() {
        painter.add(egui::Shape::mesh(mesh.mesh));
    }

    draw_overlay_legend(
        painter,
        viewport,
        gfa,
        selected_path,
        selected_walk,
        show_containments,
        params,
    );
}

/// One continuous ribbon per run of consecutive visible steps; runs break at
/// jumps (drawn dashed), filtered-out steps and culled chunks.
#[allow(clippy::too_many_arguments)]
fn draw_track(
    mesh: &mut MeshBuilder,
    layout: &Layout,
    params: &RenderParams,
    view: &Bounds,
    track: &overlay::Track,
    color: Color32,
    width: f32,
    to_screen: impl Fn([f32; 2]) -> Pos2 + Copy,
) {
    let fill = color.gamma_multiply(0.9);
    let mut run: Vec<Pos2> = Vec::new();
    let mut arrows: Vec<(Pos2, Pos2)> = Vec::new();
    let mut step_points_buffer = Vec::new();
    let mut arrow_body = Vec::new();
    let flush = |mesh: &mut MeshBuilder, run: &mut Vec<Pos2>| {
        let capacity = mesh.remaining_vertices().saturating_sub(4) / 4;
        if run.len() >= 2 && capacity >= 2 {
            if run.len() > capacity {
                // Keep both ends of a long visible traversal under the
                // same geometry budget as the rest of the canvas.
                let end = *run.last().unwrap();
                let stride = (run.len() - 1).div_ceil(capacity - 1);
                let mut kept = 0;
                for index in (0..run.len() - 1).step_by(stride) {
                    run[kept] = run[index];
                    kept += 1;
                }
                run.truncate(kept);
                run.push(end);
            }
            mesh.ribbon(run, width * 0.5, fill, true, true);
        }
        run.clear();
    };
    let mut previous_end: Option<usize> = None;
    for range in track.visible_ranges(view) {
        if previous_end != Some(range.start) {
            flush(mesh, &mut run);
        }
        previous_end = Some(range.end);
        for index in range {
            let step = track.steps[index];
            if step.gap_before {
                flush(mesh, &mut run);
            }
            step_points_buffer.clear();
            step_points(layout, step, to_screen, &mut step_points_buffer);
            for &point in &step_points_buffer {
                if run
                    .last()
                    .is_none_or(|last: &Pos2| last.distance_sq(point) >= 0.25)
                {
                    run.push(point);
                }
            }
            if params.zoom > 0.2 && step_points_buffer.len() >= 2 {
                let length: f32 = step_points_buffer
                    .windows(2)
                    .map(|pair| pair[0].distance(pair[1]))
                    .sum();
                if length > width * 6.0 {
                    arrow_body.clear();
                    arrows.push(split_arrow(
                        &step_points_buffer,
                        width * 2.2,
                        &mut arrow_body,
                    ));
                }
            }
            if step.jump_next
                && let Some(&next) = track.steps.get(index + 1)
            {
                let from = *run
                    .last()
                    .unwrap_or(&to_screen(overlay::entry(layout, step)));
                flush(mesh, &mut run);
                let to = to_screen(overlay::entry(layout, next));
                mesh.dashed_line(from, to, width * 0.7, fill, 6.0, 4.0);
            }
        }
    }
    flush(mesh, &mut run);
    for (base, tip) in arrows {
        let axis = (tip - base).normalized();
        mesh.arrow_tip(base, vec2(-axis.y, axis.x), width * 1.15, tip, color);
    }
}

fn draw_overlay_legend(
    painter: &Painter,
    viewport: Rect,
    gfa: &GfaGraph,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    params: &RenderParams,
) {
    let mut entries: Vec<(Color32, String)> = Vec::new();
    if let Some(index) = selected_path
        && let Some(path) = gfa.paths.get(index)
    {
        entries.push((
            PATH_COLOR,
            format!("Path: {}", truncate_label(&path.name, 38)),
        ));
    }
    if let Some(index) = selected_walk
        && let Some(walk) = gfa.walks.get(index)
    {
        entries.push((
            WALK_COLOR,
            format!(
                "Walk: {} / h{} / {}",
                truncate_label(&walk.sample_id, 18),
                walk.haplotype_index,
                truncate_label(&walk.sequence_id, 18)
            ),
        ));
    }
    if show_containments && !gfa.containments.is_empty() {
        entries.push((
            CONTAINMENT_COLOR,
            format!("Containments: {}", gfa.containments.len()),
        ));
    }
    if entries.is_empty() {
        return;
    }

    // Stack above the colour legend, which owns the bottom-left corner.
    let bottom =
        legend_rect(viewport, params).map_or(viewport.bottom() - 10.0, |rect| rect.top() - 8.0);
    let line_height = 17.0_f32;
    let origin = Pos2::new(
        viewport.left() + 10.0,
        bottom - line_height * entries.len() as f32,
    );
    for (row, (color, label)) in entries.into_iter().enumerate() {
        let y = origin.y + row as f32 * line_height;
        painter.line_segment(
            [
                Pos2::new(origin.x, y + 7.0),
                Pos2::new(origin.x + 18.0, y + 7.0),
            ],
            Stroke::new(3.0, color),
        );
        painter.text(
            Pos2::new(origin.x + 25.0, y),
            egui::Align2::LEFT_TOP,
            label,
            FontId::proportional(11.0),
            params.canvas_foreground,
        );
    }
}

/// Description of the active colour scale, shared by the canvas legend and
/// figure export. `None` in uniform mode.
pub(crate) struct LegendSpec {
    pub(crate) title: &'static str,
    pub(crate) low: String,
    pub(crate) high: String,
    pub(crate) background: Color32,
    ramp: fn(f32, Color32) -> Color32,
}

impl LegendSpec {
    pub(crate) fn color(&self, t: f32) -> Color32 {
        (self.ramp)(t, self.background)
    }
}

fn depth_range(params: &RenderParams) -> (f32, f32) {
    let min = params.min_depth_color.max(0.1);
    (min, params.max_depth_color.max(min + 1.0))
}

fn length_range(params: &RenderParams) -> (f32, f32) {
    let min = params.min_length_color.max(1.0);
    (min, params.max_length_color.max(min + 1.0))
}

fn format_value(value: f32) -> String {
    if value >= 100.0 {
        format!("{value:.0}")
    } else if value >= 10.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.2}")
    }
}

pub(crate) fn legend_spec(params: &RenderParams) -> Option<LegendSpec> {
    let (title, low, high, ramp): (_, _, _, fn(f32, Color32) -> Color32) = match params.color_mode {
        ColorMode::Depth => {
            let (min, max) = depth_range(params);
            (
                "Depth (log scale)",
                format!("{}×", format_value(min)),
                format!("{}×", format_value(max)),
                depth_color_on,
            )
        }
        ColorMode::ReadCount => {
            let (min, max) = depth_range(params);
            (
                "Read count (log scale)",
                format_value(min),
                format_value(max),
                depth_color_on,
            )
        }
        ColorMode::Length => {
            let (min, max) = length_range(params);
            (
                "Length (log scale)",
                format_bp(min.round() as usize),
                format_bp(max.round() as usize),
                length_color_on,
            )
        }
        ColorMode::Uniform => return None,
    };
    Some(LegendSpec {
        title,
        low,
        high,
        background: params.canvas_background,
        ramp,
    })
}

const LEGEND_SIZE: Vec2 = Vec2::new(190.0, 50.0);

/// Screen rectangle of the on-canvas colour legend (bottom-left).
pub(crate) fn legend_rect(viewport: Rect, params: &RenderParams) -> Option<Rect> {
    if viewport.width() < 260.0 || viewport.height() < 160.0 {
        return None;
    }
    legend_spec(params)?;
    Some(Rect::from_min_size(
        Pos2::new(
            viewport.left() + 10.0,
            viewport.bottom() - 10.0 - LEGEND_SIZE.y,
        ),
        LEGEND_SIZE,
    ))
}

/// Compact colour legend; `missing` adds a swatch for segments without data.
pub(crate) fn draw_color_legend(
    painter: &Painter,
    viewport: Rect,
    params: &RenderParams,
    missing: bool,
) {
    let (Some(rect), Some(spec)) = (legend_rect(viewport, params), legend_spec(params)) else {
        return;
    };
    let foreground = params.canvas_foreground;
    painter.rect_filled(rect, 6.0, params.canvas_background.gamma_multiply(0.9));
    painter.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, foreground.gamma_multiply(0.25)),
        egui::StrokeKind::Inside,
    );
    let inner = rect.shrink2(vec2(10.0, 7.0));
    painter.text(
        inner.left_top(),
        egui::Align2::LEFT_TOP,
        spec.title,
        FontId::proportional(11.0),
        foreground,
    );
    if missing {
        let swatch = Rect::from_min_size(
            Pos2::new(inner.right() - 46.0, inner.top() + 2.0),
            Vec2::splat(9.0),
        );
        painter.rect_filled(swatch, 2.0, params.missing_color);
        painter.text(
            Pos2::new(swatch.right() + 4.0, inner.top()),
            egui::Align2::LEFT_TOP,
            "no data",
            FontId::proportional(10.0),
            foreground.gamma_multiply(0.8),
        );
    }
    let bar = Rect::from_min_size(
        Pos2::new(inner.left(), inner.top() + 16.0),
        vec2(inner.width(), 8.0),
    );
    let steps = 48;
    let mut mesh = egui::Mesh::default();
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        let x = egui::lerp(bar.x_range(), t);
        let color = spec.color(t);
        mesh.colored_vertex(Pos2::new(x, bar.top()), color);
        mesh.colored_vertex(Pos2::new(x, bar.bottom()), color);
        if step > 0 {
            let i = step as u32 * 2;
            mesh.add_triangle(i - 2, i - 1, i);
            mesh.add_triangle(i - 1, i + 1, i);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    for (text, align, x) in [
        (&spec.low, egui::Align2::LEFT_TOP, bar.left()),
        (&spec.high, egui::Align2::RIGHT_TOP, bar.right()),
    ] {
        painter.text(
            Pos2::new(x, bar.bottom() + 3.0),
            align,
            text,
            FontId::proportional(10.0),
            foreground.gamma_multiply(0.85),
        );
    }
}

/// Hover card with the full segment name and its values.
pub(crate) fn draw_hover_card(
    painter: &Painter,
    viewport: Rect,
    pointer: Pos2,
    node: &NodeInfo,
    params: &RenderParams,
) {
    let mut text = format!("{}\nLength  {}", node.name, format_bp(node.length));
    text.push_str(&match node.depth {
        Some(depth) => format!("\nDepth  {}×", format_value(depth as f32)),
        None => "\nDepth  —".to_string(),
    });
    text.push_str(&match node.read_count {
        Some(count) => format!("\nReads  {count}"),
        None => "\nReads  —".to_string(),
    });
    let galley = painter.layout(
        text,
        FontId::proportional(11.5),
        params.canvas_foreground,
        320.0,
    );
    let size = galley.size() + vec2(16.0, 12.0);
    let mut min = pointer + vec2(16.0, 18.0);
    if min.x + size.x > viewport.right() - 4.0 {
        min.x = pointer.x - 12.0 - size.x;
    }
    if min.y + size.y > viewport.bottom() - 4.0 {
        min.y = pointer.y - 12.0 - size.y;
    }
    let rect = Rect::from_min_size(min, size);
    painter.rect_filled(rect, 6.0, params.canvas_background.gamma_multiply(0.95));
    painter.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, params.canvas_foreground.gamma_multiply(0.35)),
        egui::StrokeKind::Inside,
    );
    painter.galley(rect.min + vec2(8.0, 6.0), galley, params.canvas_foreground);
}

/// How far outside a segment's ribbon (in screen points) a hover, click or
/// grab still picks it.
const PICK_SLOP: f32 = 6.0;

fn node_distance(points: &[[f32; 2]], screen: Pos2, to_screen: impl Fn([f32; 2]) -> Pos2) -> f32 {
    if points.len() == 1 {
        return to_screen(points[0]).distance(screen);
    }
    points
        .windows(2)
        .map(|pair| distance_to_segment(screen, to_screen(pair[0]), to_screen(pair[1])))
        .fold(f32::MAX, f32::min)
}

/// Hit-test: returns the node index under the given screen point (O(N)).
pub fn hit_test_node(
    screen: Pos2,
    viewport: Rect,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
) -> Option<usize> {
    let to_screen = params.to_screen(viewport);
    let tolerance = params.half_width() + PICK_SLOP;
    let mut best: Option<(usize, f32)> = None;
    for ni in 0..graph.nodes.len().min(layout.num_nodes()) {
        let distance = node_distance(layout.pts(ni), screen, to_screen);
        if distance <= tolerance && best.is_none_or(|(_, d)| distance < d) {
            best = Some((ni, distance));
        }
    }
    best.map(|(ni, _)| ni)
}

/// Same result as [`hit_test_node`], using the cache's spatial index.
pub fn hit_test_node_cached(
    screen: Pos2,
    viewport: Rect,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    cache: Option<&RenderCache>,
) -> Option<usize> {
    let Some(cache) = cache.filter(|cache| cache.is_compatible(graph, layout)) else {
        return hit_test_node(screen, viewport, graph, layout, params);
    };
    let to_screen = params.to_screen(viewport);
    let tolerance = params.half_width() + PICK_SLOP;
    let zoom = params.zoom.max(1e-9);
    let offset = params.pan + viewport.center().to_vec2();
    let world = [(screen.x - offset.x) / zoom, (screen.y - offset.y) / zoom];
    let radius = (tolerance + 1.0) / zoom;
    let query = [
        world[0] - radius,
        world[1] - radius,
        world[0] + radius,
        world[1] + radius,
    ];
    let mut candidates = Vec::new();
    cache.query_nodes(&query, &mut candidates);
    let mut best: Option<(usize, f32)> = None;
    for &ni in &candidates {
        let ni = ni as usize;
        if ni >= layout.num_nodes() {
            continue;
        }
        let distance = node_distance(layout.pts(ni), screen, to_screen);
        if distance <= tolerance
            && best.is_none_or(|(node, d)| distance < d || (distance == d && ni < node))
        {
            best = Some((ni, distance));
        }
    }
    best.map(|(ni, _)| ni)
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Shortest distance from point `p` to line segment `[a, b]`.
fn distance_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let ab_len_sq = ab.length_sq();
    if ab_len_sq < 1e-6 {
        return a.distance(p);
    }
    let t = ((p - a).dot(ab) / ab_len_sq).clamp(0.0, 1.0);
    (a + ab * t).distance(p)
}

fn log_position(value: f32, (min, max): (f32, f32)) -> f32 {
    ((value.max(min).ln() - min.ln()) / (max.ln() - min.ln())).clamp(0.0, 1.0)
}

fn node_color(node: &NodeInfo, params: &RenderParams) -> Color32 {
    let background = params.canvas_background;
    match params.color_mode {
        ColorMode::Depth => node.depth.map_or(params.missing_color, |depth| {
            depth_color_on(log_position(depth as f32, depth_range(params)), background)
        }),
        ColorMode::Length => length_color_on(
            log_position(node.length as f32, length_range(params)),
            background,
        ),
        ColorMode::Uniform => colormap::uniform_color_on(background),
        ColorMode::ReadCount => node.read_count.map_or(params.missing_color, |count| {
            depth_color_on(log_position(count as f32, depth_range(params)), background)
        }),
    }
}

/// Shared by on-screen rendering and publication figure export.
pub fn color_for_node(node: &NodeInfo, params: &RenderParams) -> Color32 {
    node_color(node, params)
}

pub fn format_bp(bp: usize) -> String {
    if bp >= 1_000_000 {
        format!("{:.1} Mbp", bp as f64 / 1_000_000.0)
    } else if bp >= 1_000 {
        format!("{:.1} kbp", bp as f64 / 1_000.0)
    } else {
        format!("{} bp", bp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(n: usize, visual_len: f32) -> ViewGraph {
        ViewGraph {
            nodes: (0..n)
                .map(|i| NodeInfo {
                    seg_idx: i,
                    name: Arc::from("test"),
                    length: 1000,
                    depth: None,
                    read_count: None,
                    visual_len,
                })
                .collect(),
            edges: Vec::new(),
            seg_to_node: Default::default(),
            components: Vec::new(),
        }
    }

    fn paint(graph: &ViewGraph, layout: &Layout, zoom: f32) -> egui::FullOutput {
        paint_with_cache(graph, layout, zoom, None)
    }

    fn paint_with_cache(
        graph: &ViewGraph,
        layout: &Layout,
        zoom: f32,
        cache: Option<&RenderCache>,
    ) -> egui::FullOutput {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("test"),
            ));
            let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::splat(200.0));
            let selection = Selection::default();
            let params = RenderParams {
                zoom,
                ..Default::default()
            };
            if let Some(cache) = cache {
                draw_graph_cached(
                    &painter, viewport, graph, layout, &selection, &params, cache,
                );
            } else {
                draw_graph(&painter, viewport, graph, layout, &selection, &params);
            }
        });

        // egui 0.36 requires texture deltas (typically the test font atlas)
        // to be consumed or explicitly cleared before FullOutput is dropped.
        output.textures_delta.clear();
        output
    }

    fn mesh_extent(output: &egui::FullOutput) -> f32 {
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => Some(mesh.calc_bounds()),
                _ => None,
            })
            .map(|bounds| bounds.width().max(bounds.height()))
            .fold(0.0, f32::max)
    }

    #[test]
    fn rims_are_painted_beneath_every_fill() {
        // Chains of short segments used to leave rim slivers ("whiskers")
        // where one segment's rim was painted over its neighbour's fill.
        let graph = graph(3, 100.0);
        let layout = Layout::new_with_graph(&graph);
        let output = paint(&graph, &layout, 2.0);
        let meshes: Vec<&egui::Mesh> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => Some(mesh.as_ref()),
                _ => None,
            })
            .collect();
        let fill = RenderParams::default().missing_color;
        let opaque = |mesh: &egui::Mesh| {
            mesh.vertices
                .iter()
                .map(|vertex| vertex.color)
                .filter(|color| color.a() == 255)
                .collect::<std::collections::HashSet<_>>()
        };
        assert_eq!(meshes.len(), 2, "one rim layer and one fill layer");
        assert_eq!(opaque(meshes[0]), [rim(fill)].into_iter().collect());
        assert!(opaque(meshes[1]).contains(&fill));
        assert!(!opaque(meshes[1]).contains(&rim(fill)));
    }

    #[test]
    fn dense_canvas_bounds_mesh_size_for_overlapping_ribbons_and_links() {
        let mut graph = graph(25_002, 40.0);
        for from in (0..graph.nodes.len()).step_by(2) {
            let edge = EdgeInfo {
                from,
                from_strand: Strand::Forward,
                to: from + 1,
                to_strand: Strand::Forward,
                kind: EdgeKind::Link,
            };
            graph.edges.extend([edge; 3]);
        }
        let mut layout = Layout::new_with_graph(&graph);
        for node in 0..graph.nodes.len() {
            let x = if node % 2 == 0 { -70.0 } else { 30.0 };
            let start = layout.node_pts_start[node];
            let count = layout.node_pts_count[node];
            for (index, point) in layout.positions[start..start + count]
                .iter_mut()
                .enumerate()
            {
                *point = [x + 40.0 * index as f32 / (count - 1) as f32, 0.0];
            }
        }
        let cache = RenderCache::new(&graph, &layout);
        let output = paint_with_cache(&graph, &layout, 1.0, Some(&cache));
        let mesh_sizes: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => Some(mesh.vertices.len()),
                _ => None,
            })
            .collect();
        assert_eq!(
            mesh_sizes.len(),
            3,
            "links, segment rims, and segment fills"
        );
        assert!(mesh_sizes.iter().all(|&count| count > 0 && count < 1_000));
    }

    #[test]
    fn long_contig_keeps_geometry_at_extreme_zoom() {
        let graph = graph(1, 1_000_000.0);
        let layout = Layout::new_with_graph(&graph);
        let output = paint(&graph, &layout, 0.00005);
        assert!(mesh_extent(&output) > 40.0);
    }

    #[test]
    fn overlapping_overview_dots_are_bounded() {
        let graph = graph(1000, 1.0);
        let mut layout = Layout::new_with_graph(&graph);
        layout.positions.fill([0.0, 0.0]);
        let output = paint(&graph, &layout, 0.01);
        let vertices: usize = output
            .shapes
            .iter()
            .map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => mesh.vertices.len(),
                _ => 0,
            })
            .sum();
        assert!(vertices < 40, "{vertices}");
    }

    #[test]
    fn near_overview_serves_views_up_to_four_times_closer_than_fit() {
        let (graph, layout) = random_layout(120_000, 11);
        let cache = RenderCache::new(&graph, &layout);
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let w = cache.world_bounds;
        let fit = (1280.0 * 0.85 / (w[2] - w[0])).min(720.0 * 0.85 / (w[3] - w[1]));
        let pick = |factor: f32| {
            overview_representatives(&cache, viewport, fit * factor, graph.nodes.len())
                .map(|(nodes, edges)| (nodes.len(), edges.len()))
        };
        let fitted = (cache.overview_nodes.len(), cache.overview_edges.len());
        let near = (cache.near_nodes.len(), cache.near_edges.len());
        assert!(near.0 >= fitted.0 && near.1 > fitted.1);
        assert_eq!(pick(1.0), Some(fitted));
        assert_eq!(pick(2.0), Some(near));
        assert_eq!(pick(4.0), Some(near));
        assert_eq!(pick(8.0), None);
        assert!(
            overview_representatives(&cache, viewport, fit * 2.0, 50_000).is_none(),
            "small graphs always draw every visible item"
        );
    }

    #[test]
    fn overview_edges_keep_longest_and_spatially_distinct_links() {
        let bounds = [
            [45.0, 50.0, 55.0, 50.0],
            [40.0, 50.0, 60.0, 50.0],
            [45.0, 60.0, 55.0, 60.0],
            [50.0, 45.0, 50.0, 55.0],
        ];
        assert_eq!(
            overview_edge_representatives(&bounds, [0.0, 0.0, 100.0, 100.0], 1),
            vec![1, 2, 3]
        );
    }

    fn random_layout(n: usize, seed: u64) -> (ViewGraph, Layout) {
        let mut graph = graph(n, 60.0);
        for i in 1..n {
            graph.edges.push(EdgeInfo {
                from: i - 1,
                from_strand: Strand::Forward,
                to: i,
                to_strand: if i % 3 == 0 {
                    Strand::Reverse
                } else {
                    Strand::Forward
                },
                kind: if i % 7 == 0 {
                    EdgeKind::Jump {
                        distance: None,
                        shortcut: false,
                    }
                } else {
                    EdgeKind::Link
                },
            });
        }
        let mut layout = Layout::new_with_graph(&graph);
        let mut state = seed;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1u64 << 24) as f32
        };
        for node in 0..n {
            let (x, y) = (next() * 4000.0 - 2000.0, next() * 3000.0 - 1500.0);
            let angle = next() * std::f32::consts::TAU;
            let start = layout.node_pts_start[node];
            for k in 0..layout.node_pts_count[node] {
                layout.positions[start + k] = [
                    x + angle.cos() * 15.0 * k as f32,
                    y + angle.sin() * 15.0 * k as f32,
                ];
            }
        }
        (graph, layout)
    }

    #[test]
    fn grid_culling_matches_brute_force_visible_set() {
        let (graph, layout) = random_layout(3000, 0x1234_5678_9abc_def1);
        let cache = RenderCache::new(&graph, &layout);
        let selection = Selection::default();
        for (zoom, pan) in [
            (0.1, Vec2::ZERO),
            (1.0, Vec2::new(300.0, -200.0)),
            (4.0, Vec2::new(-2500.0, 1800.0)),
            (0.5, Vec2::new(900.0, 400.0)),
        ] {
            let params = RenderParams {
                zoom,
                pan,
                ..Default::default()
            };
            let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
            let view = params.view_bounds(viewport, 12.0);
            let (mut cached, mut scanned) = (Vec::new(), Vec::new());
            collect_nodes(
                Some(&cache),
                &graph,
                &layout,
                &selection,
                &view,
                None,
                &mut cached,
            );
            collect_nodes(None, &graph, &layout, &selection, &view, None, &mut scanned);
            assert_eq!(cached, scanned);
            cached.clear();
            scanned.clear();
            collect_edges(
                Some(&cache),
                &graph,
                &layout,
                &selection,
                &view,
                None,
                &mut cached,
            );
            collect_edges(None, &graph, &layout, &selection, &view, None, &mut scanned);
            assert_eq!(cached, scanned);
        }
    }

    #[test]
    fn incremental_updates_keep_culling_exact() {
        let (graph, mut layout) = random_layout(2000, 0xfeed_beef_1234_5678);
        let mut cache = RenderCache::new(&graph, &layout);
        let moved: Vec<usize> = (100..160).collect();
        for &node in &moved {
            let start = layout.node_pts_start[node];
            for k in 0..layout.node_pts_count[node] {
                layout.positions[start + k][0] += 1800.0;
            }
        }
        cache.update_nodes(&graph, &layout, &moved);
        let selection = Selection::default();
        let view = [-500.0, -500.0, 900.0, 700.0];
        let (mut cached, mut scanned) = (Vec::new(), Vec::new());
        collect_nodes(
            Some(&cache),
            &graph,
            &layout,
            &selection,
            &view,
            None,
            &mut cached,
        );
        collect_nodes(None, &graph, &layout, &selection, &view, None, &mut scanned);
        assert_eq!(cached, scanned);
        cached.clear();
        scanned.clear();
        collect_edges(
            Some(&cache),
            &graph,
            &layout,
            &selection,
            &view,
            None,
            &mut cached,
        );
        collect_edges(None, &graph, &layout, &selection, &view, None, &mut scanned);
        assert_eq!(cached, scanned);
    }

    #[test]
    fn cached_hit_test_matches_brute_force() {
        let (graph, layout) = random_layout(1500, 0x0bad_cafe_dead_beef);
        let cache = RenderCache::new(&graph, &layout);
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let mut state = 99u32;
        for zoom in [0.05, 0.4, 1.0, 3.0] {
            let params = RenderParams {
                zoom,
                ..Default::default()
            };
            let mut hits = 0;
            for _ in 0..500 {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let x = (state >> 8) as f32 / (1u32 << 24) as f32 * 1280.0;
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let y = (state >> 8) as f32 / (1u32 << 24) as f32 * 720.0;
                let point = Pos2::new(x, y);
                let brute = hit_test_node(point, viewport, &graph, &layout, &params);
                let fast =
                    hit_test_node_cached(point, viewport, &graph, &layout, &params, Some(&cache));
                assert_eq!(brute, fast);
                hits += usize::from(brute.is_some());
            }
            assert!(hits > 0 || zoom < 0.1);
        }
    }

    #[test]
    fn cached_canvas_matches_uncached_geometry_at_detail_zoom() {
        let (graph, layout) = random_layout(400, 42);
        let cache = RenderCache::new(&graph, &layout);
        for zoom in [0.3, 1.0, 2.5] {
            let uncached = paint(&graph, &layout, zoom);
            let cached = paint_with_cache(&graph, &layout, zoom, Some(&cache));
            assert_eq!(cached.shapes, uncached.shapes);
        }
    }

    #[test]
    fn legend_spec_reports_effective_range() {
        let params = RenderParams {
            min_depth_color: 0.0,
            max_depth_color: 50.0,
            ..Default::default()
        };
        let spec = legend_spec(&params).unwrap();
        assert_eq!((spec.low.as_str(), spec.high.as_str()), ("0.10×", "50.0×"));
        assert!(spec.title.contains("log"));
        let uniform = RenderParams {
            color_mode: ColorMode::Uniform,
            ..Default::default()
        };
        assert!(legend_spec(&uniform).is_none());
    }
}
