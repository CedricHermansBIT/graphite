//! Platform-independent application state and interaction helpers.
//!
//! Native and browser frontends keep only their I/O, scheduling and persistence
//! adapters. Shared graph-view state lives here so behavior cannot drift between
//! the two applications.

use web_time::{Duration, Instant};

use egui::containers::panel::Panel;
use egui::{Context, Key, Modifiers, Pos2, Rect, Response, Vec2};

use crate::{
    export::{AssemblyStats, FigureOptions, copy_sequence_to_clipboard},
    filter::{ColorMode, FilterParams},
    gfa::GfaGraph,
    graph::ViewGraph,
    history::{History, PendingEdit},
    layout::{Layout, ReuseReport},
    render::{
        FrameOptions, RenderCache, RenderParams, draw_color_legend, draw_gfa_overlays,
        draw_graph_frame, draw_hover_card, hit_test_node_cached, legend_rect,
    },
    selection::{Selection, SelectionSummary, SelectionSummaryCache},
    ui::{
        ComponentTableState, DisplayOptions, LegendInfo, OverlayAction, OverlayOptions,
        ThemePreset, component_table, display_panel, filter_panel, overlays_panel, panel_block,
        selection_panel, stats_panel, status_color,
    },
    visuals::{configure_style, draw_minimap, minimap_rect},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum InteractionMode {
    Pan,
    Select,
    Grab,
}

#[derive(Clone, Copy)]
pub(crate) enum OutputKind {
    Svg,
    Png,
    Fasta,
    Csv,
    Session,
}

/// Colour-scale ranges fitted to the visible graph.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ColorRanges {
    /// `None` when no visible segment has a depth value.
    pub(crate) depth: Option<(f32, f32)>,
    /// `None` when no visible segment has a read count.
    pub(crate) read_count: Option<(f32, f32)>,
    pub(crate) length: Option<(f32, f32)>,
    /// Visible segments, and those lacking a depth or read count.
    pub(crate) nodes: usize,
    pub(crate) missing_depth: usize,
    pub(crate) missing_read_count: usize,
}

/// Lower and upper quantiles used for auto-fitted colour scales.
pub(crate) const COLOR_RANGE_QUANTILES: (f32, f32) = (0.02, 0.98);

impl ColorRanges {
    pub(crate) fn from_graph(graph: &ViewGraph) -> Self {
        let mut depth = Vec::new();
        let mut read_count = Vec::new();
        let mut length = Vec::with_capacity(graph.nodes.len());
        for node in &graph.nodes {
            if let Some(value) = node.depth {
                depth.push(value as f32);
            }
            if let Some(value) = node.read_count {
                read_count.push(value as f32);
            }
            length.push(node.length as f32);
        }
        Self {
            missing_depth: graph.nodes.len() - depth.len(),
            missing_read_count: graph.nodes.len() - read_count.len(),
            nodes: graph.nodes.len(),
            depth: robust_log_range(depth),
            read_count: robust_log_range(read_count),
            length: robust_log_range(length),
        }
    }
}

/// A colour range that ignores outliers: the 2nd–98th percentile of the
/// values, interpolated in log space because the colour maps are logarithmic.
/// Non-positive values cannot be placed on a log scale; they are excluded from
/// the percentiles and render at the low end. Returns `None` without values.
pub(crate) fn robust_log_range(mut values: Vec<f32>) -> Option<(f32, f32)> {
    values.retain(|value| value.is_finite());
    if values.is_empty() {
        return None;
    }
    let mut logs: Vec<f32> = values
        .iter()
        .filter(|&&value| value > 0.0)
        .map(|value| value.ln())
        .collect();
    if logs.is_empty() {
        return Some((0.0, 1.0));
    }
    let lo = quantile(&mut logs, COLOR_RANGE_QUANTILES.0).exp();
    let hi = quantile(&mut logs, COLOR_RANGE_QUANTILES.1).exp();
    if hi > lo * 1.0001 {
        return Some((lo, hi));
    }
    // Nearly constant data: fall back to the full positive range.
    let (min, max) = logs
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &value| {
            (lo.min(value), hi.max(value))
        });
    let (min, max) = (min.exp(), max.exp());
    Some(if max > min * 1.0001 {
        (min, max)
    } else {
        (min, min + 1.0)
    })
}

/// Linear-interpolated quantile; reorders `values`.
fn quantile(values: &mut [f32], q: f32) -> f32 {
    let position = q.clamp(0.0, 1.0) * (values.len() - 1) as f32;
    let index = position.floor() as usize;
    let fraction = position - index as f32;
    let (_, &mut lower, upper) = values.select_nth_unstable_by(index, f32::total_cmp);
    if fraction <= 0.0 || upper.is_empty() {
        return lower;
    }
    let next = upper.iter().copied().fold(f32::INFINITY, f32::min);
    lower + (next - lower) * fraction
}

/// Wheel-forward (positive egui scroll delta) zooms in, as in map viewers and
/// Bandage; `invert` swaps the direction.
pub(crate) fn scroll_zoom_factor(scroll_y: f32, invert: bool) -> f32 {
    let direction = if invert { -1.0 } else { 1.0 };
    (scroll_y * 0.001 * direction).exp()
}

/// Shift and Ctrl/Cmd extend the selection for clicks and rubber bands.
pub(crate) fn is_additive_selection(modifiers: Modifiers) -> bool {
    modifiers.shift || modifiers.command || modifiers.ctrl
}

pub(crate) struct OverlayResolution {
    pub(crate) nodes: Vec<usize>,
    pub(crate) total_steps: usize,
    pub(crate) label: String,
    pub(crate) focus: bool,
}

#[derive(Default)]
pub(crate) struct GrabInteraction {
    pub(crate) target: Option<([f32; 2], usize)>,
    pub(crate) dragging: bool,
}

#[derive(Default)]
pub(crate) struct ShortcutActions {
    pub(crate) undo_redo: Option<bool>,
    pub(crate) copy: bool,
}

#[derive(Default)]
pub(crate) struct CommonMenuActions {
    pub(crate) undo_redo: Option<bool>,
    pub(crate) output: Option<OutputKind>,
    pub(crate) fit: bool,
}

#[derive(Default)]
pub(crate) struct RightPanelActions {
    pub(crate) copy_sequence: bool,
    pub(crate) export_fasta: bool,
    pub(crate) select_component: bool,
    pub(crate) focus_nodes: Option<Vec<usize>>,
}

