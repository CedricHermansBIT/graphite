//! UI panels rendered each frame by egui.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use egui::collapsing_header::CollapsingState;
use egui::{Align2, Color32, FontId, Grid, Pos2, Rect, RichText, ScrollArea, Ui, Vec2};

use crate::export::AssemblyStats;
use crate::filter::{
    ColorMode, ComponentSort, ComponentSortOrder, ComponentTopology, FilterParams,
};
use crate::gfa::GfaGraph;
use crate::graph::{ComponentSummary, ViewGraph};
use crate::render::format_bp;
use crate::selection::{Selection, SelectionSummary};

// ── Shared building blocks ────────────────────────────────────────────────────

/// A top-level collapsible block in a side panel. The open state is stored in
/// persisted egui memory under a stable id, so it survives restarts.
pub fn panel_block<R>(
    ui: &mut Ui,
    key: &str,
    title: &str,
    subtitle: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> Option<R> {
    let id = egui::Id::new(("graphite_panel_block", key));
    let mut state = CollapsingState::load_with_default_open(ui.ctx(), id, true);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), egui::Sense::click());
    if response.clicked() {
        state.toggle(ui);
    }
    let enabled = ui.is_enabled();
    let open = state.is_open();
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, enabled, open, title)
    });
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        if response.hovered() {
            ui.painter()
                .rect_filled(rect, 6.0, ui.visuals().widgets.hovered.weak_bg_fill);
        }
        let icon_rect = Rect::from_center_size(
            Pos2::new(rect.left() + 10.0, rect.center().y),
            Vec2::splat(ui.spacing().icon_width),
        );
        let openness = state.openness(ui.ctx());
        egui::collapsing_header::paint_default_icon(
            ui,
            openness,
            &response.clone().with_new_rect(icon_rect),
        );
        ui.painter().text(
            Pos2::new(rect.left() + 24.0, rect.center().y),
            Align2::LEFT_CENTER,
            title,
            FontId::proportional(16.5),
            ui.visuals().strong_text_color(),
        );
    }
    state
        .show_body_unindented(ui, |ui| {
            if !subtitle.is_empty() {
                hint(ui, subtitle);
                ui.add_space(4.0);
            }
            let inner = add(ui);
            ui.add_space(6.0);
            inner
        })
        .map(|response| response.inner)
}

fn section<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    let fill = ui.visuals().faint_bg_color;
    let accent = ui.visuals().selection.stroke.color;
    egui::Frame::new()
        .fill(fill)
        .corner_radius(7.0)
        .inner_margin(egui::Margin::same(11))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title.to_uppercase())
                    .small()
                    .strong()
                    .color(accent),
            );
            ui.add_space(3.0);
            add(ui)
        })
        .inner
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .small()
            .color(ui.visuals().weak_text_color()),
    );
}

/// A short highlighted notice inside a section.
fn notice(ui: &mut Ui, text: &str) {
    let accent = ui.visuals().selection.stroke.color;
    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .stroke(egui::Stroke::new(1.0, accent.gamma_multiply(0.6)))
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).small().color(ui.visuals().text_color()));
        });
}

/// Case-insensitive ASCII substring test without allocating.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemePreset {
    Graphite,
    Midnight,
    Light,
    Paper,
}

impl ThemePreset {
    pub fn label(self) -> &'static str {
        match self {
            Self::Graphite => "Graphite",
            Self::Midnight => "Midnight blue",
            Self::Light => "Clean light",
            Self::Paper => "Warm paper",
        }
    }

    pub fn canvas_background(self) -> Color32 {
        match self {
            Self::Graphite => Color32::from_rgb(20, 22, 28),
            Self::Midnight => Color32::from_rgb(8, 14, 29),
            Self::Light => Color32::from_rgb(250, 252, 255),
            Self::Paper => Color32::from_rgb(252, 249, 241),
        }
    }

    /// Highlight for selected graph elements. Magenta stays distinct from the
    /// perceptual depth/length colormaps and from path/walk overlay colors.
    pub fn selection_color(self) -> Color32 {
        match self {
            Self::Graphite | Self::Midnight => Color32::from_rgb(255, 72, 170),
            Self::Light | Self::Paper => Color32::from_rgb(196, 0, 120),
        }
    }

    /// Neutral color for segments without a value for the active color mode.
    pub fn missing_data_color(self) -> Color32 {
        match self {
            Self::Graphite | Self::Midnight => Color32::from_rgb(118, 126, 140),
            Self::Light | Self::Paper => Color32::from_rgb(160, 164, 172),
        }
    }

    /// Positive status text (for example "Layout running").
    pub fn success_color(self) -> Color32 {
        match self {
            Self::Graphite | Self::Midnight => Color32::from_rgb(120, 210, 130),
            Self::Light | Self::Paper => Color32::from_rgb(25, 125, 60),
        }
    }

    /// Error text and error accents.
    pub fn error_color(self) -> Color32 {
        match self {
            Self::Graphite | Self::Midnight => Color32::from_rgb(255, 125, 115),
            Self::Light | Self::Paper => Color32::from_rgb(185, 35, 35),
        }
    }

    pub fn canvas_foreground(self) -> Color32 {
        match self {
            Self::Graphite => Color32::from_rgb(190, 205, 226),
            Self::Midnight => Color32::from_rgb(170, 202, 235),
            Self::Light => Color32::from_rgb(48, 59, 74),
            Self::Paper => Color32::from_rgb(69, 62, 52),
        }
    }
}

/// Tone of a status-bar message, inferred from its wording so every caller
/// that writes `status_msg` gets consistent coloring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Neutral,
    Success,
    Error,
}

pub fn status_tone(message: &str) -> StatusTone {
    const ERROR_WORDS: [&str; 9] = [
        "failed",
        "could not",
        "cannot",
        "invalid",
        "rejected",
        "error",
        "exceeds",
        "not enough",
        "unsupported",
    ];
    const SUCCESS_PREFIXES: [&str; 4] = ["Loaded", "Saved", "Downloaded", "Selected sequence"];
    if ERROR_WORDS
        .iter()
        .any(|word| contains_ignore_ascii_case(message, word))
    {
        StatusTone::Error
    } else if SUCCESS_PREFIXES
        .iter()
        .any(|prefix| message.starts_with(prefix))
    {
        StatusTone::Success
    } else {
        StatusTone::Neutral
    }
}

pub fn status_color(message: &str, theme: ThemePreset, visuals: &egui::Visuals) -> Color32 {
    match status_tone(message) {
        StatusTone::Neutral => visuals.weak_text_color(),
        StatusTone::Success => theme.success_color(),
        StatusTone::Error => theme.error_color(),
    }
}

// ── Filter Panel ──────────────────────────────────────────────────────────────

/// Largest length accepted by the length fields (1 Tbp).
const MAX_LENGTH_INPUT: usize = if usize::BITS >= 64 {
    1_000_000_000_000_u64 as usize
} else {
    usize::MAX
};

/// Parse a human length such as `1500`, `1,500 bp`, `1.5k`, `2 Mbp` or `3G`.
pub fn parse_length(text: &str) -> Option<f64> {
    let mut compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    if let Some(stripped) = compact.strip_suffix("bp") {
        compact = stripped.to_owned();
    } else if let Some(stripped) = compact.strip_suffix('b') {
        compact = stripped.to_owned();
    }
    let (number, scale) = match compact.chars().last()? {
        'k' => (&compact[..compact.len() - 1], 1e3),
        'm' => (&compact[..compact.len() - 1], 1e6),
        'g' => (&compact[..compact.len() - 1], 1e9),
        't' => (&compact[..compact.len() - 1], 1e12),
        _ => (compact.as_str(), 1.0),
    };
    let value = number.parse::<f64>().ok()? * scale;
    (value.is_finite() && value >= 0.0).then(|| value.round())
}

