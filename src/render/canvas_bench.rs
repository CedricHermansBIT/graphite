//! Opt-in canvas frame benchmark (ignored by default).
//!
//! GRAPHITE_CANVAS_BENCH=a.gfa,b.gfa cargo test --release --bin graphite \
//!     canvas_bench -- --ignored --nocapture
//! Measures `draw_graph_cached` (+ path overlay when the graph has paths) plus
//! egui tessellation at a fitted overview and at zoom 1.0, like the paper's
//! canvas instrumentation patch.

use egui::{Context, LayerId, Order, Pos2, Rect, Vec2};
use web_time::Instant;

use super::*;
use crate::filter::FilterParams;

const WARMUP_FRAMES: usize = 10;
const VIEWPORT: Vec2 = Vec2::new(1280.0, 720.0);

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

#[allow(clippy::too_many_arguments)]
fn measure_view(
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    cache: &mut RenderCache,
    frames: usize,
    zoom: f32,
    center: [f32; 2],
    path: Option<usize>,
) -> (f64, f64, usize) {
    let viewport = Rect::from_min_size(Pos2::ZERO, VIEWPORT);
    let ctx = Context::default();
    let selection = Selection::default();
    let mut timings = Vec::with_capacity(frames);
    let mut shapes = Vec::with_capacity(frames);
    for frame in 0..WARMUP_FRAMES + frames {
        let phase = frame as f32 / (WARMUP_FRAMES + frames - 1).max(1) as f32;
        let pan_x = 240.0 * (2.0 * std::f32::consts::PI * phase).sin();
        let params = RenderParams {
            zoom,
            pan: Vec2::new(-center[0] * zoom + pan_x, -center[1] * zoom),
            dim_base: path.is_some(),
            ..Default::default()
        };
        let start = Instant::now();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui
                .ctx()
                .layer_painter(LayerId::new(Order::Middle, egui::Id::new("graph")));
            draw_graph_cached(
                &painter, viewport, graph, layout, &selection, &params, cache,
            );
            if path.is_some() {
                draw_gfa_overlays(
                    &painter,
                    viewport,
                    gfa,
                    graph,
                    layout,
                    &params,
                    path,
                    None,
                    false,
                    Some(&mut *cache),
                );
            }
        });
        let shape_count = output.shapes.len();
        let primitives =
            ctx.tessellate(std::mem::take(&mut output.shapes), output.pixels_per_point);
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        drop(primitives);
        output.textures_delta.clear();
        if frame >= WARMUP_FRAMES {
            timings.push(elapsed);
            shapes.push(shape_count);
        }
    }
    let mut p95 = timings.clone();
    p95.sort_by(f64::total_cmp);
    let p95 = p95[((p95.len() as f64 * 0.95).ceil() as usize).saturating_sub(1)];
    shapes.sort_unstable();
    (median(&mut timings), p95, shapes[shapes.len() / 2])
}

#[test]
#[ignore = "manual benchmark; set GRAPHITE_CANVAS_BENCH"]
fn canvas_bench() {
    let Ok(files) = std::env::var("GRAPHITE_CANVAS_BENCH") else {
        return;
    };
    let frames = std::env::var("GRAPHITE_CANVAS_FRAMES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    for file in files.split(',').filter(|file| !file.is_empty()) {
        let gfa = crate::gfa::parse_gfa(file).unwrap();
        let graph = ViewGraph::from_gfa(&gfa, &FilterParams::default());
        let layout = Layout::try_new_with_graph_backend(
            &graph,
            crate::layout::LayoutBackend::Rust,
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        let build = Instant::now();
        let mut cache = RenderCache::new(&graph, &layout);
        let cache_ms = build.elapsed().as_secs_f64() * 1000.0;
        let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
        let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for &[x, y] in &layout.positions {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        let center = [(min_x + max_x) * 0.5, (min_y + max_y) * 0.5];
        let fit = (VIEWPORT.x * 0.85 / (max_x - min_x).max(1.0))
            .min(VIEWPORT.y * 0.85 / (max_y - min_y).max(1.0))
            .clamp(0.00001, 1000.0);
        let detail = layout.center(graph.node_count() / 2);
        // The longest path, when present, is drawn as an overlay.
        let path = (0..gfa.paths.len()).max_by_key(|&index| gfa.paths[index].steps.len());
        for (label, zoom, at) in [("overview", fit, center), ("detail", 1.0, detail)] {
            let (median_ms, p95_ms, shapes) =
                measure_view(&gfa, &graph, &layout, &mut cache, frames, zoom, at, path);
            println!(
                "{{\"file\":\"{file}\",\"segments\":{},\"view\":\"{label}\",\"path_steps\":{},\"zoom\":{zoom},\"cache_build_ms\":{cache_ms:.2},\"median_ms\":{median_ms:.3},\"p95_ms\":{p95_ms:.3},\"shapes\":{shapes}}}",
                graph.node_count(),
                path.map_or(0, |index| gfa.paths[index].steps.len()),
            );
        }
    }
}