pub(crate) struct AppCore {
    pub(crate) last_viewport: Option<Rect>,
    pub(crate) render_cache: Option<RenderCache>,
    pub(crate) export_width: u32,
    pub(crate) export_height: u32,
    pub(crate) export_current_view: bool,
    pub(crate) strict_parsing: bool,
    pub(crate) show_diagnostics: bool,
    pub(crate) color_ranges: ColorRanges,
    pub(crate) history: History,
    pub(crate) pending_edit: Option<PendingEdit>,
    pub(crate) pending_rebuild: Option<Instant>,
    pub(crate) applied_filter: FilterParams,
    pub(crate) filter: FilterParams,
    pub(crate) display: DisplayOptions,
    pub(crate) overlays: OverlayOptions,
    pub(crate) selection: Selection,
    pub(crate) zoom: f32,
    pub(crate) pan: Vec2,
    pub(crate) interaction_mode: InteractionMode,
    pub(crate) rubber_start: Option<Pos2>,
    pub(crate) status_msg: String,
    pub(crate) component_query: String,
    pub(crate) component_page: usize,
    pub(crate) pending_focus_nodes: Option<Vec<usize>>,
    pub(crate) show_filter_panel: bool,
    pub(crate) show_display_panel: bool,
    pub(crate) show_overlay_panel: bool,
    pub(crate) show_stats_panel: bool,
    pub(crate) show_selection_panel: bool,
    pub(crate) pending_fit: bool,
    pub(crate) grabbed_phys: Option<usize>,
    pub(crate) grab_offset: [f32; 2],
    pub(crate) grab_world: Option<[f32; 2]>,
    /// Both side panels hidden for a full-width canvas (View menu, `H`).
    pub(crate) side_panels_hidden: bool,
    pub(crate) selection_summary: SelectionSummaryCache,
    pub(crate) component_table: ComponentTableState,
}