/// Format a length exactly (no rounding), so editing and re-parsing the
/// displayed text never changes the value.
pub fn format_length_exact(bp: u64) -> String {
    for (scale, unit) in [
        (1_000_000_000_u64, "Gbp"),
        (1_000_000, "Mbp"),
        (1_000, "kbp"),
    ] {
        if bp >= scale {
            let whole = bp / scale;
            let fraction = bp % scale;
            if fraction == 0 {
                return format!("{whole} {unit}");
            }
            let digits = scale.ilog10() as usize;
            let fraction = format!("{fraction:0digits$}");
            return format!("{whole}.{} {unit}", fraction.trim_end_matches('0'));
        }
    }
    format!("{bp} bp")
}

fn length_editor(ui: &mut Ui, value: &mut usize) -> egui::Response {
    // Proportional drag speed: each pixel changes the value by about 1.5%, so
    // a short drag spans bp to Mbp.
    let speed = (*value as f64 * 0.015).max(5.0);
    ui.add_sized(
        [112.0, 22.0],
        egui::DragValue::new(value)
            .speed(speed)
            .range(0..=MAX_LENGTH_INPUT)
            .custom_formatter(|value, _| format_length_exact(value as u64))
            .custom_parser(parse_length),
    )
    .on_hover_text("Drag to adjust, or click and type a value such as 1500, 1.5k, 2 Mbp or 3G.")
}

fn count_editor(ui: &mut Ui, value: &mut usize, minimum: usize) -> egui::Response {
    let speed = (*value as f64 * 0.01).max(0.1);
    ui.add_sized(
        [112.0, 22.0],
        egui::DragValue::new(value)
            .speed(speed)
            .range(minimum..=100_000_000),
    )
}

fn depth_editor(ui: &mut Ui, value: &mut f64) -> egui::Response {
    let speed = (*value * 0.01).max(0.01);
    ui.add_sized(
        [112.0, 22.0],
        egui::DragValue::new(value)
            .speed(speed)
            .range(0.0..=1.0e9)
            .max_decimals(2)
            .suffix("×"),
    )
}

/// One checkbox + value row of a two-column grid. Clearing the checkbox keeps
/// the last value in egui memory, so turning the limit back on restores it.
fn optional_limit<T>(
    ui: &mut Ui,
    key: &str,
    label: &str,
    value: &mut Option<T>,
    fallback: T,
    editor: impl FnOnce(&mut Ui, &mut T) -> egui::Response,
) -> bool
where
    T: Copy + Send + Sync + 'static,
{
    let memory_id = egui::Id::new(("graphite_optional_limit", key));
    let remembered = ui
        .data(|data| data.get_temp::<T>(memory_id))
        .unwrap_or(fallback);
    let mut enabled = value.is_some();
    let mut current = value.unwrap_or(remembered);
    let toggled = ui.checkbox(&mut enabled, label).changed();
    let edited = ui
        .add_enabled_ui(enabled, |ui| editor(ui, &mut current))
        .inner
        .changed();
    ui.end_row();
    if toggled || edited {
        *value = enabled.then_some(current);
        ui.data_mut(|data| data.insert_temp(memory_id, current));
        true
    } else {
        false
    }
}

/// Wrap a "0 / 1 means off" integer as an optional limit for the UI.
fn optional_from_sentinel(value: usize, off: usize) -> Option<usize> {
    (value > off).then_some(value)
}

/// Returns true if filters changed.
pub fn filter_panel(ui: &mut Ui, filter: &mut FilterParams) -> bool {
    let mut changed = false;

    section(ui, "Segments", |ui| {
        ui.label("Name contains");
        changed |= ui
            .add(
                egui::TextEdit::singleline(&mut filter.name_contains)
                    .desired_width(f32::INFINITY)
                    .hint_text("Segment name…"),
            )
            .changed();

        ui.add_space(3.0);
        ui.label("Length");
        Grid::new("length_filter_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let mut minimum = optional_from_sentinel(filter.min_length, 0);
                if optional_limit(
                    ui,
                    "min_length",
                    "Minimum",
                    &mut minimum,
                    1_000,
                    length_editor,
                ) {
                    filter.min_length = minimum.unwrap_or(0);
                    changed = true;
                }
                changed |= optional_limit(
                    ui,
                    "max_length",
                    "Maximum",
                    &mut filter.max_length,
                    1_000_000,
                    length_editor,
                );
            });
        hint(ui, "Type values like 1.5k or 2 Mbp, or drag to adjust.");

        ui.add_space(5.0);
        ui.label("Depth / coverage");
        Grid::new("depth_filter_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                changed |= optional_limit(
                    ui,
                    "min_depth",
                    "Minimum",
                    &mut filter.min_depth,
                    1.0,
                    depth_editor,
                );
                changed |= optional_limit(
                    ui,
                    "max_depth",
                    "Maximum",
                    &mut filter.max_depth,
                    100.0,
                    depth_editor,
                );
            });
        hint(ui, "Segments without a depth value are always kept.");
    });

    ui.add_space(8.0);
    section(ui, "Components", |ui| {
        ui.label("Topology");
        egui::ComboBox::from_id_salt("component_topology_filter")
            .width(ui.available_width())
            .selected_text(filter.component_topology.label())
            .show_ui(ui, |ui| {
                for topology in [
                    ComponentTopology::All,
                    ComponentTopology::Circular,
                    ComponentTopology::Linear,
                    ComponentTopology::Branched,
                ] {
                    changed |= ui
                        .selectable_value(
                            &mut filter.component_topology,
                            topology,
                            topology.label(),
                        )
                        .changed();
                }
            });

        ui.add_space(3.0);
        ui.label("Segments per component");
        Grid::new("component_size_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let mut minimum = optional_from_sentinel(filter.min_component_segments, 1);
                if optional_limit(
                    ui,
                    "min_component_segments",
                    "Minimum",
                    &mut minimum,
                    2,
                    |ui, value| count_editor(ui, value, 2),
                ) {
                    filter.min_component_segments = minimum.unwrap_or(1);
                    changed = true;
                }
                changed |= optional_limit(
                    ui,
                    "max_component_segments",
                    "Maximum",
                    &mut filter.max_component_segments,
                    100,
                    |ui, value| count_editor(ui, value, 1),
                );
            });
    });

    ui.add_space(8.0);
    section(ui, "Top N components", |ui| {
        ui.label("Rank components by");
        egui::ComboBox::from_id_salt("component_sort")
            .width(ui.available_width())
            .selected_text(filter.component_sort.label())
            .show_ui(ui, |ui| {
                for sort in [
                    ComponentSort::SegmentCount,
                    ComponentSort::TotalLength,
                    ComponentSort::MeanDepth,
                    ComponentSort::TotalReadCount,
                ] {
                    changed |= ui
                        .selectable_value(&mut filter.component_sort, sort, sort.label())
                        .changed();
                }
            });

        egui::ComboBox::from_id_salt("component_sort_order")
            .width(ui.available_width())
            .selected_text(filter.component_sort_order.label())
            .show_ui(ui, |ui| {
                for order in [
                    ComponentSortOrder::Descending,
                    ComponentSortOrder::Ascending,
                ] {
                    changed |= ui
                        .selectable_value(&mut filter.component_sort_order, order, order.label())
                        .changed();
                }
            });

        Grid::new("top_components_grid")
            .num_columns(2)
            .spacing([10.0, 6.0])
            .show(ui, |ui| {
                let mut top = filter.top_components_limit();
                if optional_limit(
                    ui,
                    "top_components",
                    "Keep only the first",
                    &mut top,
                    10,
                    |ui, value| count_editor(ui, value, 1),
                ) {
                    filter.top_components = top.unwrap_or(0);
                    changed = true;
                }
            });
        hint(
            ui,
            "Ranks and limits the graph itself (#1 is the top-ranked component). Sorting the Components table does not change the graph.",
        );
    });

    ui.add_space(8.0);
    if ui
        .add_sized(
            [ui.available_width(), 30.0],
            egui::Button::new("Reset filters"),
        )
        .clicked()
    {
        *filter = FilterParams::default();
        changed = true;
    }

    changed
}

