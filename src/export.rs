//! Export functions: FASTA sequences, CSV stats, etc.

use ab_glyph::{Font, FontRef, ScaleFont};
use anyhow::Result;
use egui::Color32;
use image::{ImageBuffer, Rgba};
use std::io::Write;
#[cfg(not(target_arch = "wasm32"))]
use std::{fs::File, io::BufWriter, path::Path};

use crate::gfa::{GfaGraph, GfaVersion};
use crate::graph::{EdgeKind, ViewGraph};
use crate::layout::Layout;
use crate::render::{
    LabelPlacer, MAX_LABEL_CHARS, RenderParams, color_for_node, legend_spec, truncate_label,
};
use crate::selection::Selection;

/// Export selected node sequences to a FASTA file.
#[cfg(not(target_arch = "wasm32"))]
pub fn export_fasta(
    path: &Path,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    selection: &Selection,
) -> Result<()> {
    let mut nodes: Vec<_> = selection.nodes.iter().copied().collect();
    nodes.sort_unstable();
    atomic_write(path, |file| {
        let mut writer = BufWriter::new(file);
        for ni in nodes {
            let Some(node) = graph.nodes.get(ni) else {
                continue;
            };
            let seg = &gfa.segments[node.seg_idx];
            let seq = seg.sequence(&gfa.mmap);
            if seq.is_empty() {
                continue;
            }
            writeln!(writer, ">{} len={}", node.name, node.length)?;
            for chunk in seq.chunks(80) {
                writer.write_all(chunk)?;
                writeln!(writer)?;
            }
        }
        writer.flush()?;
        Ok(())
    })
}

/// Export statistics for all (or selected) segments to CSV.
#[cfg(not(target_arch = "wasm32"))]
pub fn export_csv(
    path: &Path,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    selection: &Selection,
) -> Result<()> {
    let mut indices: Vec<_> = if selection.is_empty() {
        (0..graph.nodes.len()).collect()
    } else {
        selection.nodes.iter().copied().collect()
    };
    indices.sort_unstable();
    atomic_write(path, |file| {
        let mut writer = csv::Writer::from_writer(file);
        writer.write_record(["name", "length", "depth", "read_count"])?;
        for ni in indices {
            let Some(node) = graph.nodes.get(ni) else {
                continue;
            };
            let seg = &gfa.segments[node.seg_idx];
            writer.write_record([
                node.name.to_string(),
                node.length.to_string(),
                seg.depth
                    .map_or_else(String::new, |depth| format!("{depth:.2}")),
                seg.read_count
                    .map_or_else(String::new, |count| count.to_string()),
            ])?;
        }
        writer.flush()?;
        Ok(())
    })
}

#[cfg(target_arch = "wasm32")]
pub fn generate_fasta(gfa: &GfaGraph, graph: &ViewGraph, selection: &Selection) -> Vec<u8> {
    let mut nodes: Vec<_> = selection.nodes.iter().copied().collect();
    nodes.sort_unstable();
    let mut output = Vec::new();
    for ni in nodes {
        let Some(node) = graph.nodes.get(ni) else {
            continue;
        };
        let seg = &gfa.segments[node.seg_idx];
        let seq = seg.sequence(&gfa.mmap);
        if seq.is_empty() {
            continue;
        }
        writeln!(output, ">{} len={}", node.name, node.length).unwrap();
        for chunk in seq.chunks(80) {
            output.extend_from_slice(chunk);
            output.push(b'\n');
        }
    }
    output
}

#[cfg(target_arch = "wasm32")]
pub fn generate_csv(gfa: &GfaGraph, graph: &ViewGraph, selection: &Selection) -> Result<Vec<u8>> {
    let mut indices: Vec<_> = if selection.is_empty() {
        (0..graph.nodes.len()).collect()
    } else {
        selection.nodes.iter().copied().collect()
    };
    indices.sort_unstable();
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(["name", "length", "depth", "read_count"])?;
    for ni in indices {
        let Some(node) = graph.nodes.get(ni) else {
            continue;
        };
        let seg = &gfa.segments[node.seg_idx];
        writer.write_record([
            node.name.to_string(),
            node.length.to_string(),
            seg.depth.map_or_else(String::new, |d| format!("{d:.2}")),
            seg.read_count.map_or_else(String::new, |n| n.to_string()),
        ])?;
    }
    writer.flush()?;
    Ok(writer.into_inner()?)
}

/// Copy all selected embedded sequences as FASTA records to the clipboard.
pub fn copy_sequence_to_clipboard(
    gfa: &GfaGraph,
    graph: &ViewGraph,
    selection: &Selection,
) -> Option<String> {
    let mut nodes: Vec<_> = selection.nodes.iter().copied().collect();
    nodes.sort_unstable();
    let mut fasta = String::new();
    for ni in nodes {
        let Some(node) = graph.nodes.get(ni) else {
            continue;
        };
        let Some(seg) = gfa.segments.get(node.seg_idx) else {
            continue;
        };
        let sequence = seg.sequence(&gfa.mmap);
        if sequence.is_empty() {
            continue;
        }
        fasta.push('>');
        fasta.push_str(&node.name);
        fasta.push('\n');
        fasta.push_str(&String::from_utf8_lossy(sequence));
        fasta.push('\n');
    }
    (!fasta.is_empty()).then_some(fasta)
}

/// Output size and optional world-space crop: [min_x, min_y, max_x, max_y].
#[derive(Clone, Debug)]
pub struct FigureOptions {
    pub width: u32,
    pub height: u32,
    pub world_bounds: Option<[f32; 4]>,
}

impl Default for FigureOptions {
    fn default() -> Self {
        Self {
            width: 2400,
            height: 1600,
            world_bounds: None,
        }
    }
}

impl FigureOptions {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (64..=16_384).contains(&self.width) && (64..=16_384).contains(&self.height),
            "Figure dimensions must be between 64 and 16384 pixels"
        );
        anyhow::ensure!(
            u64::from(self.width) * u64::from(self.height) <= 64_000_000,
            "Figure dimensions must not exceed 64 million pixels"
        );
        if let Some([min_x, min_y, max_x, max_y]) = self.world_bounds {
            anyhow::ensure!(
                [min_x, min_y, max_x, max_y].iter().all(|v| v.is_finite())
                    && max_x > min_x
                    && max_y > min_y
                    && (max_x - min_x).is_finite()
                    && (max_y - min_y).is_finite(),
                "Figure bounds must be finite and have positive width and height"
            );
        }
        Ok(())
    }
}

/// Write alongside the destination, then replace it only after a successful write.
/// In particular, an error cannot leave an existing export truncated.
#[cfg(not(target_arch = "wasm32"))]
fn atomic_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    write(temporary.as_file_mut())?;
    temporary.as_file_mut().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Export the current graph view as a self-contained SVG figure.
