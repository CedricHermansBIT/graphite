//! Opt-in canvas benchmarks (ignored by default).
//!
//! GRAPHITE_CANVAS_BENCH=a.gfa,b.gfa cargo test --release --bin graphite \
//!     canvas_bench -- --ignored --nocapture
//! Measures `draw_graph_cached` (+ path overlay when the graph has paths) plus
//! egui tessellation at a fitted overview and at zoom 1.0, like the paper's
//! canvas instrumentation patch. `interaction_bench` sweeps zoom levels and
//! times a segment drag on one large graph; `snapshot_bench` writes PNGs of
//! cached and uncached frames (and of a long drag) for visual comparison.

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

/// Interaction profile for one large graph: zoom sweep and segment drag.
/// GRAPHITE_INTERACTION_BENCH=file.gfa cargo test --release --bin graphite \
///     interaction_bench -- --ignored --nocapture
#[test]
#[ignore = "manual benchmark; set GRAPHITE_INTERACTION_BENCH"]
fn interaction_bench() {
    let Ok(file) = std::env::var("GRAPHITE_INTERACTION_BENCH") else {
        return;
    };
    let t = Instant::now();
    let gfa = crate::gfa::parse_gfa(&file).unwrap();
    let graph = ViewGraph::from_gfa(&gfa, &FilterParams::default());
    let layout = Layout::try_new_with_graph_backend(
        &graph,
        crate::layout::LayoutBackend::Rust,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    println!("load+layout {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    let mut sizes: Vec<usize> = graph.components.iter().map(|c| c.nodes.len()).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    println!(
        "segments {} edges {} points {} components {} largest {:?}",
        graph.node_count(),
        graph.edges.len(),
        layout.positions.len(),
        sizes.len(),
        &sizes[..sizes.len().min(5)]
    );
    let build = Instant::now();
    let mut cache = RenderCache::new(&graph, &layout);
    println!(
        "cache build {:.1} ms",
        build.elapsed().as_secs_f64() * 1000.0
    );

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
        .min(VIEWPORT.y * 0.85 / (max_y - min_y).max(1.0));
    let largest = graph
        .components
        .iter()
        .max_by_key(|c| c.nodes.len())
        .unwrap();
    let dense = layout.center(largest.nodes[largest.nodes.len() / 2]);
    for (label, at) in [("center", center), ("dense", dense)] {
        for factor in [
            1.0, 1.2, 1.5, 2.0, 3.0, 4.0, 4.5, 6.0, 8.0, 16.0, 32.0, 64.0,
        ] {
            let zoom = fit * factor;
            let (median_ms, p95_ms, shapes) =
                measure_view(&gfa, &graph, &layout, &mut cache, 8, zoom, at, None);
            println!(
                "{label} zoom {zoom:.6} ({factor}x fit): median {median_ms:.1} ms p95 {p95_ms:.1} ms shapes {shapes}"
            );
        }
    }

    // Drag a segment in the largest component.
    let node = largest.nodes[largest.nodes.len() / 2];
    let pi = layout.node_pts_start[node];
    let mut preview = layout.clone();
    let origin = preview.positions[pi];
    for step in 0..4 {
        let target = [origin[0] + 10.0 * (step + 1) as f32, origin[1]];
        let t = Instant::now();
        preview.drag_preview_to(target, pi);
        println!(
            "drag_preview_to #{step}: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
    let nodes = preview.drag_nodes(pi).unwrap().clone();
    println!("drag region: {} nodes", nodes.len());
    for step in 0..2 {
        let t = Instant::now();
        cache.update_nodes(&graph, &preview, &nodes);
        println!(
            "update_nodes #{step}: {:.1} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
    let params = RenderParams {
        zoom: 1.0,
        pan: Vec2::new(-origin[0], -origin[1]),
        ..Default::default()
    };
    let viewport = Rect::from_min_size(Pos2::ZERO, VIEWPORT);
    let t = Instant::now();
    let hit = hit_test_node_cached(
        viewport.center(),
        viewport,
        &graph,
        &preview,
        &params,
        Some(&cache),
    );
    println!(
        "hit test after drag {:.2} ms -> {hit:?}",
        t.elapsed().as_secs_f64() * 1000.0
    );
}

/// Rasterise the meshes of one frame (text is skipped) for visual checks.
fn rasterise(shapes: &[egui::epaint::ClippedShape], background: egui::Color32, path: &str) {
    let (width, height) = (VIEWPORT.x as usize, VIEWPORT.y as usize);
    let bg = [
        background.r() as f32,
        background.g() as f32,
        background.b() as f32,
    ];
    let mut pixels = vec![bg; width * height];
    for clipped in shapes {
        let egui::Shape::Mesh(mesh) = &clipped.shape else {
            continue;
        };
        for triangle in mesh.indices.as_chunks::<3>().0 {
            let v = [0, 1, 2].map(|k| &mesh.vertices[triangle[k] as usize]);
            let (a, b, c) = (v[0].pos, v[1].pos, v[2].pos);
            let area = (b.x - a.x) * (c.y - a.y) - (c.x - a.x) * (b.y - a.y);
            if area.abs() < 1e-9 {
                continue;
            }
            let x0 = a.x.min(b.x).min(c.x).floor().max(0.0) as usize;
            let y0 = a.y.min(b.y).min(c.y).floor().max(0.0) as usize;
            let x1 = (a.x.max(b.x).max(c.x).ceil() as usize).min(width);
            let y1 = (a.y.max(b.y).max(c.y).ceil() as usize).min(height);
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = egui::pos2(x as f32 + 0.5, y as f32 + 0.5);
                    let w0 = ((b.x - p.x) * (c.y - p.y) - (c.x - p.x) * (b.y - p.y)) / area;
                    let w1 = ((c.x - p.x) * (a.y - p.y) - (a.x - p.x) * (c.y - p.y)) / area;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                        continue;
                    }
                    let channel = |k: usize| {
                        w0 * v[0].color.to_array()[k] as f32
                            + w1 * v[1].color.to_array()[k] as f32
                            + w2 * v[2].color.to_array()[k] as f32
                    };
                    let alpha = channel(3) / 255.0;
                    let out = &mut pixels[y * width + x];
                    for (k, value) in out.iter_mut().enumerate() {
                        *value = channel(k) + *value * (1.0 - alpha);
                    }
                }
            }
        }
    }
    let bytes: Vec<u8> = pixels
        .iter()
        .flat_map(|p| p.map(|value| value.clamp(0.0, 255.0) as u8))
        .collect();
    image::save_buffer(
        path,
        &bytes,
        width as u32,
        height as u32,
        image::ColorType::Rgb8,
    )
    .unwrap();
}

/// GRAPHITE_SNAPSHOT_BENCH=file.gfa GRAPHITE_SNAPSHOT_DIR=out cargo test --release \
///     --bin graphite snapshot_bench -- --ignored --nocapture
#[test]
#[ignore = "manual visual check; set GRAPHITE_SNAPSHOT_BENCH"]
fn snapshot_bench() {
    let Ok(file) = std::env::var("GRAPHITE_SNAPSHOT_BENCH") else {
        return;
    };
    let dir = std::env::var("GRAPHITE_SNAPSHOT_DIR").unwrap_or_else(|_| ".".into());
    let gfa = crate::gfa::parse_gfa(&file).unwrap();
    let graph = ViewGraph::from_gfa(&gfa, &FilterParams::default());
    let layout = Layout::try_new_with_graph_backend(
        &graph,
        crate::layout::LayoutBackend::Rust,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    let cache = RenderCache::new(&graph, &layout);
    let w = cache.world_bounds;
    let fit = (VIEWPORT.x * 0.85 / (w[2] - w[0])).min(VIEWPORT.y * 0.85 / (w[3] - w[1]));
    let largest = graph
        .components
        .iter()
        .max_by_key(|c| c.nodes.len())
        .unwrap();
    let dense = layout.center(largest.nodes[largest.nodes.len() / 2]);
    let viewport = Rect::from_min_size(Pos2::ZERO, VIEWPORT);
    let selection = Selection::default();
    for factor in [1.5_f32, 3.0, 6.0] {
        let zoom = fit * factor;
        let params = RenderParams {
            zoom,
            pan: Vec2::new(-dense[0] * zoom, -dense[1] * zoom),
            ..Default::default()
        };
        for (label, cached) in [("new", true), ("full", false)] {
            let ctx = Context::default();
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let painter = ui
                    .ctx()
                    .layer_painter(LayerId::new(Order::Middle, egui::Id::new("graph")));
                if cached {
                    draw_graph_cached(
                        &painter, viewport, &graph, &layout, &selection, &params, &cache,
                    );
                } else {
                    draw_graph(&painter, viewport, &graph, &layout, &selection, &params);
                }
            });
            let path = format!("{dir}/zoom{factor}x_{label}.png");
            rasterise(&output.shapes, params.canvas_background, &path);
            println!("{path}");
        }
    }

    // A long drag in the largest component, in 20 pointer steps.
    let node = largest.nodes[largest.nodes.len() / 2];
    let pi = layout.node_pts_start[node] + layout.node_pts_count[node] / 2;
    let mut dragged = layout.clone();
    let mut drag_cache = RenderCache::new(&graph, &dragged);
    let zoom = fit * 24.0;
    let origin = layout.positions[pi];
    let params = RenderParams {
        zoom,
        pan: Vec2::new(-origin[0] * zoom, -origin[1] * zoom),
        ..Default::default()
    };
    let render = |layout: &Layout, cache: &RenderCache, name: &str| {
        let ctx = Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let painter = ui
                .ctx()
                .layer_painter(LayerId::new(Order::Middle, egui::Id::new("graph")));
            draw_graph_cached(
                &painter, viewport, &graph, layout, &selection, &params, cache,
            );
        });
        let path = format!("{dir}/{name}.png");
        rasterise(&output.shapes, params.canvas_background, &path);
        println!("{path}");
    };
    render(&dragged, &drag_cache, "drag_before");
    for step in 1..=20 {
        let t = step as f32 / 20.0;
        let target = [origin[0] + 260.0 / zoom * t, origin[1] - 180.0 / zoom * t];
        dragged.drag_preview_to(target, pi);
        let nodes = dragged.drag_nodes(pi).unwrap().clone();
        drag_cache.update_nodes(&graph, &dragged, &nodes);
    }
    render(&dragged, &drag_cache, "drag_after");
}