// ── Display Panel ─────────────────────────────────────────────────────────────

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplayOptions {
    pub theme: ThemePreset,
    pub color_mode: ColorMode,
    pub auto_color_scale: bool,
    pub show_labels: bool,
    pub edge_opacity: f32,
    pub min_depth_color: f32,
    pub max_depth_color: f32,
    pub node_scale: f32,
    /// Reverse the mouse-wheel zoom direction (wheel forward zooms out).
    pub invert_scroll_zoom: bool,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self {
            theme: ThemePreset::Graphite,
            color_mode: ColorMode::Depth,
            auto_color_scale: true,
            show_labels: true,
            edge_opacity: 0.6,
            min_depth_color: 0.0,
            max_depth_color: 100.0,
            node_scale: 1.0,
            invert_scroll_zoom: false,
        }
    }
}

/// What the colour legend shows. Built from the same values passed to the
/// renderer, so the legend cannot disagree with the canvas.
#[derive(Clone, Debug, PartialEq)]
pub struct LegendInfo {
    /// Mode actually used to colour segments.
    pub mode: ColorMode,
    /// The requested mode when the visible graph has no values for it and the
    /// renderer fell back to a uniform colour.
    pub unavailable: Option<ColorMode>,
    /// Values mapped onto the two ends of the colour ramp.
    pub range: (f32, f32),
    /// True when the range was fitted to the visible data.
    pub fitted: bool,
    /// Visible segments without a value for the active mode.
    pub missing_values: usize,
    pub missing_color: Color32,
    /// Canvas background the colormap slice is chosen for.
    pub canvas_background: Color32,
}

impl Default for LegendInfo {
    fn default() -> Self {
        Self {
            mode: ColorMode::Uniform,
            unavailable: None,
            range: (0.0, 1.0),
            fitted: false,
            missing_values: 0,
            missing_color: Color32::GRAY,
            canvas_background: ThemePreset::Graphite.canvas_background(),
        }
    }
}

pub fn display_panel(ui: &mut Ui, opts: &mut DisplayOptions, legend: &LegendInfo) -> bool {
    let mut changed = false;

    section(ui, "Color", |ui| {
        ui.label("Color segments by");
        egui::ComboBox::from_id_salt("color_mode")
            .width(ui.available_width())
            .selected_text(opts.color_mode.label())
            .show_ui(ui, |ui| {
                for mode in [
                    ColorMode::Depth,
                    ColorMode::Length,
                    ColorMode::Uniform,
                    ColorMode::ReadCount,
                ] {
                    changed |= ui
                        .selectable_value(&mut opts.color_mode, mode.clone(), mode.label())
                        .changed();
                }
            });

        if let Some(mode) = &legend.unavailable {
            ui.add_space(2.0);
            notice(
                ui,
                &format!(
                    "No visible segment has a {} value, so segments use a uniform color. Your choice is kept for graphs that have them.",
                    mode.value_name()
                ),
            );
        }

        if matches!(opts.color_mode, ColorMode::Depth | ColorMode::ReadCount)
            && legend.unavailable.is_none()
        {
            let was_auto = opts.auto_color_scale;
            changed |= ui
                .checkbox(&mut opts.auto_color_scale, "Fit scale to visible data")
                .on_hover_text(
                    "Uses the 2nd–98th percentile of visible segments so a few outliers do not flatten the colors.",
                )
                .changed();
            if was_auto && !opts.auto_color_scale {
                // Start the manual range from what is on screen, so switching
                // modes does not make the colours jump.
                (opts.min_depth_color, opts.max_depth_color) = legend.range;
            }
            ui.add_enabled_ui(!opts.auto_color_scale, |ui| {
                Grid::new("color_range_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Minimum");
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut opts.min_depth_color, 0.0..=100_000.0)
                                    .logarithmic(true)
                                    .smallest_positive(0.1),
                            )
                            .changed();
                        ui.end_row();
                        ui.label("Maximum");
                        changed |= ui
                            .add(
                                egui::Slider::new(&mut opts.max_depth_color, 1.0..=10_000_000.0)
                                    .logarithmic(true),
                            )
                            .changed();
                        ui.end_row();
                    });
            });
        }
        ui.add_space(4.0);
        draw_legend(ui, legend);
    });

    ui.add_space(8.0);
    section(ui, "Graph", |ui| {
        changed |= ui
            .checkbox(&mut opts.show_labels, "Show segment labels")
            .changed();
        ui.label("Segment thickness");
        changed |= ui
            .add(egui::Slider::new(&mut opts.node_scale, 0.2..=5.0))
            .changed();
        ui.label("Link opacity");
        changed |= ui
            .add(egui::Slider::new(&mut opts.edge_opacity, 0.0..=1.0))
            .changed();
    });

    changed
}

// ── GFA metadata overlays ────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAction {
    FocusPath(usize),
    SelectPath(usize),
    FocusWalk(usize),
    SelectWalk(usize),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayOptions {
    pub selected_path: Option<usize>,
    pub selected_walk: Option<usize>,
    pub show_containments: bool,
    pub path_query: String,
    pub walk_query: String,
}

pub fn overlays_panel(
    ui: &mut Ui,
    gfa: &GfaGraph,
    opts: &mut OverlayOptions,
) -> (bool, Option<OverlayAction>) {
    let mut changed = false;
    let mut action = None;

    if !gfa.containments.is_empty() {
        section(ui, "Containments", |ui| {
            changed |= ui
                .checkbox(
                    &mut opts.show_containments,
                    format!("Show {} containments", format_count(gfa.containments.len())),
                )
                .changed();
            hint(
                ui,
                "Dotted connectors attach at the recorded position inside the container segment.",
            );
        });
        ui.add_space(8.0);
    }

    if !gfa.paths.is_empty() {
        section(ui, "Path overlay", |ui| {
            if let Some(index) = opts.selected_path
                && let Some(path) = gfa.paths.get(index)
            {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(path.name.as_ref()).strong());
                    if ui.small_button("Clear").clicked() {
                        opts.selected_path = None;
                        changed = true;
                    }
                });
                hint(
                    ui,
                    &format!("{} oriented steps", format_count(path.steps.len())),
                );
                ui.horizontal(|ui| {
                    if ui.small_button("Focus").clicked() {
                        action = Some(OverlayAction::FocusPath(index));
                    }
                    if ui.small_button("Select segments").clicked() {
                        action = Some(OverlayAction::SelectPath(index));
                    }
                });
                ui.add_space(5.0);
            }

            ui.add(
                egui::TextEdit::singleline(&mut opts.path_query).hint_text("Filter path names…"),
            );
            let query = opts.path_query.trim();
            ScrollArea::vertical().max_height(145.0).show(ui, |ui| {
                for (index, path) in gfa
                    .paths
                    .iter()
                    .enumerate()
                    .filter(|(_, path)| contains_ignore_ascii_case(path.name.as_ref(), query))
                    .take(20)
                {
                    if ui
                        .selectable_label(
                            opts.selected_path == Some(index),
                            format!("{}  ·  {} steps", path.name.as_ref(), path.steps.len()),
                        )
                        .clicked()
                    {
                        opts.selected_path = Some(index);
                        changed = true;
                    }
                }
            });
            hint(
                ui,
                "Showing up to 20 matches. Type part of a name to narrow the list.",
            );
        });
        ui.add_space(8.0);
    }

    if !gfa.walks.is_empty() {
        section(ui, "Walk overlay", |ui| {
            if let Some(index) = opts.selected_walk
                && let Some(walk) = gfa.walks.get(index)
            {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(walk_label(walk)).strong());
                    if ui.small_button("Clear").clicked() {
                        opts.selected_walk = None;
                        changed = true;
                    }
                });
                hint(
                    ui,
                    &format!("{} oriented steps", format_count(walk.steps.len())),
                );
                ui.horizontal(|ui| {
                    if ui.small_button("Focus").clicked() {
                        action = Some(OverlayAction::FocusWalk(index));
                    }
                    if ui.small_button("Select segments").clicked() {
                        action = Some(OverlayAction::SelectWalk(index));
                    }
                });
                ui.add_space(5.0);
            }

            ui.add(
                egui::TextEdit::singleline(&mut opts.walk_query)
                    .hint_text("Filter sample / sequence…"),
            );
            let query = opts.walk_query.trim();
            let haplotype_query = query.parse::<usize>().ok();
            ScrollArea::vertical().max_height(145.0).show(ui, |ui| {
                for (index, walk) in gfa
                    .walks
                    .iter()
                    .enumerate()
                    .filter(|(_, walk)| {
                        contains_ignore_ascii_case(walk.sample_id.as_ref(), query)
                            || contains_ignore_ascii_case(walk.sequence_id.as_ref(), query)
                            || haplotype_query
                                .is_some_and(|haplotype| walk.haplotype_index == haplotype)
                    })
                    .take(20)
                {
                    if ui
                        .selectable_label(
                            opts.selected_walk == Some(index),
                            format!("{}  ·  {} steps", walk_label(walk), walk.steps.len()),
                        )
                        .clicked()
                    {
                        opts.selected_walk = Some(index);
                        changed = true;
                    }
                }
            });
            hint(
                ui,
                "Showing up to 20 matches. Search by sample, haplotype or sequence.",
            );
        });
    }

    (changed, action)
}