///
/// This base variant is used by the benchmark runner and intentionally omits
/// interactive metadata overlays.
#[cfg(not(target_arch = "wasm32"))]
pub fn export_svg(
    path: &Path,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
) -> Result<()> {
    export_svg_impl(
        path,
        None,
        graph,
        layout,
        params,
        None,
        None,
        false,
        &FigureOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
#[cfg(not(target_arch = "wasm32"))]
pub fn export_svg_with_options(
    path: &Path,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<()> {
    export_svg_impl(
        path,
        Some(gfa),
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn export_svg_impl(
    path: &Path,
    gfa: Option<&GfaGraph>,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<()> {
    let output = render_svg_impl(
        gfa,
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )?;
    atomic_write(path, |file| {
        file.write_all(output.as_bytes())?;
        Ok(())
    })
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
pub fn generate_svg_with_options(
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<Vec<u8>> {
    Ok(render_svg_impl(
        Some(gfa),
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )?
    .into_bytes())
}

#[allow(clippy::too_many_arguments)]
fn render_svg_impl(
    gfa: Option<&GfaGraph>,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<String> {
    let figure = FigureTransform::new(layout, options)?;
    let mut output = String::new();
    output.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\">\n",
        figure.width, figure.height, figure.width, figure.height
    ));
    output.push_str(&format!(
        "<rect width=\"100%\" height=\"100%\" fill=\"{}\"/>\n",
        svg_color(params.canvas_background, 255)
    ));

    output.push_str(&format!(
        "<defs><clipPath id=\"figure-crop\"><rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\"/></clipPath></defs>\n<g clip-path=\"url(#figure-crop)\">\n",
        figure.clip[0], figure.clip[1], figure.clip[2] - figure.clip[0], figure.clip[3] - figure.clip[1]
    ));
    let node_width = node_width(params);

    for edge in &graph.edges {
        if edge.from >= layout.num_nodes() || edge.to >= layout.num_nodes() {
            continue;
        }
        let a = figure.point(match edge.from_strand {
            crate::gfa::Strand::Forward => layout.end(edge.from),
            crate::gfa::Strand::Reverse => layout.start(edge.from),
        });
        let b = figure.point(match edge.to_strand {
            crate::gfa::Strand::Forward => layout.start(edge.to),
            crate::gfa::Strand::Reverse => layout.end(edge.to),
        });
        let dash = if matches!(edge.kind, EdgeKind::Jump { .. }) {
            " stroke-dasharray=\"8 6\""
        } else {
            ""
        };
        output.push_str(&format!(
            "<line x1=\"{:.2}\" y1=\"{:.2}\" x2=\"{:.2}\" y2=\"{:.2}\" stroke=\"{}\" stroke-opacity=\"{:.3}\" stroke-width=\"1.2\"{dash}/>\n",
            a.0, a.1, b.0, b.1, svg_color(params.canvas_foreground, 255), params.edge_opacity
        ));
    }

    for (index, node) in graph.nodes.iter().enumerate() {
        if index >= layout.num_nodes() {
            continue;
        }
        let points = layout.pts(index);
        let color = color_for_node(node, params);
        output
            .push_str("<polyline fill=\"none\" stroke-linecap=\"round\" stroke-linejoin=\"round\"");
        output.push_str(&format!(
            " stroke=\"{}\" stroke-width=\"{node_width:.1}\" points=\"",
            svg_color(color, 255)
        ));
        for &point in points {
            let (x, y) = figure.point(point);
            output.push_str(&format!("{x:.2},{y:.2} "));
        }
        output.push_str("\"/>\n");
        if points.len() >= 2 {
            append_svg_arrow(
                &mut output,
                figure.point(points[points.len() - 2]),
                figure.point(points[points.len() - 1]),
                node_width,
                &svg_color(color, 255),
            );
        } else if let Some(&point) = points.first() {
            let (x, y) = figure.point(point);
            output.push_str(&format!(
                "<circle cx=\"{x:.2}\" cy=\"{y:.2}\" r=\"{:.2}\" fill=\"{}\"/>\n",
                node_width * 0.5,
                svg_color(color, 255)
            ));
        }
    }

    if let Some(gfa) = gfa {
        append_svg_overlays(
            &mut output,
            &figure,
            gfa,
            graph,
            layout,
            selected_path,
            selected_walk,
            show_containments,
        );
    }

    let definitions = egui::FontDefinitions::default();
    let font = figure_font(&definitions)?;
    let legend = figure_legend(graph, params, &figure);
    for label in place_figure_labels(graph, layout, params, &figure, &font, legend.as_ref()) {
        output.push_str(&format!(
            "<rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" rx=\"3\" fill=\"{}\" fill-opacity=\"0.8\"/>\n<text x=\"{:.2}\" y=\"{:.2}\" text-anchor=\"middle\" dominant-baseline=\"central\" font-family=\"sans-serif\" font-size=\"{:.1}\" fill=\"{}\">{}</text>\n",
            label.rect.min.x,
            label.rect.min.y,
            label.rect.width(),
            label.rect.height(),
            svg_color(params.canvas_background, 255),
            label.rect.center().x,
            label.rect.center().y,
            label.size,
            svg_color(params.canvas_foreground, 255),
            escape_xml(&label.text)
        ));
    }
    output.push_str("</g>\n");
    if let Some(legend) = &legend {
        append_svg_legend(&mut output, legend, params);
    }
    output.push_str("</svg>\n");
    Ok(output)
}

/// Export the current graph view as a PNG figure.
///
/// This base variant is used by the benchmark runner and omits interactive
/// metadata overlays.
#[cfg(not(target_arch = "wasm32"))]
pub fn export_png(
    path: &Path,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
) -> Result<()> {
    export_png_impl(
        path,
        None,
        graph,
        layout,
        params,
        None,
        None,
        false,
        &FigureOptions::default(),
    )
}

/// Export the current interactive view, including active GFA metadata overlays.
#[allow(clippy::too_many_arguments)]
#[cfg(not(target_arch = "wasm32"))]
pub fn export_png_with_options(
    path: &Path,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<()> {
    export_png_impl(
        path,
        Some(gfa),
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn export_png_impl(
    path: &Path,
    gfa: Option<&GfaGraph>,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<()> {
    let image = render_png_impl(
        gfa,
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )?;
    atomic_write(path, |file| {
        let mut writer = BufWriter::new(file);
        image.write_to(&mut writer, image::ImageFormat::Png)?;
        writer.flush()?;
        Ok(())
    })
}

#[cfg(target_arch = "wasm32")]
#[allow(clippy::too_many_arguments)]
pub fn generate_png_with_options(
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        u64::from(options.width) * u64::from(options.height) <= 16_000_000,
        "Browser PNG exports are limited to 16 million pixels"
    );
    let image = render_png_impl(
        Some(gfa),
        graph,
        layout,
        params,
        selected_path,
        selected_walk,
        show_containments,
        options,
    )?;
    let mut output = std::io::Cursor::new(Vec::new());
    image.write_to(&mut output, image::ImageFormat::Png)?;
    Ok(output.into_inner())
}

#[allow(clippy::too_many_arguments)]
fn render_png_impl(
    gfa: Option<&GfaGraph>,
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
    options: &FigureOptions,
) -> Result<ImageBuffer<Rgba<u8>, Vec<u8>>> {
    let figure = FigureTransform::new(layout, options)?;
    let mut image = ImageBuffer::from_pixel(
        figure.width as u32,
        figure.height as u32,
        Rgba([
            params.canvas_background.r(),
            params.canvas_background.g(),
            params.canvas_background.b(),
            255,
        ]),
    );
    let edge_alpha = (params.edge_opacity * 255.0) as u8;

    for edge in &graph.edges {
        if edge.from >= layout.num_nodes() || edge.to >= layout.num_nodes() {
            continue;
        }
        let a = figure.point(match edge.from_strand {
            crate::gfa::Strand::Forward => layout.end(edge.from),
            crate::gfa::Strand::Reverse => layout.start(edge.from),
        });
        let b = figure.point(match edge.to_strand {
            crate::gfa::Strand::Forward => layout.start(edge.to),
            crate::gfa::Strand::Reverse => layout.end(edge.to),
        });
        if matches!(edge.kind, EdgeKind::Jump { .. }) {
            draw_dashed_line(&mut image, a, b, params.canvas_foreground, edge_alpha, 1);
        } else {
            draw_line(&mut image, a, b, params.canvas_foreground, edge_alpha, 1);
        }
    }

    let node_width = node_width(params);
    for (index, node) in graph.nodes.iter().enumerate() {
        if index >= layout.num_nodes() {
            continue;
        }
        let points = layout.pts(index);
        let color = color_for_node(node, params);
        for pair in points.windows(2) {
            draw_line(
                &mut image,
                figure.point(pair[0]),
                figure.point(pair[1]),
                color,
                255,
                node_width.round() as i32,
            );
        }
        if points.len() >= 2 {
            draw_png_arrow(
                &mut image,
                figure.point(points[points.len() - 2]),
                figure.point(points[points.len() - 1]),
                node_width,
                color,
            );
        } else if let Some(&point) = points.first() {
            let point = figure.point(point);
            draw_line(
                &mut image,
                point,
                point,
                color,
                255,
                node_width.round() as i32,
            );
        }
    }

    if let Some(gfa) = gfa {
        draw_png_overlays(
            &mut image,
            &figure,
            gfa,
            graph,
            layout,
            selected_path,
            selected_walk,
            show_containments,
        );
    }

    let definitions = egui::FontDefinitions::default();
    let font = figure_font(&definitions)?;
    let legend = figure_legend(graph, params, &figure);
    for label in place_figure_labels(graph, layout, params, &figure, &font, legend.as_ref()) {
        fill_png_rect(&mut image, label.rect, params.canvas_background, 204);
        draw_png_text(
            &mut image,
            &font,
            &label.text,
            label.size,
            (label.rect.center().x, label.rect.center().y),
            true,
            params.canvas_foreground,
        );
    }
    // Preserve the requested crop when output and viewport aspect ratios differ.
    if options.world_bounds.is_some() {
        let background = Rgba([
            params.canvas_background.r(),
            params.canvas_background.g(),
            params.canvas_background.b(),
            255,
        ]);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            if !figure.contains((x as f32 + 0.5, y as f32 + 0.5)) {
                *pixel = background;
            }
        }
    }

    if let Some(legend) = &legend {
        draw_png_legend(&mut image, &font, legend, params);
    }

    Ok(image)
}

#[allow(clippy::too_many_arguments)]
fn append_svg_overlays(
    output: &mut String,
    figure: &FigureTransform,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
) {
    const PATH: &str = "#f5aa37";
    const WALK: &str = "#41cddc";
    const CONTAINMENT: &str = "#be7deb";

    if show_containments {
        for containment in &gfa.containments {
            let (Some(&container), Some(&contained)) = (
                graph.seg_to_node.get(&containment.container),
                graph.seg_to_node.get(&containment.contained),
            ) else {
                continue;
            };
            if container >= layout.num_nodes() || contained >= layout.num_nodes() {
                continue;
            }
            let container_len = gfa
                .segments
                .get(containment.container)
                .map_or(1, |segment| segment.length.max(1));
            let fraction = (containment.position as f32 / container_len as f32).clamp(0.0, 1.0);
            let a = figure.point(layout.point_at_fraction(container, fraction));
            let b = figure.point(oriented_entry(
                layout,
                contained,
                containment.contained_strand,
            ));
            output.push_str(&format!(
                "<line x1=\"{:.2}\" y1=\"{:.2}\" x2=\"{:.2}\" y2=\"{:.2}\" stroke=\"{CONTAINMENT}\" stroke-width=\"2\" stroke-dasharray=\"2 5\"/>\n",
                a.0, a.1, b.0, b.1
            ));
            output.push_str(&format!(
                "<circle cx=\"{:.2}\" cy=\"{:.2}\" r=\"3\" fill=\"{CONTAINMENT}\"/>\n",
                a.0, a.1
            ));
        }
    }

    if let Some(index) = selected_path
        && let Some(path) = gfa.paths.get(index)
    {
        let steps = gfa.path_steps(path);
        append_svg_step_polylines(
            output,
            figure,
            graph,
            layout,
            steps.iter().map(|s| (s.segment, s.strand)),
            PATH,
            6.0,
        );
        for i in 0..steps.len().saturating_sub(1) {
            let from = steps[i];
            let to = steps[i + 1];
            let (Some(&from_node), Some(&to_node)) = (
                graph.seg_to_node.get(&from.segment),
                graph.seg_to_node.get(&to.segment),
            ) else {
                continue;
            };
            let a = figure.point(oriented_exit(layout, from_node, from.strand));
            let b = figure.point(oriented_entry(layout, to_node, to.strand));
            let dash = if matches!(
                from.connection_to_next,
                Some(crate::gfa::PathConnection::Jump)
            ) {
                " stroke-dasharray=\"8 6\""
            } else {
                ""
            };
            output.push_str(&format!(
                    "<line x1=\"{:.2}\" y1=\"{:.2}\" x2=\"{:.2}\" y2=\"{:.2}\" stroke=\"{PATH}\" stroke-width=\"4\"{dash}/>\n",
                    a.0, a.1, b.0, b.1
                ));
        }
    }

    if let Some(index) = selected_walk
        && let Some(walk) = gfa.walks.get(index)
    {
        let steps = gfa.walk_steps(walk);
        append_svg_step_polylines(
            output,
            figure,
            graph,
            layout,
            steps.iter().map(|s| (s.segment, s.strand)),
            WALK,
            5.0,
        );
        for pair in steps.windows(2) {
            let (Some(&from_node), Some(&to_node)) = (
                graph.seg_to_node.get(&pair[0].segment),
                graph.seg_to_node.get(&pair[1].segment),
            ) else {
                continue;
            };
            let a = figure.point(oriented_exit(layout, from_node, pair[0].strand));
            let b = figure.point(oriented_entry(layout, to_node, pair[1].strand));
            output.push_str(&format!(
                    "<line x1=\"{:.2}\" y1=\"{:.2}\" x2=\"{:.2}\" y2=\"{:.2}\" stroke=\"{WALK}\" stroke-width=\"3\"/>\n",
                    a.0, a.1, b.0, b.1
                ));
        }
    }
}

fn append_svg_step_polylines<I>(
    output: &mut String,
    figure: &FigureTransform,
    graph: &ViewGraph,
    layout: &Layout,
    steps: I,
    color: &str,
    width: f32,
) where
    I: Iterator<Item = (usize, crate::gfa::Strand)>,
{
    for (segment, strand) in steps {
        let Some(&node) = graph.seg_to_node.get(&segment) else {
            continue;
        };
        if node >= layout.num_nodes() {
            continue;
        }
        output.push_str(&format!(
            "<polyline fill=\"none\" stroke=\"{color}\" stroke-linecap=\"round\" stroke-linejoin=\"round\" stroke-width=\"{width:.1}\" points=\""
        ));
        match strand {
            crate::gfa::Strand::Forward => {
                for &point in layout.pts(node) {
                    let (x, y) = figure.point(point);
                    output.push_str(&format!("{x:.2},{y:.2} "));
                }
            }
            crate::gfa::Strand::Reverse => {
                for &point in layout.pts(node).iter().rev() {
                    let (x, y) = figure.point(point);
                    output.push_str(&format!("{x:.2},{y:.2} "));
                }
            }
        }
        output.push_str("\"/>\n");
        let points = layout.pts(node);
        if points.len() >= 2 {
            let (from, to) = match strand {
                crate::gfa::Strand::Forward => (points[points.len() - 2], points[points.len() - 1]),
                crate::gfa::Strand::Reverse => (points[1], points[0]),
            };
            append_svg_arrow(output, figure.point(from), figure.point(to), width, color);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_png_overlays(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    figure: &FigureTransform,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    layout: &Layout,
    selected_path: Option<usize>,
    selected_walk: Option<usize>,
    show_containments: bool,
) {
    let path_color = Color32::from_rgb(245, 170, 55);
    let walk_color = Color32::from_rgb(65, 205, 220);
    let containment_color = Color32::from_rgb(190, 125, 235);

    if show_containments {
        for containment in &gfa.containments {
            let (Some(&container), Some(&contained)) = (
                graph.seg_to_node.get(&containment.container),
                graph.seg_to_node.get(&containment.contained),
            ) else {
                continue;
            };
            if container >= layout.num_nodes() || contained >= layout.num_nodes() {
                continue;
            }
            let container_len = gfa
                .segments
                .get(containment.container)
                .map_or(1, |segment| segment.length.max(1));
            let fraction = (containment.position as f32 / container_len as f32).clamp(0.0, 1.0);
            let a = figure.point(layout.point_at_fraction(container, fraction));
            let b = figure.point(oriented_entry(
                layout,
                contained,
                containment.contained_strand,
            ));
            draw_dashed_line(image, a, b, containment_color, 230, 2);
        }
    }

    if let Some(index) = selected_path
        && let Some(path) = gfa.paths.get(index)
    {
        let steps = gfa.path_steps(path);
        draw_png_step_polylines(
            image,
            figure,
            graph,
            layout,
            steps.iter().map(|s| (s.segment, s.strand)),
            path_color,
            6,
        );
        for i in 0..steps.len().saturating_sub(1) {
            let from = steps[i];
            let to = steps[i + 1];
            let (Some(&from_node), Some(&to_node)) = (
                graph.seg_to_node.get(&from.segment),
                graph.seg_to_node.get(&to.segment),
            ) else {
                continue;
            };
            let a = figure.point(oriented_exit(layout, from_node, from.strand));
            let b = figure.point(oriented_entry(layout, to_node, to.strand));
            if matches!(
                from.connection_to_next,
                Some(crate::gfa::PathConnection::Jump)
            ) {
                draw_dashed_line(image, a, b, path_color, 240, 4);
            } else {
                draw_line(image, a, b, path_color, 240, 4);
            }
        }
    }

    if let Some(index) = selected_walk
        && let Some(walk) = gfa.walks.get(index)
    {
        let steps = gfa.walk_steps(walk);
        draw_png_step_polylines(
            image,
            figure,
            graph,
            layout,
            steps.iter().map(|s| (s.segment, s.strand)),
            walk_color,
            5,
        );
        for pair in steps.windows(2) {
            let (Some(&from_node), Some(&to_node)) = (
                graph.seg_to_node.get(&pair[0].segment),
                graph.seg_to_node.get(&pair[1].segment),
            ) else {
                continue;
            };
            let a = figure.point(oriented_exit(layout, from_node, pair[0].strand));
            let b = figure.point(oriented_entry(layout, to_node, pair[1].strand));
            draw_line(image, a, b, walk_color, 225, 3);
        }
    }
}

fn draw_png_step_polylines<I>(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    figure: &FigureTransform,
    graph: &ViewGraph,
    layout: &Layout,
    steps: I,
    color: Color32,
    thickness: i32,
) where
    I: Iterator<Item = (usize, crate::gfa::Strand)>,
{
    for (segment, strand) in steps {
        let Some(&node) = graph.seg_to_node.get(&segment) else {
            continue;
        };
        if node >= layout.num_nodes() {
            continue;
        }
        let points = layout.pts(node);
        match strand {
            crate::gfa::Strand::Forward => {
                for pair in points.windows(2) {
                    draw_line(
                        image,
                        figure.point(pair[0]),
                        figure.point(pair[1]),
                        color,
                        230,
                        thickness,
                    );
                }
            }
            crate::gfa::Strand::Reverse => {
                for pair in points.windows(2).rev() {
                    draw_line(
                        image,
                        figure.point(pair[1]),
                        figure.point(pair[0]),
                        color,
                        230,
                        thickness,
                    );
                }
            }
        }
        if points.len() >= 2 {
            let (from, to) = match strand {
                crate::gfa::Strand::Forward => (points[points.len() - 2], points[points.len() - 1]),
                crate::gfa::Strand::Reverse => (points[1], points[0]),
            };
            draw_png_arrow(
                image,
                figure.point(from),
                figure.point(to),
                thickness as f32,
                color,
            );
        }
    }
}

#[inline]
fn oriented_entry(layout: &Layout, node: usize, strand: crate::gfa::Strand) -> [f32; 2] {
    match strand {
        crate::gfa::Strand::Forward => layout.start(node),
        crate::gfa::Strand::Reverse => layout.end(node),
    }
}

#[inline]
fn oriented_exit(layout: &Layout, node: usize, strand: crate::gfa::Strand) -> [f32; 2] {
    match strand {
        crate::gfa::Strand::Forward => layout.end(node),
        crate::gfa::Strand::Reverse => layout.start(node),
    }
}

struct FigureTransform {
    min_x: f32,
    min_y: f32,
    scale: f32,
    width: f32,
    height: f32,
    offset_x: f32,
    offset_y: f32,
    clip: [f32; 4],
}

impl FigureTransform {
    fn new(layout: &Layout, options: &FigureOptions) -> Result<Self> {
        options.validate()?;
        anyhow::ensure!(
            !layout.positions.is_empty(),
            "The graph has no layout positions to export"
        );
        let [min_x, min_y, max_x, max_y] = if let Some(bounds) = options.world_bounds {
            bounds
        } else {
            let mut bounds = [
                f32::INFINITY,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NEG_INFINITY,
            ];
            for &[x, y] in &layout.positions {
                anyhow::ensure!(
                    x.is_finite() && y.is_finite(),
                    "The layout contains non-finite positions"
                );
                bounds[0] = bounds[0].min(x);
                bounds[1] = bounds[1].min(y);
                bounds[2] = bounds[2].max(x);
                bounds[3] = bounds[3].max(y);
            }
            bounds
        };
        let width = options.width as f32;
        let height = options.height as f32;
        let margin = if options.world_bounds.is_some() {
            0.0
        } else {
            72.0_f32.min(width.min(height) * 0.045)
        };
        let minimum_extent = if options.world_bounds.is_some() {
            f32::MIN_POSITIVE
        } else {
            1.0
        };
        let world_width = (max_x - min_x).max(minimum_extent);
        let world_height = (max_y - min_y).max(minimum_extent);
        let scale =
            ((width - margin * 2.0) / world_width).min((height - margin * 2.0) / world_height);
        anyhow::ensure!(
            scale.is_finite() && scale > 0.0,
            "The layout bounds cannot be exported"
        );
        let offset_x = (width - world_width * scale) * 0.5;
        let offset_y = (height - world_height * scale) * 0.5;
        let clip = if options.world_bounds.is_some() {
            [
                offset_x,
                offset_y,
                offset_x + world_width * scale,
                offset_y + world_height * scale,
            ]
        } else {
            [0.0, 0.0, width, height]
        };
        Ok(Self {
            min_x,
            min_y,
            scale,
            width,
            height,
            offset_x,
            offset_y,
            clip,
        })
    }

    fn point(&self, point: [f32; 2]) -> (f32, f32) {
        (
            self.offset_x + (point[0] - self.min_x) * self.scale,
            self.offset_y + (point[1] - self.min_y) * self.scale,
        )
    }

    fn contains(&self, point: (f32, f32)) -> bool {
        point.0 >= self.clip[0]
            && point.0 <= self.clip[2]
            && point.1 >= self.clip[1]
            && point.1 <= self.clip[3]
    }
}

fn node_width(params: &RenderParams) -> f32 {
    (5.0 * params.node_scale).clamp(1.0, 80.0)
}

fn arrow_triangle(from: (f32, f32), tip: (f32, f32), width: f32) -> Option<[(f32, f32); 3]> {
    let dx = tip.0 - from.0;
    let dy = tip.1 - from.1;
    let length = dx.hypot(dy);
    if !length.is_finite() || length < 3.0 {
        return None;
    }
    let size = (width * 1.8).min(length);
    let ux = dx / length;
    let uy = dy / length;
    let base = (tip.0 - ux * size, tip.1 - uy * size);
    Some([
        tip,
        (base.0 - uy * width, base.1 + ux * width),
        (base.0 + uy * width, base.1 - ux * width),
    ])
}

fn append_svg_arrow(
    output: &mut String,
    from: (f32, f32),
    to: (f32, f32),
    width: f32,
    color: &str,
) {
    if let Some([tip, left, right]) = arrow_triangle(from, to, width) {
        output.push_str(&format!(
            "<polygon fill=\"{color}\" points=\"{:.2},{:.2} {:.2},{:.2} {:.2},{:.2}\"/>\n",
            tip.0, tip.1, left.0, left.1, right.0, right.1
        ));
    }
}

fn draw_png_arrow(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    from: (f32, f32),
    to: (f32, f32),
    width: f32,
    color: Color32,
) {
    let Some(vertices) = arrow_triangle(from, to, width) else {
        return;
    };
    let min_x = vertices
        .iter()
        .map(|p| p.0)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let max_x = vertices
        .iter()
        .map(|p| p.0)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .max(0.0)
        .min(image.width() as f32) as u32;
    let min_y = vertices
        .iter()
        .map(|p| p.1)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as u32;
    let max_y = vertices
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .max(0.0)
        .min(image.height() as f32) as u32;
    // 4×4 supersampling gives the arrow edges the same anti-aliasing as lines.
    for y in min_y..max_y {
        for x in min_x..max_x {
            let mut inside = 0u32;
            for sample in 0..16 {
                let sx = x as f32 + 0.125 + 0.25 * (sample % 4) as f32;
                let sy = y as f32 + 0.125 + 0.25 * (sample / 4) as f32;
                let mut negative = false;
                let mut positive = false;
                for i in 0..3 {
                    let a = vertices[i];
                    let b = vertices[(i + 1) % 3];
                    let cross = (sx - a.0) * (b.1 - a.1) - (sy - a.1) * (b.0 - a.0);
                    negative |= cross < 0.0;
                    positive |= cross > 0.0;
                }
                inside += u32::from(!(negative && positive));
            }
            if inside > 0 {
                let blend = inside as f32 / 16.0;
                let pixel = image.get_pixel_mut(x, y);
                for (channel, value) in [color.r(), color.g(), color.b()].into_iter().enumerate() {
                    pixel.0[channel] = (pixel.0[channel] as f32 * (1.0 - blend)
                        + value as f32 * blend)
                        .round() as u8;
                }
            }
        }
    }
}

fn figure_font(definitions: &egui::FontDefinitions) -> Result<FontRef<'_>> {
    let font_name = definitions
        .families
        .get(&egui::FontFamily::Proportional)
        .and_then(|fonts| fonts.first())
        .ok_or_else(|| anyhow::anyhow!("No bundled font available for figure labels"))?;
    Ok(FontRef::try_from_slice(
        &definitions.font_data[font_name].font,
    )?)
}

fn text_width(font: &FontRef<'_>, size: f32, text: &str) -> f32 {
    let scaled = font.as_scaled(size);
    let mut width = 0.0;
    let mut previous = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(previous) = previous {
            width += scaled.kern(previous, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    width
}

/// Figure scale relative to a 1600-pixel short side (at least 1).
fn figure_ui_scale(figure: &FigureTransform) -> f32 {
    (figure.width.min(figure.height) / 1600.0).clamp(1.0, 4.0)
}

struct FigureLabel {
    text: String,
    size: f32,
    rect: egui::Rect,
}

struct FigureLegend {
    rect: egui::Rect,
    scale: f32,
    title: &'static str,
    low: String,
    high: String,
    stops: Vec<Color32>,
    missing: bool,
}

fn figure_legend(
    graph: &ViewGraph,
    params: &RenderParams,
    figure: &FigureTransform,
) -> Option<FigureLegend> {
    let spec = legend_spec(params)?;
    let scale = figure_ui_scale(figure);
    let size = egui::vec2(200.0, 52.0) * scale;
    let margin = 16.0 * scale;
    if figure.width < size.x * 2.0 || figure.height < size.y * 3.0 {
        return None;
    }
    let missing = match params.color_mode {
        crate::filter::ColorMode::Depth => graph.nodes.iter().any(|node| node.depth.is_none()),
        crate::filter::ColorMode::ReadCount => {
            graph.nodes.iter().any(|node| node.read_count.is_none())
        }
        _ => false,
    };
    Some(FigureLegend {
        rect: egui::Rect::from_min_size(
            egui::pos2(figure.clip[0] + margin, figure.clip[3] - margin - size.y),
            size,
        ),
        scale,
        title: spec.title,
        stops: (0..=32)
            .map(|step| spec.color(step as f32 / 32.0))
            .collect(),
        low: spec.low,
        high: spec.high,
        missing,
    })
}

/// Greedy decluttered labels, longest on-figure segments first; the same
/// placement rules as the canvas.
fn place_figure_labels(
    graph: &ViewGraph,
    layout: &Layout,
    params: &RenderParams,
    figure: &FigureTransform,
    font: &FontRef<'_>,
    legend: Option<&FigureLegend>,
) -> Vec<FigureLabel> {
    if !params.show_labels {
        return Vec::new();
    }
    let scale = figure_ui_scale(figure);
    let size = 11.0 * scale;
    let clearance = node_width(params) * 0.5;
    let mut candidates: Vec<(f32, usize, (f32, f32))> = Vec::new();
    for index in 0..graph.nodes.len().min(layout.num_nodes()) {
        let points: Vec<(f32, f32)> = layout.pts(index).iter().map(|&p| figure.point(p)).collect();
        let length: f32 = points
            .windows(2)
            .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
            .sum();
        let anchor = if points.len() == 1 {
            points[0]
        } else {
            let mut remaining = length * 0.5;
            let mut anchor = points[points.len() / 2];
            for pair in points.windows(2) {
                let segment = (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1);
                if segment >= remaining && segment > 0.0 {
                    let t = remaining / segment;
                    anchor = (
                        pair[0].0 + (pair[1].0 - pair[0].0) * t,
                        pair[0].1 + (pair[1].1 - pair[0].1) * t,
                    );
                    break;
                }
                remaining -= segment;
            }
            anchor
        };
        // Single-point segments are labelled only in sparse figures.
        let length = length.max(if points.len() == 1 { 1.0 } else { 0.0 });
        if figure.contains(anchor) {
            candidates.push((length, index, anchor));
        }
    }
    candidates.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let bounds = egui::Rect::from_min_max(
        egui::pos2(figure.clip[0], figure.clip[1]),
        egui::pos2(figure.clip[2], figure.clip[3]),
    );
    let mut placer = LabelPlacer::new(bounds, 4.0 * scale);
    if let Some(legend) = legend {
        placer.block(legend.rect.expand(4.0 * scale));
    }
    let mut labels = Vec::new();
    for &(_, index, anchor) in candidates.iter().take(20_000) {
        let text = truncate_label(&graph.nodes[index].name, MAX_LABEL_CHARS).into_owned();
        let box_size = egui::vec2(
            text_width(font, size, &text) + 8.0 * scale,
            size * 1.35 + 2.0 * scale,
        );
        if let Some(rect) = placer.place_near(egui::pos2(anchor.0, anchor.1), box_size, clearance) {
            labels.push(FigureLabel { text, size, rect });
        }
    }
    labels
}

fn append_svg_legend(output: &mut String, legend: &FigureLegend, params: &RenderParams) {
    let rect = legend.rect;
    let s = legend.scale;
    let foreground = svg_color(params.canvas_foreground, 255);
    output.push_str(
        "<defs><linearGradient id=\"graphite-legend\" x1=\"0\" x2=\"1\" y1=\"0\" y2=\"0\">",
    );
    for (index, color) in legend.stops.iter().enumerate() {
        output.push_str(&format!(
            "<stop offset=\"{:.4}\" stop-color=\"{}\"/>",
            index as f32 / (legend.stops.len() - 1) as f32,
            svg_color(*color, 255)
        ));
    }
    output.push_str("</linearGradient></defs>\n");
    output.push_str(&format!(
        "<g font-family=\"sans-serif\" fill=\"{foreground}\"><rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" rx=\"{:.1}\" fill=\"{}\" fill-opacity=\"0.9\" stroke=\"{foreground}\" stroke-opacity=\"0.25\"/>\n",
        rect.min.x,
        rect.min.y,
        rect.width(),
        rect.height(),
        6.0 * s,
        svg_color(params.canvas_background, 255)
    ));
    let left = rect.min.x + 10.0 * s;
    let right = rect.max.x - 10.0 * s;
    output.push_str(&format!(
        "<text x=\"{left:.2}\" y=\"{:.2}\" font-size=\"{:.1}\">{}</text>\n",
        rect.min.y + 18.0 * s,
        11.0 * s,
        escape_xml(legend.title)
    ));
    if legend.missing {
        output.push_str(&format!(
            "<rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" rx=\"{:.1}\" fill=\"{}\"/><text x=\"{:.2}\" y=\"{:.2}\" font-size=\"{:.1}\">no data</text>\n",
            right - 46.0 * s,
            rect.min.y + 9.0 * s,
            9.0 * s,
            9.0 * s,
            2.0 * s,
            svg_color(params.missing_color, 255),
            right - 33.0 * s,
            rect.min.y + 17.5 * s,
            10.0 * s
        ));
    }
    output.push_str(&format!(
        "<rect x=\"{left:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\" fill=\"url(#graphite-legend)\"/>\n",
        rect.min.y + 24.0 * s,
        right - left,
        8.0 * s
    ));
    for (text, anchor, x) in [(&legend.low, "start", left), (&legend.high, "end", right)] {
        output.push_str(&format!(
            "<text x=\"{x:.2}\" y=\"{:.2}\" font-size=\"{:.1}\" text-anchor=\"{anchor}\" fill-opacity=\"0.85\">{}</text>\n",
            rect.min.y + 45.0 * s,
            10.0 * s,
            escape_xml(text)
        ));
    }
    output.push_str("</g>\n");
}

fn fill_png_rect(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    rect: egui::Rect,
    color: Color32,
    alpha: u8,
) {
    let blend = alpha as f32 / 255.0;
    let x0 = rect.min.x.round().max(0.0) as u32;
    let y0 = rect.min.y.round().max(0.0) as u32;
    let x1 = (rect.max.x.round().max(0.0) as u32).min(image.width());
    let y1 = (rect.max.y.round().max(0.0) as u32).min(image.height());
    for y in y0..y1 {
        for x in x0..x1 {
            let pixel = image.get_pixel_mut(x, y);
            for (channel, value) in [color.r(), color.g(), color.b()].into_iter().enumerate() {
                pixel.0[channel] =
                    (pixel.0[channel] as f32 * (1.0 - blend) + value as f32 * blend).round() as u8;
            }
        }
    }
}

fn draw_png_legend(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    font: &FontRef<'_>,
    legend: &FigureLegend,
    params: &RenderParams,
) {
    let rect = legend.rect;
    let s = legend.scale;
    fill_png_rect(image, rect, params.canvas_background, 230);
    let left = rect.min.x + 10.0 * s;
    let right = rect.max.x - 10.0 * s;
    let foreground = params.canvas_foreground;
    draw_png_text(
        image,
        font,
        legend.title,
        11.0 * s,
        (left, rect.min.y + 14.0 * s),
        false,
        foreground,
    );
    if legend.missing {
        let swatch = egui::Rect::from_min_size(
            egui::pos2(right - 46.0 * s, rect.min.y + 9.0 * s),
            egui::Vec2::splat(9.0 * s),
        );
        fill_png_rect(image, swatch, params.missing_color, 255);
        draw_png_text(
            image,
            font,
            "no data",
            10.0 * s,
            (right - 33.0 * s, rect.min.y + 14.0 * s),
            false,
            foreground,
        );
    }
    let bar = egui::Rect::from_min_max(
        egui::pos2(left, rect.min.y + 24.0 * s),
        egui::pos2(right, rect.min.y + 32.0 * s),
    );
    let columns = bar.width().round().max(1.0) as u32;
    for column in 0..columns {
        let t = column as f32 / (columns - 1).max(1) as f32;
        let position = t * (legend.stops.len() - 1) as f32;
        let index = (position as usize).min(legend.stops.len() - 2);
        let fraction = position - index as f32;
        let (a, b) = (legend.stops[index], legend.stops[index + 1]);
        let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * fraction).round() as u8;
        let color = Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()));
        let x = bar.min.x + column as f32;
        fill_png_rect(
            image,
            egui::Rect::from_min_max(egui::pos2(x, bar.min.y), egui::pos2(x + 1.0, bar.max.y)),
            color,
            255,
        );
    }
    let low_y = rect.min.y + 41.0 * s;
    draw_png_text(
        image,
        font,
        &legend.low,
        10.0 * s,
        (left, low_y),
        false,
        foreground,
    );
    let high_width = text_width(font, 10.0 * s, &legend.high);
    draw_png_text(
        image,
        font,
        &legend.high,
        10.0 * s,
        (right - high_width, low_y),
        false,
        foreground,
    );
}

/// Draw `text` vertically centred on `anchor.1`; horizontally centred on
/// `anchor.0` when `centered`, otherwise starting there.
fn draw_png_text(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    font: &FontRef<'_>,
    text: &str,
    size: f32,
    anchor: (f32, f32),
    centered: bool,
    color: Color32,
) {
    let scaled = font.as_scaled(size);
    let mut x = if centered {
        anchor.0 - text_width(font, size, text) * 0.5
    } else {
        anchor.0
    };
    let baseline = anchor.1 + (scaled.ascent() + scaled.descent()) * 0.5;
    let mut previous = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(previous) = previous {
            x += scaled.kern(previous, id);
        }
        let glyph = id.with_scale_and_position(size, ab_glyph::point(x, baseline));
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                let px = bounds.min.x as i64 + i64::from(gx);
                let py = bounds.min.y as i64 + i64::from(gy);
                if px >= 0
                    && py >= 0
                    && px < i64::from(image.width())
                    && py < i64::from(image.height())
                {
                    let pixel = image.get_pixel_mut(px as u32, py as u32);
                    for (channel, value) in [color.r(), color.g(), color.b()].iter().enumerate() {
                        pixel.0[channel] = (pixel.0[channel] as f32 * (1.0 - coverage)
                            + *value as f32 * coverage)
                            .round() as u8;
                    }
                }
            });
        }
        x += scaled.h_advance(id);
        previous = Some(id);
    }
}

/// Clip before rasterization: a crop can put endpoints very far outside the image.
fn clip_line(
    from: (f32, f32),
    to: (f32, f32),
    width: u32,
    height: u32,
    padding: f32,
) -> Option<((f32, f32), (f32, f32))> {
    if ![from.0, from.1, to.0, to.1].iter().all(|v| v.is_finite()) {
        return None;
    }
    let dx = to.0 as f64 - from.0 as f64;
    let dy = to.1 as f64 - from.1 as f64;
    let mut entry = 0.0_f64;
    let mut exit = 1.0_f64;
    for (p, q) in [
        (-dx, from.0 as f64 + padding as f64),
        (dx, width as f64 + padding as f64 - from.0 as f64),
        (-dy, from.1 as f64 + padding as f64),
        (dy, height as f64 + padding as f64 - from.1 as f64),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else if p < 0.0 {
            entry = entry.max(q / p);
        } else {
            exit = exit.min(q / p);
        }
        if entry > exit {
            return None;
        }
    }
    Some((
        (
            (from.0 as f64 + entry * dx) as f32,
            (from.1 as f64 + entry * dy) as f32,
        ),
        (
            (from.0 as f64 + exit * dx) as f32,
            (from.1 as f64 + exit * dy) as f32,
        ),
    ))
}

fn draw_dashed_line(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    from: (f32, f32),
    to: (f32, f32),
    color: Color32,
    alpha: u8,
    thickness: i32,
) {
    let Some((from, to)) = clip_line(from, to, image.width(), image.height(), thickness as f32)
    else {
        return;
    };
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let length = (dx * dx + dy * dy).sqrt();
    if length <= f32::EPSILON {
        return;
    }
    let ux = dx / length;
    let uy = dy / length;
    let dash = 8.0_f32;
    let gap = 6.0_f32;
    let mut offset = 0.0_f32;
    while offset < length {
        let end = (offset + dash).min(length);
        draw_line(
            image,
            (from.0 + ux * offset, from.1 + uy * offset),
            (from.0 + ux * end, from.1 + uy * end),
            color,
            alpha,
            thickness,
        );
        offset += dash + gap;
    }
}

/// Anti-aliased line with round caps: coverage from the exact distance to the
/// segment, one pixel of falloff. Polylines drawn segment by segment get
/// round joins for free.
fn draw_line(
    image: &mut ImageBuffer<Rgba<u8>, Vec<u8>>,
    from: (f32, f32),
    to: (f32, f32),
    color: Color32,
    alpha: u8,
    thickness: i32,
) {
    let width = thickness.max(1) as f32;
    let Some((from, to)) = clip_line(from, to, image.width(), image.height(), width + 2.0) else {
        return;
    };
    let radius = width * 0.5;
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length_sq = dx * dx + dy * dy;
    let opacity = alpha as f32 / 255.0;
    let mut plot = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= i64::from(image.width()) || y >= i64::from(image.height()) {
            return;
        }
        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
        let t = if length_sq > 1e-12 {
            (((px - from.0) * dx + (py - from.1) * dy) / length_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let distance = (px - from.0 - dx * t).hypot(py - from.1 - dy * t);
        let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
        if coverage <= 0.0 {
            return;
        }
        let blend = coverage * opacity;
        let dst = image.get_pixel_mut(x as u32, y as u32);
        for (channel, value) in [color.r(), color.g(), color.b()].into_iter().enumerate() {
            dst.0[channel] =
                (dst.0[channel] as f32 * (1.0 - blend) + value as f32 * blend).round() as u8;
        }
    };
    // Walk the major axis; for each column/row visit the band across it once.
    let steep = dy.abs() > dx.abs();
    let (a0, a1, b0, slope) = if steep {
        let (start, end) = if from.1 <= to.1 {
            (from, to)
        } else {
            (to, from)
        };
        (
            start.1,
            end.1,
            start.0,
            if dy != 0.0 { dx / dy } else { 0.0 },
        )
    } else {
        let (start, end) = if from.0 <= to.0 {
            (from, to)
        } else {
            (to, from)
        };
        (
            start.0,
            end.0,
            start.1,
            if dx != 0.0 { dy / dx } else { 0.0 },
        )
    };
    let reach = radius * (1.0 + slope * slope).sqrt() + 1.5;
    let first = (a0 - radius - 1.0).floor() as i64;
    let last = (a1 + radius + 1.0).ceil() as i64;
    for major in first..=last {
        let along = (major as f32 + 0.5).clamp(a0, a1);
        let center = b0 + (along - a0) * slope;
        let low = (center - reach).floor() as i64;
        let high = (center + reach).ceil() as i64;
        for minor in low..=high {
            if steep {
                plot(minor, major);
            } else {
                plot(major, minor);
            }
        }
    }
}

fn svg_color(color: Color32, alpha: u8) -> String {
    if alpha == 255 {
        format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
    } else {
        format!(
            "rgba({}, {}, {}, {:.3})",
            color.r(),
            color.g(),
            color.b(),
            alpha as f32 / 255.0
        )
    }
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Compute basic assembly statistics.
pub struct AssemblyStats {
    pub gfa_version: GfaVersion,
    pub num_segments: usize,
    pub total_length: usize,
    pub num_links: usize,
    pub num_jumps: usize,
    pub num_containments: usize,
    pub num_paths: usize,
    pub num_walks: usize,
    pub n50: usize,
    pub l50: usize,
    pub max_length: usize,
    pub min_length: usize,
    pub mean_depth: f64,
}

impl AssemblyStats {
    pub fn compute(gfa: &GfaGraph) -> Self {
        let segs = &gfa.segments;
        let num_segments = segs.len();
        let num_links = gfa.links.len();
        let num_jumps = gfa.jumps.len();
        let num_containments = gfa.containments.len();
        let num_paths = gfa.paths.len();
        let num_walks = gfa.walks.len();
        let total_length: usize = segs.iter().map(|s| s.length).sum();
        let max_length = segs.iter().map(|s| s.length).max().unwrap_or(0);
        let min_length = segs.iter().map(|s| s.length).min().unwrap_or(0);

        let mut lengths: Vec<usize> = segs.iter().map(|s| s.length).collect();
        lengths.sort_unstable_by(|a, b| b.cmp(a));

        let (n50, l50) = if total_length == 0 {
            (0, 0)
        } else {
            let half = total_length.div_ceil(2);
            let mut cumulative = 0;
            lengths
                .iter()
                .enumerate()
                .find_map(|(index, &length)| {
                    cumulative += length;
                    (cumulative >= half).then_some((length, index + 1))
                })
                .unwrap_or((0, 0))
        };

        let depth_vals: Vec<f64> = segs.iter().filter_map(|s| s.depth).collect();
        let mean_depth = if depth_vals.is_empty() {
            0.0
        } else {
            depth_vals.iter().sum::<f64>() / depth_vals.len() as f64
        };

        Self {
            gfa_version: gfa.version,
            num_segments,
            total_length,
            num_links,
            num_jumps,
            num_containments,
            num_paths,
            num_walks,
            n50,
            l50,
            max_length,
            min_length,
            mean_depth,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::FilterParams;

    fn fixture(text: &str) -> (GfaGraph, ViewGraph, Layout) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        let gfa = crate::gfa::parse_gfa(file.path()).unwrap();
        let view = ViewGraph::from_gfa(&gfa, &FilterParams::default());
        let layout = Layout::new_with_graph(&view);
        (gfa, view, layout)
    }

    #[test]
    fn csv_round_trips_quoted_segment_names_and_selection() {
        let (gfa, view, _) =
            fixture("S\tname,with,commas\tACGT\tDP:f:3.5\nS\tname\"with\"quotes\tAT\tRC:i:7\n");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("stats.csv");
        export_csv(&path, &gfa, &view, &Selection::default()).unwrap();
        let records: Vec<_> = csv::Reader::from_path(&path)
            .unwrap()
            .records()
            .map(Result::unwrap)
            .collect();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .any(|r| &r[0] == "name,with,commas" && &r[1] == "4" && &r[2] == "3.50")
        );
        assert!(
            records
                .iter()
                .any(|r| &r[0] == "name\"with\"quotes" && &r[3] == "7")
        );
        assert!(records.iter().all(|r| r.len() == 4));
        let mut selection = Selection::default();
        selection.nodes.insert(1);
        export_csv(&path, &gfa, &view, &selection).unwrap();
        assert_eq!(csv::Reader::from_path(&path).unwrap().records().count(), 1);
    }

    #[test]
    fn fasta_export_uses_stable_view_order_and_skips_missing_sequence() {
        let (gfa, view, _) = fixture("S\ta\tACGT\nS\tb\t*\tLN:i:2\nS\tc\tTT\n");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selection.fa");
        let mut selection = Selection::default();
        selection.nodes.extend([2, 0, 1]);
        export_fasta(&path, &gfa, &view, &selection).unwrap();
        let first = std::fs::read(&path).unwrap();
        let expected: String = view
            .nodes
            .iter()
            .filter_map(|node| {
                let sequence = gfa.segments[node.seg_idx].sequence(&gfa.mmap);
                (!sequence.is_empty()).then(|| {
                    format!(
                        ">{} len={}\n{}\n",
                        node.name,
                        node.length,
                        String::from_utf8_lossy(sequence)
                    )
                })
            })
            .collect();
        assert_eq!(String::from_utf8(first.clone()).unwrap(), expected);
        selection.nodes.clear();
        selection.nodes.extend([1, 0, 2]);
        export_fasta(&path, &gfa, &view, &selection).unwrap();
        assert_eq!(first, std::fs::read(path).unwrap());
    }

    #[test]
    fn n50_rounds_odd_totals_up_and_handles_zero_length_assemblies() {
        let (gfa, _, _) = fixture("S\ta\tAAAA\nS\tb\tAAA\nS\tc\tAA\n");
        let stats = AssemblyStats::compute(&gfa);
        assert_eq!((stats.total_length, stats.n50, stats.l50), (9, 3, 2));
        let (mut gfa, _, _) = fixture("S\ta\t*\tLN:i:0\nS\tb\t*\tLN:i:0\n");
        let stats = AssemblyStats::compute(&gfa);
        assert_eq!((stats.total_length, stats.n50, stats.l50), (0, 0, 0));
        gfa.segments.clear();
        let stats = AssemblyStats::compute(&gfa);
        assert_eq!((stats.total_length, stats.n50, stats.l50), (0, 0, 0));
    }

    #[test]
    fn failed_atomic_export_preserves_existing_file_and_cleans_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing.txt");
        std::fs::write(&path, b"previous successful export").unwrap();
        let result = atomic_write(&path, |writer| {
            writer.write_all(b"partial replacement")?;
            anyhow::bail!("simulated export failure")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"previous successful export");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        atomic_write(&path, |writer| {
            writer.write_all(b"complete replacement")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"complete replacement");
    }

    #[test]
    fn figure_options_reject_invalid_sizes_and_bounds_before_overwriting() {
        let (gfa, view, layout) = fixture("S\tone\tACGT\n");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("figure.svg");
        std::fs::write(&path, "previous figure").unwrap();
        for options in [
            FigureOptions {
                width: 0,
                ..Default::default()
            },
            FigureOptions {
                height: 16_385,
                ..Default::default()
            },
            FigureOptions {
                width: 16_384,
                height: 16_384,
                ..Default::default()
            },
            FigureOptions {
                world_bounds: Some([0.0, 0.0, 0.0, 1.0]),
                ..Default::default()
            },
            FigureOptions {
                world_bounds: Some([0.0, 0.0, f32::NAN, 1.0]),
                ..Default::default()
            },
        ] {
            assert!(
                export_svg_with_options(
                    &path,
                    &gfa,
                    &view,
                    &layout,
                    &RenderParams::default(),
                    None,
                    None,
                    false,
                    &options
                )
                .is_err()
            );
            assert!(
                export_png_with_options(
                    &path,
                    &gfa,
                    &view,
                    &layout,
                    &RenderParams::default(),
                    None,
                    None,
                    false,
                    &options
                )
                .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous figure");
        }
    }

    #[test]
    fn svg_and_png_preserve_dimensions_scale_arrows_and_labels() {
        let (gfa, view, layout) = fixture("S\tcontig_label\tACGTACGT\n");
        let directory = tempfile::tempdir().unwrap();
        let svg_path = directory.path().join("figure.svg");
        let png_path = directory.path().join("figure.png");
        let options = FigureOptions {
            width: 320,
            height: 240,
            ..Default::default()
        };
        let params = RenderParams {
            node_scale: 2.0,
            ..Default::default()
        };
        export_svg_with_options(
            &svg_path, &gfa, &view, &layout, &params, None, None, false, &options,
        )
        .unwrap();
        let svg = std::fs::read_to_string(svg_path).unwrap();
        assert!(svg.contains("width=\"320\" height=\"240\""));
        assert!(svg.contains("stroke-width=\"10.0\""));
        assert!(svg.contains("<polygon"));
        assert!(svg.contains(">contig_label</text>"));
        export_png_with_options(
            &png_path, &gfa, &view, &layout, &params, None, None, false, &options,
        )
        .unwrap();
        let labeled = image::open(&png_path).unwrap().into_rgba8();
        assert_eq!(labeled.dimensions(), (320, 240));
        let params = RenderParams {
            show_labels: false,
            node_scale: 2.0,
            ..Default::default()
        };
        export_png_with_options(
            &png_path, &gfa, &view, &layout, &params, None, None, false, &options,
        )
        .unwrap();
        let unlabeled = image::open(png_path).unwrap().into_rgba8();
        assert!(
            labeled
                .pixels()
                .zip(unlabeled.pixels())
                .filter(|(a, b)| a != b)
                .count()
                > 20
        );
    }

    #[test]
    fn crop_is_centered_and_offscreen_lines_are_clipped_before_rasterization() {
        let (_, _, layout) = fixture("S\ta\tACGT\n");
        let options = FigureOptions {
            width: 400,
            height: 200,
            world_bounds: Some([10.0, 20.0, 110.0, 120.0]),
        };
        let figure = FigureTransform::new(&layout, &options).unwrap();
        assert_eq!(figure.point([60.0, 70.0]), (200.0, 100.0));
        assert_eq!(figure.clip, [100.0, 0.0, 300.0, 200.0]);
        assert!(!figure.contains(figure.point([0.0, 70.0])));
        let mut image = ImageBuffer::from_pixel(32, 32, Rgba([0, 0, 0, 255]));
        draw_line(
            &mut image,
            (-1e9, 16.5),
            (1e9, 16.5),
            Color32::WHITE,
            255,
            1,
        );
        assert!(
            image
                .rows()
                .nth(16)
                .unwrap()
                .all(|p| p.0 == [255, 255, 255, 255])
        );
        assert!(clip_line((-100.0, -100.0), (-50.0, -50.0), 32, 32, 1.0).is_none());
    }
}