impl AppCore {
    pub(crate) fn new(display: DisplayOptions, status_msg: String) -> Self {
        Self {
            last_viewport: None,
            render_cache: None,
            export_width: 2400,
            export_height: 1600,
            export_current_view: false,
            strict_parsing: false,
            show_diagnostics: false,
            color_ranges: ColorRanges::default(),
            history: History::default(),
            pending_edit: None,
            pending_rebuild: None,
            applied_filter: FilterParams::default(),
            filter: FilterParams::default(),
            display,
            overlays: OverlayOptions::default(),
            selection: Selection::default(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            interaction_mode: InteractionMode::Pan,
            rubber_start: None,
            status_msg,
            component_query: String::new(),
            component_page: 0,
            pending_focus_nodes: None,
            show_filter_panel: true,
            show_display_panel: true,
            show_overlay_panel: true,
            show_stats_panel: true,
            show_selection_panel: true,
            pending_fit: false,
            grabbed_phys: None,
            grab_offset: [0.0; 2],
            grab_world: None,
            side_panels_hidden: false,
            selection_summary: SelectionSummaryCache::default(),
            component_table: ComponentTableState::default(),
        }
    }

    pub(crate) fn edit_menu(&mut self, ui: &mut egui::Ui, loaded: bool) -> Option<bool> {
        let mut redo = None;
        ui.menu_button("Edit", |ui| {
            if ui
                .add_enabled(
                    loaded && (self.history.can_undo() || self.pending_edit.is_some()),
                    egui::Button::new("Undo movement  Ctrl/Cmd+Z"),
                )
                .clicked()
            {
                redo = Some(false);
                ui.close();
            }
            if ui
                .add_enabled(
                    loaded && self.history.can_redo(),
                    egui::Button::new("Redo movement  Ctrl/Cmd+Shift+Z"),
                )
                .clicked()
            {
                redo = Some(true);
                ui.close();
            }
        });
        redo
    }

    /// Summary of the current selection, recomputed only when it changes.
    pub(crate) fn selection_summary(
        &mut self,
        gfa: &GfaGraph,
        view: &ViewGraph,
    ) -> SelectionSummary {
        self.selection_summary.get(&self.selection, gfa, view)
    }

    pub(crate) fn fasta_export_state(
        &mut self,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
    ) -> (bool, &'static str) {
        let (Some(gfa), Some(view)) = (gfa, view) else {
            return (false, "Load a graph and select one or more segments first.");
        };
        let has_selected_sequence = self.selection_summary(gfa, view).sequence_count > 0;
        let reason = if self.selection.is_empty() {
            "Select one or more segments before exporting FASTA."
        } else if gfa.sequence_segment_count == 0 {
            "This graph contains no embedded nucleotide sequences. FASTA export is unavailable for .noseq GFA files."
        } else {
            "The current selection contains no embedded nucleotide sequence."
        };
        (has_selected_sequence, reason)
    }

    pub(crate) fn export_menu(
        &mut self,
        ui: &mut egui::Ui,
        can_export_figure: bool,
        can_export_fasta: bool,
        fasta_disabled_reason: &str,
    ) -> Option<OutputKind> {
        let mut request = None;
        ui.menu_button("Export", |ui| {
            ui.horizontal(|ui| {
                ui.label("Size");
                ui.add(
                    egui::DragValue::new(&mut self.export_width)
                        .range(64..=16384)
                        .suffix(" px"),
                );
                ui.label("×");
                ui.add(
                    egui::DragValue::new(&mut self.export_height)
                        .range(64..=16384)
                        .suffix(" px"),
                );
            });
            ui.checkbox(
                &mut self.export_current_view,
                "Export current viewport only",
            );
            ui.separator();

            for (kind, label) in [
                (OutputKind::Svg, "Figure as SVG…"),
                (OutputKind::Png, "Figure as PNG…"),
            ] {
                if ui
                    .add_enabled(can_export_figure, egui::Button::new(label))
                    .on_disabled_hover_text("Load a graph before exporting a figure.")
                    .clicked()
                {
                    request = Some(kind);
                    ui.close();
                }
            }

            ui.separator();
            if ui
                .add_enabled(
                    can_export_fasta,
                    egui::Button::new("Selected segments as FASTA…"),
                )
                .on_disabled_hover_text(fasta_disabled_reason)
                .clicked()
            {
                request = Some(OutputKind::Fasta);
                ui.close();
            }
            if ui
                .add_enabled(
                    can_export_figure,
                    egui::Button::new("Graph statistics as CSV…"),
                )
                .on_disabled_hover_text("Load a graph before exporting statistics.")
                .clicked()
            {
                request = Some(OutputKind::Csv);
                ui.close();
            }
        });
        request
    }

    pub(crate) fn view_menu(&mut self, ui: &mut egui::Ui) -> bool {
        let mut fit = false;
        ui.menu_button("View", |ui| {
            if ui
                .button(if self.side_panels_hidden {
                    "Show side panels  H"
                } else {
                    "Hide side panels  H"
                })
                .on_hover_text("Toggle both side panels for a full-width canvas.")
                .clicked()
            {
                self.toggle_side_panels();
                ui.close();
            }
            ui.separator();
            ui.add_enabled_ui(!self.side_panels_hidden, |ui| {
                ui.checkbox(&mut self.show_display_panel, "Appearance");
                ui.checkbox(&mut self.show_filter_panel, "Filters");
                ui.checkbox(&mut self.show_overlay_panel, "GFA overlays");
                ui.checkbox(&mut self.show_stats_panel, "Assembly statistics");
                ui.checkbox(&mut self.show_selection_panel, "Components & selection");
            });
            ui.separator();
            if ui.button("Reset view").clicked() {
                self.zoom = 1.0;
                self.pan = Vec2::ZERO;
                ui.close();
            }
            if ui.button("Fit to screen").clicked() {
                fit = true;
                ui.close();
            }
        });
        fit
    }

    pub(crate) fn select_menu(&mut self, ui: &mut egui::Ui, view: Option<&ViewGraph>) {
        ui.menu_button("Select", |ui| {
            if ui.button("Select all").clicked() {
                if let Some(view) = view {
                    self.select_all(view);
                }
                ui.close();
            }
            if ui.button("Deselect all").clicked() {
                self.selection.clear();
                ui.close();
            }
            if ui.button("Invert selection").clicked() {
                if let Some(view) = view {
                    self.invert_selection(view);
                }
                ui.close();
            }
        });
    }

    pub(crate) fn toggle_side_panels(&mut self) {
        self.side_panels_hidden = !self.side_panels_hidden;
        self.status_msg = if self.side_panels_hidden {
            "Side panels hidden. Press H or use View → Show side panels to bring them back."
        } else {
            "Side panels shown."
        }
        .into();
    }

    pub(crate) fn settings_menu(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        ui.menu_button("Settings", |ui| {
            ui.checkbox(&mut self.display.invert_scroll_zoom, "Invert scroll zoom")
                .on_hover_text(
                    "By default, scrolling the wheel forward zooms in. Enable this to zoom out instead.",
                );
            ui.separator();
            ui.checkbox(
                &mut self.strict_parsing,
                "Reject graphs with parser warnings",
            )
            .on_hover_text(
                "Applies on the next load. Duplicate segment names are always rejected.",
            );
            if ui.button("Show parser diagnostics").clicked() {
                self.show_diagnostics = true;
                ui.close();
            }
            ui.separator();
            ui.menu_button("Theme", |ui| {
                for theme in [
                    ThemePreset::Graphite,
                    ThemePreset::Midnight,
                    ThemePreset::Light,
                    ThemePreset::Paper,
                ] {
                    if ui
                        .selectable_value(&mut self.display.theme, theme, theme.label())
                        .changed()
                    {
                        configure_style(ctx, theme);
                        ctx.request_repaint();
                    }
                }
            });
        });
    }

    pub(crate) fn mode_controls(&mut self, ui: &mut egui::Ui) -> bool {
        for (mode, label, shortcut) in [
            (InteractionMode::Pan, "Pan", "P"),
            (InteractionMode::Select, "Select", "S"),
            (InteractionMode::Grab, "Move", "G"),
        ] {
            if ui
                .selectable_label(
                    self.interaction_mode == mode,
                    format!("{label}  {shortcut}"),
                )
                .clicked()
            {
                self.interaction_mode = mode;
            }
        }
        ui.button("Fit  F").clicked()
    }

    pub(crate) fn take_due_rebuild(&mut self, ctx: &Context) -> bool {
        let due = self
            .pending_rebuild
            .is_some_and(|changed| changed.elapsed() >= Duration::from_millis(250))
            && !ctx.input(|input| input.pointer.any_down());
        if due {
            self.pending_rebuild = None;
        }
        due
    }

    pub(crate) fn shortcut_actions(&mut self, ctx: &Context) -> ShortcutActions {
        if ctx.text_edit_focused() {
            return ShortcutActions::default();
        }

        if ctx.input(|input| {
            !input.modifiers.command && !input.modifiers.alt && input.key_pressed(Key::H)
        }) {
            self.toggle_side_panels();
        }

        ctx.input(|input| ShortcutActions {
            undo_redo: (input.modifiers.command && input.key_pressed(Key::Z))
                .then_some(input.modifiers.shift),
            copy: input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Copy))
                || (input.modifiers.command && input.key_pressed(Key::C)),
        })
    }

    pub(crate) fn common_top_menu(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        loaded: bool,
        outputs_enabled: bool,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
    ) -> CommonMenuActions {
        let undo_redo = self.edit_menu(ui, loaded);
        let (has_exportable_fasta, fasta_disabled_reason) = self.fasta_export_state(gfa, view);
        let output = self.export_menu(
            ui,
            loaded && outputs_enabled,
            has_exportable_fasta && outputs_enabled,
            fasta_disabled_reason,
        );
        let mut actions = CommonMenuActions {
            undo_redo,
            output,
            fit: false,
        };

        if self.view_menu(ui) {
            actions.fit = true;
        }
        self.select_menu(ui, view);
        self.settings_menu(ui, ctx);

        ui.separator();
        if self.mode_controls(ui) {
            actions.fit = true;
        }

        let status = status_color(&self.status_msg, self.display.theme, ui.visuals());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(&self.status_msg).small().color(status))
                    .truncate(),
            )
            .on_hover_text(&self.status_msg);
        });

        actions
    }

    pub(crate) fn show_left_panel(
        &mut self,
        root: &mut egui::Ui,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
        stats: Option<&AssemblyStats>,
        filter_enabled: bool,
    ) -> Option<OverlayAction> {
        if self.side_panels_hidden {
            return None;
        }
        let ctx = root.ctx().clone();
        let mut action = None;
        Panel::left("left_panel")
            .resizable(true)
            .default_size(300.0)
            .size_range(270.0..=420.0)
            .show(root, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        action =
                            self.left_panel_contents(ui, &ctx, gfa, view, stats, filter_enabled);
                    });
            });
        action
    }

    pub(crate) fn show_right_panel(
        &mut self,
        root: &mut egui::Ui,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
    ) -> RightPanelActions {
        if !self.show_selection_panel || self.side_panels_hidden {
            return RightPanelActions::default();
        }

        let mut actions = RightPanelActions::default();
        Panel::right("right_panel")
            .resizable(true)
            .default_size(280.0)
            .size_range(240.0..=420.0)
            .show(root, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        actions = self.right_panel_contents(ui, gfa, view);
                    });
            });
        actions
    }

    pub(crate) fn apply_right_panel_actions(
        &mut self,
        view: Option<&ViewGraph>,
        actions: &mut RightPanelActions,
    ) {
        if actions.select_component
            && let (Some(&start), Some(view)) = (self.selection.nodes.iter().next(), view)
        {
            self.selection.select_component(start, view, false);
        }

        if let Some(nodes) = actions.focus_nodes.take() {
            self.selection.set_nodes(nodes.iter().copied());
            self.pending_focus_nodes = Some(nodes);
            self.status_msg = format!("Focused {}-segment component.", self.selection.node_count());
        }
    }

    pub(crate) fn left_panel_contents(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &Context,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
        stats: Option<&AssemblyStats>,
        filter_enabled: bool,
    ) -> Option<OverlayAction> {
        let mut overlay_action = None;
        if self.show_display_panel {
            let previous_theme = self.display.theme;
            let legend = self.legend_info();
            let changed = panel_block(
                ui,
                "appearance",
                "Appearance",
                "Color, labels and density of the graph.",
                |ui| display_panel(ui, &mut self.display, &legend),
            );
            if changed == Some(true) {
                if self.display.theme != previous_theme {
                    configure_style(ctx, self.display.theme);
                }
                ctx.request_repaint();
            }
            ui.separator();
        }

        if self.show_filter_panel {
            let changed = panel_block(
                ui,
                "filters",
                "Filters",
                "Choose which segments and components are shown.",
                |ui| {
                    ui.add_enabled_ui(filter_enabled, |ui| filter_panel(ui, &mut self.filter))
                        .inner
                },
            );
            if changed == Some(true) {
                self.pending_rebuild = Some(Instant::now());
            }
            ui.separator();
        }

        if self.show_overlay_panel
            && let Some(gfa) = gfa
            && (!gfa.paths.is_empty() || !gfa.walks.is_empty() || !gfa.containments.is_empty())
        {
            if let Some((changed, action)) = panel_block(
                ui,
                "overlays",
                "GFA overlays",
                "Highlight paths, haplotype walks and containment relationships.",
                |ui| overlays_panel(ui, gfa, &mut self.overlays),
            ) {
                if changed {
                    ctx.request_repaint();
                }
                overlay_action = action;
            }
            ui.separator();
        }

        if self.show_stats_panel
            && let (Some(stats), Some(view)) = (stats, view)
        {
            panel_block(
                ui,
                "assembly",
                "Assembly",
                "Summary statistics for the loaded graph.",
                |ui| stats_panel(ui, stats, view),
            );
            ui.separator();
        }

        overlay_action
    }

    pub(crate) fn right_panel_contents(
        &mut self,
        ui: &mut egui::Ui,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
    ) -> RightPanelActions {
        let mut actions = RightPanelActions::default();
        if let (Some(gfa), Some(view)) = (gfa, view) {
            actions.focus_nodes = panel_block(
                ui,
                "components",
                "Components",
                "Browse connected components of the visible graph.",
                |ui| {
                    component_table(
                        ui,
                        &view.components,
                        &mut self.component_query,
                        &mut self.component_page,
                        &mut self.component_table,
                    )
                },
            )
            .flatten();
            ui.separator();
            let summary = self.selection_summary(gfa, view);
            panel_block(
                ui,
                "selection",
                "Selection",
                "Inspect and export selected segments.",
                |ui| {
                    selection_panel(
                        ui,
                        &self.selection,
                        &summary,
                        gfa,
                        view,
                        &mut actions.copy_sequence,
                        &mut actions.export_fasta,
                        &mut actions.select_component,
                    )
                },
            );
        } else {
            ui.label(
                egui::RichText::new("Open a graph to browse its components and selection.")
                    .color(ui.visuals().weak_text_color()),
            );
        }
        actions
    }

    pub(crate) fn reset_for_graph(&mut self, view: &ViewGraph, filter: FilterParams) {
        self.color_ranges = ColorRanges::from_graph(view);
        self.applied_filter = filter.clone();
        self.filter = filter;
        self.render_cache = None;
        self.selection.clear();
        self.overlays = OverlayOptions::default();
        self.history.clear();
        self.pending_edit = None;
        self.pending_focus_nodes = None;
        self.component_query.clear();
        self.component_page = 0;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.pending_fit = true;
        self.grabbed_phys = None;
        self.grab_offset = [0.0; 2];
        self.grab_world = None;
    }

    /// Reset after a filter rebuild without losing the user's place:
    /// selected segments that are still visible stay selected (mapped through
    /// GFA segment indices), GFA overlays stay, and when geometry was reused
    /// the zoom is kept and the pan follows a surviving segment near the
    /// viewport centre so it stays where it was on screen. Otherwise fit.
    pub(crate) fn reset_for_rebuild(
        &mut self,
        previous: (&ViewGraph, &Layout),
        view: &ViewGraph,
        layout: &Layout,
        reuse: &ReuseReport,
        filter: FilterParams,
    ) {
        let (old_view, old_layout) = previous;
        let remap = |node: usize| {
            old_view
                .nodes
                .get(node)
                .and_then(|info| view.seg_to_node.get(&info.seg_idx))
                .copied()
        };
        let nodes: Vec<usize> = self
            .selection
            .nodes
            .iter()
            .filter_map(|&n| remap(n))
            .collect();
        let edges: Vec<(usize, usize)> = self
            .selection
            .edges
            .iter()
            .filter_map(|&(a, b)| Some((remap(a)?, remap(b)?)))
            .collect();
        let anchor = if reuse.reused_any() {
            rebuild_anchor_delta(
                old_view,
                old_layout,
                view,
                layout,
                reuse,
                &self.selection,
                self.zoom,
                self.pan,
            )
        } else {
            None
        };
        let (zoom, pan) = (self.zoom, self.pan);
        let overlays = std::mem::take(&mut self.overlays);
        let component_query = std::mem::take(&mut self.component_query);

        self.reset_for_graph(view, filter);
        self.selection.extend_nodes(nodes);
        self.selection.extend_edges(edges);
        // Path/walk overlays index the GFA, which a filter does not change.
        self.overlays = overlays;
        self.component_query = component_query;
        if let Some(delta) = anchor {
            self.zoom = zoom;
            self.pan = pan - Vec2::new(delta[0], delta[1]) * zoom;
            self.pending_fit = false;
        }
    }

    pub(crate) fn restore_session_ui(&mut self, session: &crate::session::Session) {
        self.display = session.display.clone();
        self.overlays = session.overlays.clone();
        self.selection.set_nodes(session.selection.iter().copied());
        self.zoom = session.zoom;
        self.pan = Vec2::new(session.pan[0], session.pan[1]);
        self.pending_fit = false;
    }

    /// The colour mode actually rendered. A mode whose values are absent from
    /// the visible graph renders as Uniform; the stored preference is kept.
    pub(crate) fn effective_color_mode(&self) -> ColorMode {
        let ranges = &self.color_ranges;
        match &self.display.color_mode {
            ColorMode::Depth if ranges.nodes > 0 && ranges.depth.is_none() => ColorMode::Uniform,
            ColorMode::ReadCount if ranges.nodes > 0 && ranges.read_count.is_none() => {
                ColorMode::Uniform
            }
            mode => mode.clone(),
        }
    }

    /// Range of the depth/read-count colour scale and whether it was fitted.
    fn value_color_range(&self, mode: &ColorMode) -> ((f32, f32), bool) {
        let fitted = match mode {
            ColorMode::Depth => self.color_ranges.depth,
            ColorMode::ReadCount => self.color_ranges.read_count,
            _ => None,
        };
        match fitted {
            Some(range) if self.display.auto_color_scale => (range, true),
            _ => (
                (self.display.min_depth_color, self.display.max_depth_color),
                false,
            ),
        }
    }

    /// Legend content derived from [`Self::render_params`].
    pub(crate) fn legend_info(&self) -> LegendInfo {
        let params = self.render_params();
        let mode = params.color_mode.clone();
        let (range, fitted, missing_values) = match mode {
            ColorMode::Depth => (
                (params.min_depth_color, params.max_depth_color),
                self.value_color_range(&mode).1,
                self.color_ranges.missing_depth,
            ),
            ColorMode::ReadCount => (
                (params.min_depth_color, params.max_depth_color),
                self.value_color_range(&mode).1,
                self.color_ranges.missing_read_count,
            ),
            ColorMode::Length => (
                (params.min_length_color, params.max_length_color),
                self.color_ranges.length.is_some(),
                0,
            ),
            ColorMode::Uniform => ((0.0, 1.0), false, 0),
        };
        LegendInfo {
            unavailable: (mode != self.display.color_mode).then(|| self.display.color_mode.clone()),
            mode,
            range,
            fitted,
            missing_values,
            missing_color: params.missing_color,
            canvas_background: params.canvas_background,
        }
    }

    pub(crate) fn render_params(&self) -> RenderParams {
        let color_mode = self.effective_color_mode();
        let ((min_depth, max_depth), _) = self.value_color_range(&color_mode);
        let (min_length, max_length) = self.color_ranges.length.unwrap_or((1.0, 100_000.0));

        RenderParams {
            zoom: self.zoom,
            pan: self.pan,
            color_mode,
            show_labels: self.display.show_labels,
            edge_opacity: self.display.edge_opacity,
            edge_visible_min_zoom: 0.0,
            min_depth_color: min_depth,
            max_depth_color: max_depth,
            min_length_color: min_length,
            max_length_color: max_length,
            node_scale: self.display.node_scale,
            canvas_foreground: self.display.theme.canvas_foreground(),
            canvas_background: self.display.theme.canvas_background(),
            selection_color: self.display.theme.selection_color(),
            missing_color: self.display.theme.missing_data_color(),
            dim_base: self.overlays.selected_path.is_some()
                || self.overlays.selected_walk.is_some(),
        }
    }

    pub(crate) fn figure_options(&self) -> FigureOptions {
        FigureOptions {
            width: self.export_width,
            height: self.export_height,
            world_bounds: if self.export_current_view {
                self.last_viewport.map(|viewport| {
                    let lo = (viewport.min - viewport.center() - self.pan) / self.zoom;
                    let hi = (viewport.max - viewport.center() - self.pan) / self.zoom;
                    [lo.x, lo.y, hi.x, hi.y]
                })
            } else {
                None
            },
        }
    }

    pub(crate) fn prepare_canvas_interaction(
        &mut self,
        ctx: &Context,
        response: &Response,
        view: &ViewGraph,
        layout: &Layout,
    ) {
        let viewport = response.rect;
        self.last_viewport = Some(viewport);

        if self.pending_fit {
            self.fit_to_layout(layout, viewport);
            self.pending_fit = false;
        }
        if let Some(nodes) = self.pending_focus_nodes.take() {
            self.focus_layout_nodes(layout, &nodes, viewport);
        }
        if self.handle_navigation(ctx, response, viewport) {
            self.fit_to_layout(layout, viewport);
        }
        self.handle_selection(ctx, response, viewport, view, layout);
    }

    pub(crate) fn draw_canvas_contents(
        &mut self,
        ui: &mut egui::Ui,
        response: &Response,
        gfa: &GfaGraph,
        view: &ViewGraph,
        layout: &Layout,
        layout_running: bool,
    ) {
        let ctx = ui.ctx().clone();
        let viewport = response.rect;
        let painter = ui.painter_at(viewport);
        let theme = self.display.theme;
        painter.rect_filled(viewport, 0.0, theme.canvas_background());

        // The drag preview may have moved the grabbed component since the
        // start of the frame; bring the cache up to date before drawing.
        self.refresh_render_cache(view, layout, true);
        let render_params = self.render_params();

        let pointer_busy =
            ctx.input(|input| input.pointer.any_down()) || self.grabbed_phys.is_some();
        let hover_pos = response
            .hover_pos()
            .filter(|_| !pointer_busy && response.hovered());
        let hovered = hover_pos.and_then(|pointer| {
            hit_test_node_cached(
                pointer,
                viewport,
                view,
                layout,
                &render_params,
                self.render_cache.as_ref(),
            )
        });

        let mut reserved = Vec::with_capacity(2);
        reserved.extend(legend_rect(viewport, &render_params));
        reserved.extend(minimap_rect(viewport));
        draw_graph_frame(
            &painter,
            viewport,
            view,
            layout,
            &self.selection,
            &render_params,
            self.render_cache.as_ref(),
            &FrameOptions {
                hovered,
                reserved: &reserved,
            },
        );

        draw_gfa_overlays(
            &painter,
            viewport,
            gfa,
            view,
            layout,
            &render_params,
            self.overlays.selected_path,
            self.overlays.selected_walk,
            self.overlays.show_containments,
            self.render_cache.as_mut(),
        );

        if self.interaction_mode == InteractionMode::Select
            && let Some(start) = self.rubber_start
            && response.dragged_by(egui::PointerButton::Primary)
            && let Some(current) = response.interact_pointer_pos()
        {
            let rect = Rect::from_two_pos(start, current);
            let color = theme.selection_color();
            painter.rect_filled(rect, 0.0, color.gamma_multiply(0.08));
            painter.rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0, color),
                egui::StrokeKind::Inside,
            );
        }

        // The toolbar shows the mode; only Select/Move get a subtle hint.
        let hint = match self.interaction_mode {
            InteractionMode::Pan => None,
            InteractionMode::Select => Some("Select: click a segment or drag a box · Shift adds"),
            InteractionMode::Grab => Some("Move: drag a segment"),
        };
        let mut text_y = viewport.top() + 8.0;
        if let Some(hint) = hint {
            painter.text(
                Pos2::new(viewport.left() + 10.0, text_y),
                egui::Align2::LEFT_TOP,
                hint,
                egui::FontId::proportional(11.0),
                theme.canvas_foreground().gamma_multiply(0.55),
            );
            text_y += 18.0;
        }
        if layout_running && !layout.converged {
            painter.text(
                Pos2::new(viewport.left() + 10.0, text_y),
                egui::Align2::LEFT_TOP,
                format!("Layout running · iteration {}", layout.iteration),
                egui::FontId::proportional(11.0),
                theme.success_color(),
            );
        }

        if let Some(world) = self.grab_world.filter(|_| self.grabbed_phys.is_some()) {
            let center = viewport.center();
            let screen = Pos2::new(
                (world[0] - self.grab_offset[0]) * self.zoom + self.pan.x + center.x,
                (world[1] - self.grab_offset[1]) * self.zoom + self.pan.y + center.y,
            );
            painter.circle_stroke(
                screen,
                12.0,
                egui::Stroke::new(2.0, theme.selection_color()),
            );
            painter.circle_filled(screen, 4.0, theme.selection_color());
        }

        let missing = self
            .render_cache
            .as_ref()
            .is_some_and(|cache| cache.missing_values(&render_params.color_mode));
        draw_color_legend(&painter, viewport, &render_params, missing);

        let generation = self
            .render_cache
            .as_ref()
            .map_or(0, RenderCache::generation);
        if let Some(target) =
            draw_minimap(ui, viewport, layout, self.zoom, self.pan, theme, generation)
        {
            self.pan = Vec2::new(-target[0] * self.zoom, -target[1] * self.zoom);
            ctx.request_repaint();
        }

        if let (Some(pointer), Some(node)) = (hover_pos, hovered) {
            draw_hover_card(
                &painter,
                viewport,
                pointer,
                &view.nodes[node],
                &render_params,
            );
        }
    }

    pub(crate) fn handle_navigation(
        &mut self,
        ctx: &Context,
        response: &Response,
        viewport: Rect,
    ) -> bool {
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }

        if response.hovered() {
            let delta_zoom = ctx.input(|input| input.zoom_delta());
            let was_zoomed = delta_zoom != 1.0;
            let scroll = ctx.input(|input| input.smooth_scroll_delta.y);
            let was_scrolled = scroll != 0.0;

            if was_scrolled || was_zoomed {
                let old_zoom = self.zoom;
                if was_zoomed && !was_scrolled {
                    self.zoom = (self.zoom * delta_zoom).clamp(0.00001, 1000.0);
                } else if was_scrolled {
                    let factor = scroll_zoom_factor(scroll, self.display.invert_scroll_zoom);
                    self.zoom = (self.zoom * factor).clamp(0.00001, 1000.0);
                }

                if let Some(cursor) = ctx.input(|input| input.pointer.hover_pos()) {
                    let center = viewport.center();
                    let world = (cursor - center - self.pan) / old_zoom;
                    self.pan = cursor - center - world * self.zoom;
                }
            }
        }

        if ctx.input(|input| input.pointer.middle_down())
            || (self.interaction_mode == InteractionMode::Pan
                && response.dragged_by(egui::PointerButton::Primary))
        {
            self.pan += response.drag_delta();
        }

        let mut fit = false;
        if !ctx.text_edit_focused() {
            ctx.input(|input| {
                if input.modifiers.command || input.modifiers.alt {
                    return;
                }
                if input.key_pressed(Key::P) {
                    self.interaction_mode = InteractionMode::Pan;
                }
                if input.key_pressed(Key::S) {
                    self.interaction_mode = InteractionMode::Select;
                }
                if input.key_pressed(Key::G) {
                    self.interaction_mode = InteractionMode::Grab;
                }
                if input.key_pressed(Key::F) {
                    fit = true;
                }
            });
        }
        fit
    }

    pub(crate) fn handle_selection(
        &mut self,
        ctx: &Context,
        response: &Response,
        viewport: Rect,
        view: &ViewGraph,
        layout: &Layout,
    ) {
        if self.interaction_mode != InteractionMode::Select {
            return;
        }

        if response.clicked() {
            let click_pos = response.interact_pointer_pos().unwrap_or_default();
            let add = ctx.input(|input| is_additive_selection(input.modifiers));
            let render_params = self.render_params();
            if let Some(node_index) = hit_test_node_cached(
                click_pos,
                viewport,
                view,
                layout,
                &render_params,
                self.render_cache.as_ref(),
            ) {
                self.selection.select_node(node_index, add);
                self.status_msg = format!("Selected: {}", view.nodes[node_index].name);
            } else if !add {
                self.selection.clear();
            }
        }

        if response.drag_started_by(egui::PointerButton::Primary) {
            self.rubber_start = response.interact_pointer_pos();
        }
        if response.drag_stopped()
            && let Some(start) = self.rubber_start.take()
            && let Some(end) = response.interact_pointer_pos()
        {
            let rect = Rect::from_two_pos(start, end);
            if rect.width() > 4.0 || rect.height() > 4.0 {
                self.selection.rubber_band_select(
                    rect,
                    view,
                    layout,
                    self.zoom,
                    self.pan,
                    viewport.center(),
                    ctx.input(|input| is_additive_selection(input.modifiers)),
                );
            }
        }
    }

    pub(crate) fn update_grab_interaction(
        &mut self,
        response: &Response,
        view: &ViewGraph,
        layout: &Layout,
    ) -> GrabInteraction {
        let viewport = response.rect;
        if self.interaction_mode != InteractionMode::Grab {
            if self.grabbed_phys.is_some() {
                self.finish_edit(layout);
            }
            self.clear_grab();
            return GrabInteraction::default();
        }

        if response.drag_started_by(egui::PointerButton::Primary) {
            self.finish_edit(layout);
            if let Some(pointer) = response.interact_pointer_pos()
                && let Some(physics_index) = self.start_grab(pointer, viewport, view, layout)
            {
                self.begin_edit(layout, view, physics_index);
            }
        }

        let dragging = response.dragged_by(egui::PointerButton::Primary);
        let target = if dragging {
            response
                .interact_pointer_pos()
                .and_then(|pointer| self.update_grab(pointer, viewport))
        } else {
            None
        };

        if response.drag_stopped_by(egui::PointerButton::Primary) {
            self.finish_edit(layout);
            self.clear_grab();
        }

        GrabInteraction { target, dragging }
    }

    pub(crate) fn start_grab(
        &mut self,
        screen: Pos2,
        viewport: Rect,
        view: &ViewGraph,
        layout: &Layout,
    ) -> Option<usize> {
        let world = (screen - viewport.center() - self.pan) / self.zoom;
        let render_params = self.render_params();
        self.grabbed_phys = hit_test_node_cached(
            screen,
            viewport,
            view,
            layout,
            &render_params,
            self.render_cache.as_ref(),
        )
        .and_then(|node| layout.nearest_physics_point(node, [world.x, world.y]));
        if let Some(physics_index) = self.grabbed_phys {
            let position = layout.positions[physics_index];
            self.grab_offset = [position[0] - world.x, position[1] - world.y];
        }
        self.grabbed_phys
    }

    pub(crate) fn update_grab(
        &mut self,
        screen: Pos2,
        viewport: Rect,
    ) -> Option<([f32; 2], usize)> {
        let physics_index = self.grabbed_phys?;
        let world = (screen - viewport.center() - self.pan) / self.zoom;
        let target = [world.x + self.grab_offset[0], world.y + self.grab_offset[1]];
        self.grab_world = Some(target);
        Some((target, physics_index))
    }

    pub(crate) fn clear_grab(&mut self) {
        self.grabbed_phys = None;
        self.grab_world = None;
    }

    /// Viewport area in which fitted content stays clear of the canvas
    /// chrome: either the right strip (minimap) plus the bottom legend band,
    /// or the bottom band holding both, whichever allows the larger zoom.
    fn fit_area(&self, viewport: Rect, width: f32, height: f32) -> Rect {
        let legend = legend_rect(viewport, &self.render_params());
        let minimap = minimap_rect(viewport);
        let legend_band = legend.map_or(0.0, |rect| viewport.bottom() - rect.top() + 4.0);
        let mut candidates = vec![viewport];
        if let Some(minimap) = minimap {
            let mut right = viewport;
            right.max.x = minimap.left() - 6.0;
            right.max.y -= legend_band;
            let mut bottom = viewport;
            bottom.max.y = minimap.top() - 6.0;
            candidates = vec![right, bottom];
        } else if legend_band > 0.0 {
            let mut bottom = viewport;
            bottom.max.y -= legend_band;
            candidates = vec![bottom];
        }
        candidates
            .into_iter()
            .filter(|rect| rect.width() > 40.0 && rect.height() > 40.0)
            .max_by(|a, b| {
                let zoom = |r: &Rect| (r.width() / width).min(r.height() / height);
                zoom(a).total_cmp(&zoom(b))
            })
            .unwrap_or(viewport)
    }

    fn fit_bounds(&mut self, min: [f32; 2], max: [f32; 2], viewport: Rect, fill: f32) {
        let width = (max[0] - min[0]).max(1.0);
        let height = (max[1] - min[1]).max(1.0);
        let area = self.fit_area(viewport, width, height);
        self.zoom = (area.width() * fill / width)
            .min(area.height() * fill / height)
            .clamp(0.00001, 1000.0);
        // Centre the content in `area`, expressed relative to the viewport centre.
        let shift = area.center() - viewport.center();
        self.pan = Vec2::new(
            shift.x - (min[0] + max[0]) * 0.5 * self.zoom,
            shift.y - (min[1] + max[1]) * 0.5 * self.zoom,
        );
    }

    pub(crate) fn fit_to_layout(&mut self, layout: &Layout, viewport: Rect) {
        if layout.positions.is_empty() {
            return;
        }

        let mut min = [f32::MAX; 2];
        let mut max = [f32::MIN; 2];
        for &[x, y] in &layout.positions {
            min[0] = min[0].min(x);
            max[0] = max[0].max(x);
            min[1] = min[1].min(y);
            max[1] = max[1].max(y);
        }
        self.fit_bounds(min, max, viewport, 0.9);
    }

    pub(crate) fn focus_layout_nodes(&mut self, layout: &Layout, nodes: &[usize], viewport: Rect) {
        let mut min = [f32::INFINITY; 2];
        let mut max = [f32::NEG_INFINITY; 2];
        for &node in nodes {
            if node >= layout.num_nodes() {
                continue;
            }
            for &[x, y] in layout.pts(node) {
                min[0] = min[0].min(x);
                max[0] = max[0].max(x);
                min[1] = min[1].min(y);
                max[1] = max[1].max(y);
            }
        }
        if !min[0].is_finite() {
            return;
        }
        // Small selections get at least 80 world units of context.
        let center = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
        let half = [
            ((max[0] - min[0]) * 0.5).max(40.0),
            ((max[1] - min[1]) * 0.5).max(40.0),
        ];
        self.fit_bounds(
            [center[0] - half[0], center[1] - half[1]],
            [center[0] + half[0], center[1] + half[1]],
            viewport,
            0.8,
        );
    }

    fn resolve_overlay_action(
        &self,
        gfa: &GfaGraph,
        view: &ViewGraph,
        action: OverlayAction,
    ) -> Option<OverlayResolution> {
        let (mut nodes, total_steps, label, focus) = match action {
            OverlayAction::FocusPath(index) | OverlayAction::SelectPath(index) => {
                let path = gfa.paths.get(index)?;
                (
                    gfa.path_steps(path)
                        .iter()
                        .filter_map(|step| view.seg_to_node.get(&step.segment).copied())
                        .collect::<Vec<_>>(),
                    path.steps.len(),
                    format!("path {}", path.name.as_ref()),
                    matches!(action, OverlayAction::FocusPath(_)),
                )
            }
            OverlayAction::FocusWalk(index) | OverlayAction::SelectWalk(index) => {
                let walk = gfa.walks.get(index)?;
                (
                    gfa.walk_steps(walk)
                        .iter()
                        .filter_map(|step| view.seg_to_node.get(&step.segment).copied())
                        .collect::<Vec<_>>(),
                    walk.steps.len(),
                    format!(
                        "walk {} / h{} / {}",
                        walk.sample_id.as_ref(),
                        walk.haplotype_index,
                        walk.sequence_id.as_ref()
                    ),
                    matches!(action, OverlayAction::FocusWalk(_)),
                )
            }
        };

        nodes.sort_unstable();
        nodes.dedup();
        Some(OverlayResolution {
            nodes,
            total_steps,
            label,
            focus,
        })
    }

    pub(crate) fn apply_overlay_action(
        &mut self,
        gfa: &GfaGraph,
        view: &ViewGraph,
        action: OverlayAction,
    ) {
        let Some(resolution) = self.resolve_overlay_action(gfa, view, action) else {
            return;
        };
        if resolution.nodes.is_empty() {
            self.status_msg = format!(
                "No visible segments from {}; the current filters hide all {} steps.",
                resolution.label, resolution.total_steps
            );
            return;
        }

        if resolution.focus {
            self.pending_focus_nodes = Some(resolution.nodes.clone());
            self.status_msg = format!(
                "Focused {}: {} visible segment{} from {} step{}.",
                resolution.label,
                resolution.nodes.len(),
                if resolution.nodes.len() == 1 { "" } else { "s" },
                resolution.total_steps,
                if resolution.total_steps == 1 { "" } else { "s" },
            );
        } else {
            self.selection.set_nodes(resolution.nodes.iter().copied());
            self.status_msg = format!(
                "Selected {} visible segment{} from {} ({} step{}).",
                resolution.nodes.len(),
                if resolution.nodes.len() == 1 { "" } else { "s" },
                resolution.label,
                resolution.total_steps,
                if resolution.total_steps == 1 { "" } else { "s" },
            );
        }
    }

    pub(crate) fn diagnostics_window(&mut self, ctx: &Context, gfa: Option<&GfaGraph>) {
        if !self.show_diagnostics {
            return;
        }

        egui::Window::new("GFA loading diagnostics")
            .open(&mut self.show_diagnostics)
            .default_width(660.0)
            .show(ctx, |ui| {
                if let Some(gfa) = gfa {
                    if gfa.diagnostics.is_empty() {
                        ui.label("No parser warnings.");
                    } else {
                        ui.label(
                            "This graph loaded with warnings. Some records may have been skipped.",
                        );
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .max_height(420.0)
                            .show(ui, |ui| {
                                for diagnostic in &gfa.diagnostics {
                                    ui.label(format!(
                                        "Line {}: {}",
                                        diagnostic.line, diagnostic.message
                                    ));
                                }
                            });
                    }
                } else {
                    ui.label("Load a graph to see its diagnostics.");
                }
            });
    }

    pub(crate) fn copy_selected_sequences_to_clipboard(
        &mut self,
        ctx: &Context,
        gfa: Option<&GfaGraph>,
        view: Option<&ViewGraph>,
    ) {
        let Some((gfa, view)) = gfa.zip(view) else {
            self.status_msg = "No selected segment with an embedded sequence to copy.".into();
            return;
        };
        if let Some(sequence) = self.copy_selected_sequences(gfa, view) {
            ctx.copy_text(sequence);
        }
    }

    pub(crate) fn copy_selected_sequences(
        &mut self,
        gfa: &GfaGraph,
        view: &ViewGraph,
    ) -> Option<String> {
        let sequence = copy_sequence_to_clipboard(gfa, view, &self.selection);
        self.status_msg = if sequence.is_some() {
            "Selected sequence(s) copied to clipboard.".into()
        } else {
            "No selected segment with an embedded sequence to copy.".into()
        };
        sequence
    }

    pub(crate) fn begin_edit(&mut self, layout: &Layout, view: &ViewGraph, physics_index: usize) {
        let node = layout
            .node_pts_start
            .partition_point(|&start| start <= physics_index)
            .saturating_sub(1);
        let Some(component) = view
            .components
            .iter()
            .find(|component| component.nodes.contains(&node))
        else {
            return;
        };
        let point_count: usize = component
            .nodes
            .iter()
            .map(|&node_index| layout.node_pts_count[node_index])
            .sum();
        if !History::can_record(point_count) {
            self.history.clear();
            self.status_msg =
                "This component exceeds the undo memory limit; movement will not be recorded."
                    .into();
            return;
        }

        let indices: Vec<_> = component
            .nodes
            .iter()
            .flat_map(|&node_index| {
                let start = layout.node_pts_start[node_index];
                start..start + layout.node_pts_count[node_index]
            })
            .collect();
        let before = indices
            .iter()
            .map(|&index| layout.positions[index])
            .collect();
        self.pending_edit = Some(PendingEdit { indices, before });
    }

    pub(crate) fn finish_edit(&mut self, layout: &Layout) {
        if let Some(pending) = self.pending_edit.take() {
            self.history.record(pending, &layout.positions);
        }
    }

    pub(crate) fn apply_history(
        &mut self,
        layout: &mut Layout,
        redo: bool,
    ) -> anyhow::Result<bool> {
        let mut positions = layout.positions.clone();
        if !self.history.apply(&mut positions, redo) {
            return Ok(false);
        }
        layout.restore_positions(&positions)?;
        self.render_cache = None;
        self.grabbed_phys = None;
        self.grab_world = None;
        self.status_msg = if redo {
            "Movement redone."
        } else {
            "Movement undone."
        }
        .into();
        Ok(true)
    }

    /// Keep the render cache in step with the layout:
    /// - while a component is dragged, only its segments and links are
    ///   updated (O(component)), including the release publish afterwards;
    /// - while the layout runs, full rebuilds are throttled to ≤ 20% of the
    ///   time (culling may briefly use slightly stale bounds);
    /// - otherwise a new revision triggers a full rebuild.
    ///
    /// `allow_cache == false` signals a grab in progress from the frame's
    /// start; the update then happens in `draw_canvas_contents`, after the
    /// drag preview has moved the component.
    pub(crate) fn refresh_render_cache(
        &mut self,
        view: &ViewGraph,
        layout: &Layout,
        allow_cache: bool,
    ) {
        if layout.positions.is_empty() {
            self.render_cache = None;
            return;
        }
        let Some(cache) = self
            .render_cache
            .as_mut()
            .filter(|cache| cache.is_compatible(view, layout))
        else {
            self.render_cache = Some(RenderCache::new(view, layout));
            return;
        };
        if !allow_cache {
            return;
        }
        if let Some(physics) = self.grabbed_phys {
            let node = layout
                .node_pts_start
                .partition_point(|&start| start <= physics)
                .saturating_sub(1);
            let nodes = cache.component_of(view, node);
            cache.update_nodes(view, layout, &nodes);
        } else if cache.revision != layout.revision() {
            if let Some(nodes) = cache.last_drag_component().filter(|_| layout.converged) {
                // The worker's publish after a release only moved the dragged
                // component.
                cache.update_nodes(view, layout, &nodes);
                cache.forget_drag_component();
            } else if layout.converged || cache.rebuild_due() {
                self.render_cache = Some(RenderCache::new(view, layout));
                return;
            } else {
                cache.forget_drag_component();
            }
        }
        if cache.needs_rebuild() && self.grabbed_phys.is_none() {
            self.render_cache = Some(RenderCache::new(view, layout));
        }
    }

    pub(crate) fn select_all(&mut self, view: &ViewGraph) {
        self.selection.select_all(view.nodes.len());
    }

    pub(crate) fn invert_selection(&mut self, view: &ViewGraph) {
        self.selection.invert(view.nodes.len());
    }
}