fn walk_label(walk: &crate::gfa::Walk) -> String {
    let coordinates = match (walk.sequence_start, walk.sequence_end) {
        (Some(start), Some(end)) => format!(":{start}-{end}"),
        _ => String::new(),
    };
    format!(
        "{} · h{} · {}{}",
        walk.sample_id.as_ref(),
        walk.haplotype_index,
        walk.sequence_id.as_ref(),
        coordinates
    )
}

// ── Stats Panel ───────────────────────────────────────────────────────────────

pub fn stats_panel(ui: &mut Ui, stats: &AssemblyStats, view_graph: &ViewGraph) {
    section(ui, "Overview", |ui| {
        Grid::new("stats_grid")
            .num_columns(2)
            .spacing([16.0, 7.0])
            .show(ui, |ui| {
                let mut row = |label: &str, value: String| {
                    ui.label(RichText::new(label).color(ui.visuals().weak_text_color()));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(value).monospace().strong());
                    });
                    ui.end_row();
                };

                row("GFA version", stats.gfa_version.label().to_string());
                row("Segments shown", format_count(view_graph.node_count()));
                row("Segments total", format_count(stats.num_segments));
                row("Connections shown", format_count(view_graph.edge_count()));
                row("Links total", format_count(stats.num_links));
                if stats.num_jumps > 0 {
                    row("Jumps", format_count(stats.num_jumps));
                }
                if stats.num_containments > 0 {
                    row("Containments", format_count(stats.num_containments));
                }
                if stats.num_paths > 0 {
                    row("Paths", format_count(stats.num_paths));
                }
                if stats.num_walks > 0 {
                    row("Walks", format_count(stats.num_walks));
                }
                row("Total length", format_bp(stats.total_length));
                row("N50", format_bp(stats.n50));
                row("L50", format_count(stats.l50));
                row("Longest", format_bp(stats.max_length));
                row("Shortest", format_bp(stats.min_length));
                if stats.mean_depth > 0.0 {
                    row("Mean coverage", format!("{:.1}×", stats.mean_depth));
                }
            });
    });
}

// ── Component table ──────────────────────────────────────────────────────────

/// Sortable columns of the component table. Sorting is local to the table;
/// it never rebuilds the graph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ComponentColumn {
    /// The component's rank in the graph order (`#1`, `#2`, …).
    #[default]
    Rank,
    Kind,
    Segments,
    Length,
    Coverage,
    Reads,
}

impl ComponentColumn {
    fn heading(self) -> &'static str {
        match self {
            Self::Rank => "#",
            Self::Kind => "Type",
            Self::Segments => "Segs",
            Self::Length => "Length",
            Self::Coverage => "Cov.",
            Self::Reads => "Reads",
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Rank => "Rank in the graph order (Filters → Top N components)",
            Self::Kind => "Topology",
            Self::Segments => "Number of segments",
            Self::Length => "Total sequence length",
            Self::Coverage => "Mean depth / coverage",
            Self::Reads => "Total read count",
        }
    }

    fn numeric(self) -> bool {
        self != Self::Kind
    }

    /// Larger-is-more-interesting columns start in descending order.
    fn default_descending(self) -> bool {
        !matches!(self, Self::Rank | Self::Kind)
    }
}

/// A parsed component search query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentQuery<'a> {
    All,
    /// `#N` or `N`: the component ranked N (1-based).
    Rank(usize),
    /// Case-insensitive match on the topology label.
    Text(&'a str),
}

impl<'a> ComponentQuery<'a> {
    pub fn parse(query: &'a str) -> Self {
        let query = query.trim();
        let digits = query.strip_prefix('#').unwrap_or(query).trim();
        if digits.is_empty() {
            Self::All
        } else if digits.bytes().all(|byte| byte.is_ascii_digit()) {
            digits.parse().map_or(Self::Rank(0), Self::Rank)
        } else {
            Self::Text(query)
        }
    }

    pub fn matches(self, index: usize, component: &ComponentSummary) -> bool {
        match self {
            Self::All => true,
            Self::Rank(rank) => index + 1 == rank,
            Self::Text(text) => contains_ignore_ascii_case(component.kind.label(), text),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ComponentTableKey {
    components_ptr: usize,
    components_len: usize,
    sort: ComponentColumn,
    descending: bool,
    query: String,
}

/// Local sort state plus the filtered/sorted row order, rebuilt only when the
/// graph, query or sort changes.
#[derive(Default)]
pub struct ComponentTableState {
    pub sort: ComponentColumn,
    pub descending: bool,
    key: Option<ComponentTableKey>,
    rows: Vec<usize>,
    has_depth: bool,
    has_reads: bool,
}

impl ComponentTableState {
    /// Click on a column heading: toggle the direction or pick a new column.
    pub fn click_heading(&mut self, column: ComponentColumn) {
        if self.sort == column {
            self.descending = !self.descending;
        } else {
            self.sort = column;
            self.descending = column.default_descending();
        }
    }

    /// Rows (indices into `components`) matching `query`, in table order.
    pub fn rows(&mut self, components: &[ComponentSummary], query: &str) -> &[usize] {
        let key = ComponentTableKey {
            components_ptr: components.as_ptr() as usize,
            components_len: components.len(),
            sort: self.sort,
            descending: self.descending,
            query: String::new(),
        };
        let stale = self.key.as_ref().is_none_or(|old| {
            old.components_ptr != key.components_ptr
                || old.components_len != key.components_len
                || old.sort != key.sort
                || old.descending != key.descending
                || old.query != query
        });
        if stale {
            let parsed = ComponentQuery::parse(query);
            self.rows.clear();
            self.rows.extend(
                components
                    .iter()
                    .enumerate()
                    .filter(|(index, component)| parsed.matches(*index, component))
                    .map(|(index, _)| index),
            );
            sort_component_rows(&mut self.rows, components, self.sort, self.descending);
            self.has_depth = components.iter().any(|c| c.mean_depth.is_some());
            self.has_reads = components.iter().any(|c| c.total_read_count.is_some());
            self.key = Some(ComponentTableKey {
                query: query.to_owned(),
                ..key
            });
        }
        &self.rows
    }
}

fn sort_component_rows(
    rows: &mut [usize],
    components: &[ComponentSummary],
    column: ComponentColumn,
    descending: bool,
) {
    use std::cmp::Ordering;
    // Missing values always sort last, whatever the direction.
    fn optional<T: PartialOrd>(a: Option<T>, b: Option<T>, descending: bool) -> Ordering {
        match (a, b) {
            (Some(a), Some(b)) => {
                let order = a.partial_cmp(&b).unwrap_or(Ordering::Equal);
                if descending { order.reverse() } else { order }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
    let directed = |order: Ordering| if descending { order.reverse() } else { order };
    rows.sort_by(|&a, &b| {
        let (ca, cb) = (&components[a], &components[b]);
        let order = match column {
            ComponentColumn::Rank => directed(a.cmp(&b)),
            ComponentColumn::Kind => directed(ca.kind.label().cmp(cb.kind.label())),
            ComponentColumn::Segments => directed(ca.nodes.len().cmp(&cb.nodes.len())),
            ComponentColumn::Length => directed(ca.total_length.cmp(&cb.total_length)),
            ComponentColumn::Coverage => optional(ca.mean_depth, cb.mean_depth, descending),
            ComponentColumn::Reads => {
                optional(ca.total_read_count, cb.total_read_count, descending)
            }
        };
        order.then(a.cmp(&b))
    });
}

/// Draw a bounded, sortable component table. Returns the component to
/// select and focus when the user activates a row.
pub fn component_table(
    ui: &mut Ui,
    components: &[ComponentSummary],
    query: &mut String,
    page: &mut usize,
    state: &mut ComponentTableState,
) -> Option<Vec<usize>> {
    const PAGE_SIZE: usize = 12;
    const ROW_HEIGHT: f32 = 21.0;
    const PADDING: f32 = 8.0;
    let mut focus = None;

    ui.horizontal(|ui| {
        ui.label("Find");
        if ui
            .add(
                egui::TextEdit::singleline(query)
                    .desired_width(f32::INFINITY)
                    .hint_text("#12, circular, linear, branched…"),
            )
            .changed()
        {
            *page = 0;
        }
    });
    hint(
        ui,
        "Click a heading to sort, or a row to select and focus that component.",
    );
    ui.add_space(4.0);

    let rows = state.rows(components, query.as_str()).to_vec();
    let mut columns = vec![
        ComponentColumn::Rank,
        ComponentColumn::Kind,
        ComponentColumn::Segments,
        ComponentColumn::Length,
    ];
    if state.has_depth {
        columns.push(ComponentColumn::Coverage);
    }
    if state.has_reads {
        columns.push(ComponentColumn::Reads);
    }

    let page_count = rows.len().div_ceil(PAGE_SIZE).max(1);
    *page = (*page).min(page_count - 1);
    let page_rows =
        &rows[(*page * PAGE_SIZE).min(rows.len())..rows.len().min((*page + 1) * PAGE_SIZE)];

    let cell_font = FontId::monospace(12.0);
    let heading_font = FontId::proportional(12.0);
    let text_color = ui.visuals().text_color();
    let weak_color = ui.visuals().weak_text_color();
    let strong_color = ui.visuals().strong_text_color();

    let cell_text =
        |column: ComponentColumn, index: usize, component: &ComponentSummary| match column {
            ComponentColumn::Rank => format!("#{}", index + 1),
            ComponentColumn::Kind => component.kind.label().to_owned(),
            ComponentColumn::Segments => format_count(component.nodes.len()),
            ComponentColumn::Length => format_bp(component.total_length),
            ComponentColumn::Coverage => component
                .mean_depth
                .map_or_else(|| "—".to_owned(), |depth| format!("{depth:.1}×")),
            ComponentColumn::Reads => component
                .total_read_count
                .map_or_else(|| "—".to_owned(), |count| format_compact(count as f64)),
        };

    // Lay out every visible cell once to size the columns.
    let painter = ui.painter().clone();
    let headings: Vec<_> = columns
        .iter()
        .map(|column| {
            painter.layout_no_wrap(
                column.heading().to_owned(),
                heading_font.clone(),
                strong_color,
            )
        })
        .collect();
    let cells: Vec<Vec<Arc<egui::Galley>>> = page_rows
        .iter()
        .map(|&index| {
            columns
                .iter()
                .map(|&column| {
                    painter.layout_no_wrap(
                        cell_text(column, index, &components[index]),
                        cell_font.clone(),
                        text_color,
                    )
                })
                .collect()
        })
        .collect();
    let arrow_space = 10.0;
    let mut widths: Vec<f32> = columns
        .iter()
        .enumerate()
        .map(|(c, _)| {
            cells
                .iter()
                .map(|row| row[c].size().x)
                .fold(headings[c].size().x + arrow_space, f32::max)
                + PADDING
        })
        .collect();
    let natural: f32 = widths.iter().sum();
    let available = ui.available_width();
    if natural < available {
        // Give spare width to the text column so numbers stay compact.
        widths[1] += available - natural;
    }
    let table_width: f32 = widths.iter().sum();

    ScrollArea::horizontal()
        .id_salt("component_table_scroll")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // Header row.
            let (header_rect, _) =
                ui.allocate_exact_size(egui::vec2(table_width, ROW_HEIGHT), egui::Sense::hover());
            let mut x = header_rect.left();
            for (c, &column) in columns.iter().enumerate() {
                let rect = Rect::from_min_size(
                    Pos2::new(x, header_rect.top()),
                    egui::vec2(widths[c], ROW_HEIGHT),
                );
                x += widths[c];
                let response = ui
                    .interact(
                        rect,
                        ui.id().with(("component_heading", c)),
                        egui::Sense::click(),
                    )
                    .on_hover_text(format!("{} · click to sort", column.tooltip()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let active = state.sort == column;
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        active,
                        column.heading(),
                    )
                });
                if response.hovered() {
                    ui.painter()
                        .rect_filled(rect, 3.0, ui.visuals().widgets.hovered.weak_bg_fill);
                }
                if response.clicked() {
                    state.click_heading(column);
                    *page = 0;
                }
                let galley = headings[c].clone();
                let text_width = galley.size().x;
                let (text_left, arrow_x) = if column.numeric() {
                    let right = rect.right() - PADDING / 2.0;
                    (
                        right - text_width,
                        right - text_width - arrow_space / 2.0 - 1.0,
                    )
                } else {
                    let left = rect.left() + PADDING / 2.0;
                    (left, left + text_width + arrow_space / 2.0 + 1.0)
                };
                ui.painter().galley(
                    Pos2::new(text_left, rect.center().y - galley.size().y / 2.0),
                    galley,
                    strong_color,
                );
                if active {
                    paint_sort_arrow(
                        ui.painter(),
                        Pos2::new(arrow_x, rect.center().y),
                        state.descending,
                        ui.visuals().selection.stroke.color,
                    );
                }
            }
            let separator_y = header_rect.bottom();
            ui.painter().hline(
                header_rect.x_range(),
                separator_y,
                egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
            );

            if page_rows.is_empty() {
                ui.add_space(4.0);
                hint(ui, "No component matches this search.");
            }

            for (r, (&index, row_cells)) in page_rows.iter().zip(&cells).enumerate() {
                let (row_rect, response) = ui
                    .allocate_exact_size(egui::vec2(table_width, ROW_HEIGHT), egui::Sense::click());
                let response = response
                    .on_hover_text(format!("Select and focus component #{}", index + 1))
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!("Component #{}", index + 1),
                    )
                });
                if response.hovered() {
                    ui.painter().rect_filled(
                        row_rect,
                        3.0,
                        ui.visuals().widgets.hovered.weak_bg_fill,
                    );
                } else if r % 2 == 1 {
                    ui.painter().rect_filled(
                        row_rect,
                        0.0,
                        ui.visuals().extreme_bg_color.gamma_multiply(0.6),
                    );
                }
                if response.clicked() {
                    focus = Some(components[index].nodes.clone());
                }
                let mut x = row_rect.left();
                for (c, &column) in columns.iter().enumerate() {
                    let galley = row_cells[c].clone();
                    let width = galley.size().x;
                    let left = if column.numeric() {
                        x + widths[c] - PADDING / 2.0 - width
                    } else {
                        x + PADDING / 2.0
                    };
                    let color = if column == ComponentColumn::Rank {
                        weak_color
                    } else {
                        text_color
                    };
                    ui.painter().galley(
                        Pos2::new(left, row_rect.center().y - galley.size().y / 2.0),
                        galley,
                        color,
                    );
                    x += widths[c];
                }
            }
        });