/// World-space shift of the reused segment nearest the viewport centre
/// (preferring selected segments) between the old and the rebuilt layout.
#[allow(clippy::too_many_arguments)]
fn rebuild_anchor_delta(
    old_view: &ViewGraph,
    old_layout: &Layout,
    view: &ViewGraph,
    layout: &Layout,
    reuse: &ReuseReport,
    selection: &Selection,
    zoom: f32,
    pan: Vec2,
) -> Option<[f32; 2]> {
    let centre = [-pan.x / zoom.max(1e-9), -pan.y / zoom.max(1e-9)];
    let mut best: Option<(bool, f32, usize, usize)> = None;
    let count = old_view.nodes.len().min(old_layout.num_nodes());
    for (old_node, info) in old_view.nodes.iter().enumerate().take(count) {
        let Some(&node) = view.seg_to_node.get(&info.seg_idx) else {
            continue;
        };
        if node >= layout.num_nodes() || !reuse.node_reused.get(node).copied().unwrap_or(false) {
            continue;
        }
        let p = old_layout.center(old_node);
        let distance = (p[0] - centre[0]).powi(2) + (p[1] - centre[1]).powi(2);
        // Unselected candidates rank after selected ones.
        let unselected = !selection.nodes.contains(&old_node);
        if best.is_none_or(|(u, d, _, _)| (unselected, distance) < (u, d)) {
            best = Some((unselected, distance, old_node, node));
        }
    }
    let (_, _, old_node, node) = best?;
    let before = old_layout.center(old_node);
    let after = layout.center(node);
    Some([after[0] - before[0], after[1] - before[1]])
}