    ui.add_space(5.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(*page > 0, egui::Button::new("Previous"))
            .clicked()
        {
            *page -= 1;
        }
        ui.label(
            RichText::new(format!(
                "Page {} / {} · {} components",
                *page + 1,
                page_count,
                format_count(rows.len())
            ))
            .small()
            .color(weak_color),
        );
        if ui
            .add_enabled(*page + 1 < page_count, egui::Button::new("Next"))
            .clicked()
        {
            *page += 1;
        }
    });
    focus
}

fn paint_sort_arrow(painter: &egui::Painter, center: Pos2, descending: bool, color: Color32) {
    let half = 3.5;
    let points = if descending {
        vec![
            Pos2::new(center.x - half, center.y - 2.0),
            Pos2::new(center.x + half, center.y - 2.0),
            Pos2::new(center.x, center.y + 2.5),
        ]
    } else {
        vec![
            Pos2::new(center.x - half, center.y + 2.0),
            Pos2::new(center.x + half, center.y + 2.0),
            Pos2::new(center.x, center.y - 2.5),
        ]
    };
    painter.add(egui::Shape::convex_polygon(
        points,
        color,
        egui::Stroke::NONE,
    ));
}

// ── Selection Info Panel ──────────────────────────────────────────────────────

/// Hints for the selection gestures, shared by the empty selection panel.
pub const ADD_TO_SELECTION_HINT: &str = "Shift or Ctrl/Cmd + click  Add to selection";

#[allow(clippy::too_many_arguments)]
pub fn selection_panel(
    ui: &mut Ui,
    selection: &Selection,
    summary: &SelectionSummary,
    gfa: &GfaGraph,
    graph: &ViewGraph,
    on_copy_seq: &mut bool,
    on_export_fasta: &mut bool,
    on_select_component: &mut bool,
) {
    if selection.is_empty() {
        section(ui, "No selection", |ui| {
            ui.label(
                RichText::new("Click a segment in Select mode to inspect it.")
                    .color(ui.visuals().weak_text_color()),
            );
            ui.add_space(4.0);
            hint(ui, "S  Select mode");
            hint(ui, ADD_TO_SELECTION_HINT);
            hint(ui, "Drag  Select an area (Shift/Ctrl/Cmd adds)");
        });
        if gfa.sequence_segment_count == 0 {
            ui.add_space(8.0);
            section(ui, "Sequence unavailable", |ui| {
                ui.label(
                    RichText::new(
                        "This graph contains structure and segment lengths, but no embedded nucleotide sequences. Copy and FASTA export are unavailable for .noseq GFA files.",
                    )
                    .color(ui.visuals().weak_text_color()),
                );
            });
        }
        return;
    }

    section(ui, "Summary", |ui| {
        Grid::new("selection_summary")
            .num_columns(2)
            .spacing([16.0, 7.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Segments").color(ui.visuals().weak_text_color()));
                ui.label(
                    RichText::new(format_count(summary.node_count))
                        .monospace()
                        .strong(),
                );
                ui.end_row();
                ui.label(RichText::new("Total length").color(ui.visuals().weak_text_color()));
                ui.label(
                    RichText::new(format_bp(summary.total_length))
                        .monospace()
                        .strong(),
                );
                ui.end_row();
            });
    });

    if let Some((min_d, avg_d, max_d)) = summary.depth {
        ui.add_space(8.0);
        section(ui, "Depth / coverage", |ui| {
            Grid::new("selection_depth")
                .num_columns(3)
                .spacing([12.0, 6.0])
                .show(ui, |ui| {
                    for (label, value) in [("Min", min_d), ("Mean", avg_d), ("Max", max_d)] {
                        ui.label(RichText::new(label).color(ui.visuals().weak_text_color()));
                        ui.label(RichText::new(format!("{value:.2}×")).monospace().strong());
                    }
                    ui.end_row();
                });
        });
    }

    // Show details for single-node selection.
    if selection.node_count() == 1
        && let Some(&ni) = selection.nodes.iter().next()
        && let Some(node) = graph.nodes.get(ni)
        && let Some(seg) = gfa.segments.get(node.seg_idx)
    {
        ui.add_space(8.0);
        section(ui, "Segment details", |ui| {
            Grid::new("sel_grid")
                .num_columns(2)
                .spacing([14.0, 7.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Name").color(ui.visuals().weak_text_color()));
                    ui.label(RichText::new(node.name.as_ref()).monospace().strong());
                    ui.end_row();
                    ui.label(RichText::new("Length").color(ui.visuals().weak_text_color()));
                    ui.label(RichText::new(format_bp(node.length)).monospace());
                    ui.end_row();
                    if let Some(d) = node.depth {
                        ui.label(RichText::new("Coverage").color(ui.visuals().weak_text_color()));
                        ui.label(RichText::new(format!("{d:.2}×")).monospace());
                        ui.end_row();
                    }
                    if let Some(rc) = node.read_count {
                        ui.label(RichText::new("Read count").color(ui.visuals().weak_text_color()));
                        ui.label(RichText::new(format_count(rc as usize)).monospace());
                        ui.end_row();
                    }
                });

            // Sequence preview.
            let seq = seg.sequence(&gfa.mmap);
            if !seq.is_empty() {
                ui.add_space(7.0);
                hint(ui, "Sequence preview · first 80 bp");
                let preview = String::from_utf8_lossy(&seq[..seq.len().min(80)]);
                ScrollArea::horizontal().show(ui, |ui| {
                    ui.label(RichText::new(preview.as_ref()).monospace().small());
                });
            }
        });
    }

    ui.add_space(8.0);
    let has_selected_sequence = summary.sequence_count > 0;
    let unavailable_reason = if gfa.sequence_segment_count == 0 {
        "This graph contains no embedded nucleotide sequences. Sequence actions are unavailable for .noseq GFA files."
    } else {
        "The current selection contains no embedded nucleotide sequence."
    };
    if !has_selected_sequence {
        section(ui, "Sequence unavailable", |ui| {
            ui.label(RichText::new(unavailable_reason).color(ui.visuals().weak_text_color()));
        });
        ui.add_space(8.0);
    } else if summary.sequence_count < summary.node_count {
        hint(
            ui,
            &format!(
                "{} of {} selected segments contain sequence; FASTA export skips the others.",
                format_count(summary.sequence_count),
                format_count(summary.node_count)
            ),
        );
        ui.add_space(4.0);
    }

    let copy_response = ui
        .add_enabled(
            has_selected_sequence,
            egui::Button::new("Copy sequence").min_size(egui::vec2(ui.available_width(), 30.0)),
        )
        .on_disabled_hover_text(unavailable_reason);
    if copy_response.clicked() {
        *on_copy_seq = true;
    }
    let export_response = ui
        .add_enabled(
            has_selected_sequence,
            egui::Button::new("Export FASTA…").min_size(egui::vec2(ui.available_width(), 30.0)),
        )
        .on_disabled_hover_text(unavailable_reason);
    if export_response.clicked() {
        *on_export_fasta = true;
    }
    if ui
        .add_sized(
            [ui.available_width(), 30.0],
            egui::Button::new("Select entire component"),
        )
        .clicked()
    {
        *on_select_component = true;
    }
}

// ── Legend ────────────────────────────────────────────────────────────────────

/// Text under the colour ramp: low, middle (geometric mean, since the scale
/// is logarithmic) and high labels.
pub fn legend_labels(legend: &LegendInfo) -> Option<[String; 3]> {
    let (lo, hi) = legend.range;
    let mid = (lo.max(0.1) * hi.max(0.1)).sqrt();
    let format = |value: f32| match legend.mode {
        ColorMode::Depth => format_depth(value),
        ColorMode::ReadCount => format_compact(value as f64),
        ColorMode::Length => format_bp(value.max(0.0).round() as usize),
        ColorMode::Uniform => String::new(),
    };
    (legend.mode != ColorMode::Uniform).then(|| [format(lo), format(mid), format(hi)])
}

pub fn draw_legend(ui: &mut Ui, legend: &LegendInfo) {
    match legend.mode {
        ColorMode::Depth | ColorMode::ReadCount => {
            let background = legend.canvas_background;
            color_ramp(ui, |t| crate::render::depth_color_on(t, background));
        }
        ColorMode::Length => {
            let background = legend.canvas_background;
            color_ramp(ui, |t| crate::render::length_color_on(t, background));
        }
        ColorMode::Uniform => {
            hint(ui, "All segments use the same color.");
            return;
        }
    }
    if let Some(labels) = legend_labels(legend) {
        let font = FontId::proportional(11.0);
        let color = ui.visuals().weak_text_color();
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 14.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            &labels[0],
            font.clone(),
            color,
        );
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            &labels[1],
            font.clone(),
            color,
        );
        painter.text(
            rect.right_center(),
            Align2::RIGHT_CENTER,
            &labels[2],
            font,
            color,
        );
    }
    let scale = if legend.fitted {
        "Log scale · fitted to visible segments (2nd–98th percentile)"
    } else {
        "Log scale · manual range"
    };
    hint(ui, scale);
    if legend.missing_values > 0 {
        ui.horizontal(|ui| {
            let (swatch, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(swatch, 2.0, legend.missing_color);
            hint(
                ui,
                &format!(
                    "No {} · {} segments",
                    legend.mode.value_name(),
                    format_count(legend.missing_values)
                ),
            );
        });
    }
}

fn color_ramp(ui: &mut Ui, color: impl Fn(f32) -> Color32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 9.0), egui::Sense::hover());
    let steps = 48;
    for i in 0..steps {
        let x0 = egui::lerp(rect.x_range(), i as f32 / steps as f32);
        let x1 = egui::lerp(rect.x_range(), (i + 1) as f32 / steps as f32);
        ui.painter().rect_filled(
            egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom())),
            if i == 0 || i + 1 == steps { 2.0 } else { 0.0 },
            color(i as f32 / (steps - 1) as f32),
        );
    }
}

// ── Empty, error and drop states ─────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyStateAction {
    File,
    Example,
    Recent(usize),
}

pub struct EmptyState<'a> {
    pub recent_files: &'a [PathBuf],
    /// Browser build: explain the browser limits instead of listing recent files.
    pub web: bool,
    /// A load is in progress; actions are disabled.
    pub busy: bool,
    pub status: &'a str,
}

pub struct CardResponse<A> {
    pub action: Option<A>,
    /// Screen rectangle of the primary "open" button (the browser opens its
    /// file picker from the original pointer event).
    pub open_button: Option<Rect>,
}

/// Lay out a centered card; its height is remembered to center it vertically.
fn centered_card<R>(
    ui: &mut Ui,
    key: &str,
    accent: Option<Color32>,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let available = ui.available_rect_before_wrap();
    let height_id = egui::Id::new(("graphite_card_height", key));
    let last_height = ui
        .data(|data| data.get_temp::<f32>(height_id))
        .unwrap_or(360.0);
    let width = (available.width() - 32.0).clamp(220.0, 460.0);
    let top = (available.center().y - last_height / 2.0).max(available.top() + 16.0);
    let rect = Rect::from_min_max(
        Pos2::new(available.center().x - width / 2.0, top),
        Pos2::new(available.center().x + width / 2.0, available.bottom()),
    );
    let visuals = ui.visuals().clone();
    let inner = ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        egui::Frame::new()
            .fill(visuals.panel_fill)
            .stroke(egui::Stroke::new(
                1.0,
                accent.unwrap_or(visuals.widgets.noninteractive.bg_stroke.color),
            ))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::same(22))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                add(ui)
            })
    });
    let height = inner.inner.response.rect.height();
    if (height - last_height).abs() > 0.5 {
        ui.data_mut(|data| data.insert_temp(height_id, height));
        ui.ctx().request_repaint();
    }
    inner.inner.inner
}

fn wide_button(ui: &mut Ui, text: RichText, primary: bool) -> egui::Response {
    let mut button = egui::Button::new(text).min_size(egui::vec2(ui.available_width(), 34.0));
    if primary {
        button = button.fill(ui.visuals().selection.bg_fill);
    }
    ui.add(button)
}

/// Landing card shown before a graph is loaded.
pub fn empty_state(ui: &mut Ui, state: &EmptyState<'_>) -> CardResponse<EmptyStateAction> {
    let mut response = CardResponse {
        action: None,
        open_button: None,
    };
    centered_card(ui, "empty_state", None, |ui| {
        ui.label(RichText::new("Graphite").size(26.0).strong());
        ui.label(
            RichText::new("Explore GFA assembly graphs: layout, coverage, paths and components.")
                .color(ui.visuals().weak_text_color()),
        );
        ui.add_space(14.0);
        ui.add_enabled_ui(!state.busy, |ui| {
            let open = wide_button(ui, RichText::new("Open GFA…").strong(), true);
            response.open_button = Some(open.rect);
            if open.clicked() {
                response.action = Some(EmptyStateAction::File);
            }
            ui.add_space(2.0);
            let example = wide_button(
                ui,
                RichText::new(if state.web {
                    "Open example graph"
                } else {
                    "Open example graph…"
                }),
                false,
            );
            let example = if state.web {
                example
            } else {
                example.on_hover_text("Saves a small example GFA where you choose, then opens it.")
            };
            if example.clicked() {
                response.action = Some(EmptyStateAction::Example);
            }
        });
        ui.add_space(8.0);
        hint(
            ui,
            "You can also drop a .gfa, .gfa.gz or saved session file anywhere on this window.",
        );
        if state.busy {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(state.status).color(ui.visuals().weak_text_color()));
            });
        }

        if state.web {
            ui.add_space(12.0);
            ui.label(RichText::new("In the browser").small().strong());
            hint(
                ui,
                "Files are read locally and never uploaded. Browser limits: GFA files up to 256 MiB, 500,000 segments and 1,000,000 links. Use desktop Graphite for larger graphs.",
            );
        } else if !state.recent_files.is_empty() {
            ui.add_space(14.0);
            ui.label(
                RichText::new("RECENT FILES")
                    .small()
                    .strong()
                    .color(ui.visuals().selection.stroke.color),
            );
            ui.add_space(2.0);
            ui.add_enabled_ui(!state.busy, |ui| {
                for (index, path) in state.recent_files.iter().take(6).enumerate() {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let folder = path
                        .parent()
                        .map(|parent| parent.display().to_string())
                        .unwrap_or_default();
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        &name,
                        0.0,
                        egui::TextFormat::simple(
                            FontId::proportional(13.0),
                            ui.visuals().text_color(),
                        ),
                    );
                    if !folder.is_empty() {
                        job.append(
                            &format!("  {folder}"),
                            0.0,
                            egui::TextFormat::simple(
                                FontId::proportional(11.0),
                                ui.visuals().weak_text_color(),
                            ),
                        );
                    }
                    job.wrap =
                        egui::text::TextWrapping::truncate_at_width(ui.available_width() - 12.0);
                    if ui
                        .add(egui::Button::new(job).frame(false))
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        response.action = Some(EmptyStateAction::Recent(index));
                    }
                }
            });
        }
    });
    response
}

/// Card shown when a graph could not be opened and nothing else is loaded.
pub fn error_state(ui: &mut Ui, theme: ThemePreset, message: &str) -> CardResponse<()> {
    let mut response = CardResponse {
        action: None,
        open_button: None,
    };
    let error = theme.error_color();
    centered_card(ui, "error_state", Some(error), |ui| {
        ui.label(
            RichText::new("Could not open this graph")
                .size(20.0)
                .strong()
                .color(error),
        );
        ui.add_space(6.0);
        ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(message).color(ui.visuals().text_color()))
                    .selectable(true),
            );
        });
        ui.add_space(6.0);
        hint(
            ui,
            "Graphite reads GFA 1 graphs (plain or gzip-compressed). Settings → Show parser diagnostics lists skipped records for graphs that do load.",
        );
        ui.add_space(12.0);
        let open = wide_button(ui, RichText::new("Open another file…").strong(), true);
        response.open_button = Some(open.rect);
        if open.clicked() {
            response.action = Some(());
        }
    });
    response
}

/// Full-window hint while files are dragged over the application.
pub fn drop_overlay(ctx: &egui::Context, theme: ThemePreset) {
    if ctx.input(|input| input.raw.hovered_files.is_empty()) {
        return;
    }
    let rect = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::new("graphite_drop_overlay"),
    ));
    let background = theme.canvas_background();
    painter.rect_filled(
        rect,
        0.0,
        Color32::from_rgba_unmultiplied(background.r(), background.g(), background.b(), 215),
    );
    let accent = ctx.global_style().visuals.selection.stroke.color;
    painter.rect_stroke(
        rect.shrink(18.0),
        12.0,
        egui::Stroke::new(2.0, accent),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Drop to open",
        FontId::proportional(24.0),
        theme.canvas_foreground(),
    );
}

// ── Formatting ───────────────────────────────────────────────────────────────

pub fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

/// Depth/coverage label with precision that suits its magnitude.
pub fn format_depth(value: f32) -> String {
    if value >= 10_000.0 {
        format!("{}×", format_compact(value as f64))
    } else if value >= 10.0 {
        format!("{value:.0}×")
    } else if value >= 1.0 {
        format!("{value:.1}×")
    } else {
        format!("{value:.2}×")
    }
}

/// Compact count label such as `950`, `12.5k` or `3.1M`.
pub fn format_compact(value: f64) -> String {
    let value = value.max(0.0);
    if value >= 1e9 {
        format!("{:.1}G", value / 1e9)
    } else if value >= 1e6 {
        format!("{:.1}M", value / 1e6)
    } else if value >= 1e4 {
        format!("{:.1}k", value / 1e3)
    } else {
        format!("{value:.0}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ComponentKind;

    fn component(
        kind: ComponentKind,
        segments: usize,
        length: usize,
        depth: Option<f64>,
    ) -> ComponentSummary {
        ComponentSummary {
            nodes: (0..segments).collect(),
            kind,
            total_length: length,
            mean_depth: depth,
            total_read_count: None,
        }
    }

    #[test]
    fn lengths_parse_with_units_and_format_losslessly() {
        assert_eq!(parse_length("1500"), Some(1500.0));
        assert_eq!(parse_length("1,500 bp"), Some(1500.0));
        assert_eq!(parse_length("1.5k"), Some(1500.0));
        assert_eq!(parse_length("1.5 kbp"), Some(1500.0));
        assert_eq!(parse_length("2 Mbp"), Some(2_000_000.0));
        assert_eq!(parse_length("2mb"), Some(2_000_000.0));
        assert_eq!(parse_length("3G"), Some(3e9));
        assert_eq!(parse_length("bp"), None);
        assert_eq!(parse_length("-5"), None);
        assert_eq!(parse_length("abc"), None);
        for value in [
            0_u64,
            7,
            999,
            1000,
            1500,
            1234,
            1_234_567,
            2_000_000,
            3_000_000_001,
        ] {
            let text = format_length_exact(value);
            assert_eq!(parse_length(&text), Some(value as f64), "{text}");
        }
        assert_eq!(format_length_exact(1500), "1.5 kbp");
        assert_eq!(format_length_exact(2_000_000), "2 Mbp");
    }

    #[test]
    fn component_search_matches_rank_numbers_and_topology() {
        let components = [
            component(ComponentKind::Linear, 3, 300, None),
            component(ComponentKind::Circular, 1, 100, None),
        ];
        let matching = |query: &str| {
            let parsed = ComponentQuery::parse(query);
            components
                .iter()
                .enumerate()
                .filter(|(index, component)| parsed.matches(*index, component))
                .map(|(index, _)| index + 1)
                .collect::<Vec<_>>()
        };
        assert_eq!(matching("#2"), vec![2]);
        assert_eq!(matching(" 2 "), vec![2]);
        assert_eq!(matching("# 1"), vec![1]);
        assert_eq!(matching("#12"), Vec::<usize>::new());
        assert_eq!(matching("circ"), vec![2]);
        assert_eq!(matching("LINEAR"), vec![1]);
        assert_eq!(matching("#"), vec![1, 2]);
        assert_eq!(matching(""), vec![1, 2]);
    }

    #[test]
    fn component_table_sorts_locally_and_caches_rows() {
        let components = [
            component(ComponentKind::Linear, 3, 300, Some(5.0)),
            component(ComponentKind::Circular, 1, 900, None),
            component(ComponentKind::Branched, 7, 100, Some(50.0)),
        ];
        let mut state = ComponentTableState::default();
        assert_eq!(state.rows(&components, ""), &[0, 1, 2]);
        state.click_heading(ComponentColumn::Length);
        assert!(state.descending);
        assert_eq!(state.rows(&components, ""), &[1, 0, 2]);
        state.click_heading(ComponentColumn::Length);
        assert_eq!(state.rows(&components, ""), &[2, 0, 1]);
        state.click_heading(ComponentColumn::Coverage);
        // Missing coverage sorts last in either direction.
        assert_eq!(state.rows(&components, ""), &[2, 0, 1]);
        state.click_heading(ComponentColumn::Coverage);
        assert_eq!(state.rows(&components, ""), &[0, 2, 1]);
        assert_eq!(state.rows(&components, "#3"), &[2]);
    }

    #[test]
    fn status_tone_follows_message_wording() {
        assert_eq!(
            status_tone("Loading failed: no such file"),
            StatusTone::Error
        );
        assert_eq!(status_tone("Could not load graph: bad"), StatusTone::Error);
        assert_eq!(
            status_tone("Loaded 7 segments, 8 links, 0 warnings."),
            StatusTone::Success
        );
        assert_eq!(status_tone("Updating filtered graph…"), StatusTone::Neutral);
    }
}
