//! Browser adapter for Graphite's shared graph, layout, renderer and UI panels.
use eframe::egui::{self, Context, Pos2, Rect};
use egui::containers::panel::{CentralPanel, Panel};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::{
    app_core::{AppCore, OutputKind},
    export::{self, AssemblyStats},
    filter::FilterParams,
    gfa::{self, GfaGraph},
    graph::ViewGraph,
    layout::{Layout, LayoutBackend, LayoutCache, LayoutParams, ReuseReport},
    session::{self, Session},
    ui::{DisplayOptions, EmptyState, EmptyStateAction, drop_overlay, empty_state, error_state},
    visuals::configure_style,
};

#[derive(Clone, Copy)]
enum InputMode {
    Graph,
    Session,
}
type Incoming = Rc<RefCell<Option<Result<(InputMode, String, Vec<u8>), String>>>>;

struct PreparedWebGraph {
    name: String,
    gfa: GfaGraph,
    view: ViewGraph,
    layout: Layout,
    stats: AssemblyStats,
    session: Option<Session>,
}

struct FinishedWebLoad {
    result: Result<PreparedWebGraph, String>,
    retry_session: Option<Session>,
}

type WebLoadQueue = Arc<Mutex<Option<FinishedWebLoad>>>;

/// A filter rebuild running on the worker pool while the previous graph
/// stays on screen.
struct WebRebuild {
    cancel: Arc<AtomicBool>,
    stage: Arc<AtomicU8>,
}

struct RebuiltWebGraph {
    filter: FilterParams,
    view: ViewGraph,
    layout: Layout,
    cache: Arc<LayoutCache>,
    reuse: ReuseReport,
}

/// Finished rebuilds, tagged with their job's cancel flag so results of
/// cancelled or superseded jobs are discarded.
type WebRebuildQueue = Arc<Mutex<Vec<(Arc<AtomicBool>, Result<RebuiltWebGraph, String>)>>>;

#[wasm_bindgen]
pub struct WebHandle {
    runner: eframe::WebRunner,
}

#[wasm_bindgen]
impl WebHandle {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        console_error_panic_hook::set_once();
        Self {
            runner: eframe::WebRunner::new(),
        }
    }

    pub async fn start(&self, canvas: web_sys::HtmlCanvasElement) -> Result<(), JsValue> {
        self.runner
            .start(
                canvas,
                eframe::WebOptions::default(),
                Box::new(|cc| Ok(Box::new(WebApp::new(cc)))),
            )
            .await
    }

    /// Hand downloaded GFA bytes to the same loader used by the file picker.
    pub fn load_gfa(&self, name: String, data: js_sys::Uint8Array) -> Result<(), JsValue> {
        let mut app = self
            .runner
            .app_mut::<WebApp>()
            .ok_or_else(|| JsValue::from_str("Graphite is not ready to load a graph."))?;
        let length = data.length() as usize;
        if length > gfa::MAX_WEB_GFA_BYTES {
            return Err(JsValue::from_str(
                "Linked GFA exceeds the browser 256 MiB limit.",
            ));
        }
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|_| {
            JsValue::from_str(
                "Not enough browser memory to open the linked GFA; use desktop Graphite.",
            )
        })?;
        bytes.resize(length, 0);
        data.copy_to(&mut bytes);
        *app.incoming.borrow_mut() = Some(Ok((InputMode::Graph, name, bytes)));
        app.error_message = None;
        app.ctx.request_repaint();
        Ok(())
    }

    pub fn set_load_status(&self, message: String, is_error: bool) {
        if let Some(mut app) = self.runner.app_mut::<WebApp>() {
            app.core.status_msg = message.clone();
            app.error_message = is_error.then_some(message);
            app.ctx.request_repaint();
        }
    }
}

struct WebApp {
    ctx: Context,
    core: AppCore,
    incoming: Incoming,
    load_queue: WebLoadQueue,
    loading: bool,
    input_mode: Rc<Cell<InputMode>>,
    file_targets: Rc<RefCell<Vec<(Rect, InputMode)>>>,
    file_pointer_opened: Rc<Cell<bool>>,
    filename: String,
    gfa: Option<Arc<GfaGraph>>,
    view: Option<ViewGraph>,
    layout: Option<Layout>,
    stats: Option<AssemblyStats>,
    pending_session: Option<Session>,
    running: bool,
    error_message: Option<String>,
    layout_cache: Option<Arc<LayoutCache>>,
    rebuild_job: Option<WebRebuild>,
    rebuild_queue: WebRebuildQueue,
}

impl WebApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let mut initial_display = cc
            .storage
            .and_then(|storage| {
                eframe::get_value::<session::Preferences>(storage, "graphite.preferences.v1")
            })
            .map(|preferences| preferences.display)
            .unwrap_or_default();
        if !session::valid_display(&initial_display) {
            initial_display = DisplayOptions::default();
        }

        let incoming: Incoming = Rc::new(RefCell::new(None));
        let load_queue: WebLoadQueue = Arc::new(Mutex::new(None));
        let input_mode = Rc::new(Cell::new(InputMode::Graph));
        let file_targets: Rc<RefCell<Vec<(Rect, InputMode)>>> = Rc::new(RefCell::new(Vec::new()));
        let file_pointer_opened = Rc::new(Cell::new(false));
        let input: web_sys::HtmlInputElement = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .get_element_by_id("gfa-file")
            .unwrap()
            .dyn_into()
            .unwrap();
        let queue = incoming.clone();
        let mode = input_mode.clone();
        let input_for_event = input.clone();
        configure_style(&ctx, initial_display.theme);
        let callback = Closure::<dyn FnMut(_)>::new(move |_event: web_sys::Event| {
            let Some(file) = input_for_event.files().and_then(|files| files.item(0)) else {
                return;
            };
            read_browser_file(file, mode.get(), queue.clone(), ctx.clone());
            input_for_event.set_value("");
        });
        input.set_onchange(Some(callback.as_ref().unchecked_ref()));
        callback.forget();
        // Open the browser picker from the original pointer event. Browser user
        // activation can expire before egui's next animation frame runs.
        let canvas = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .get_element_by_id("graphite")
            .unwrap();
        let pointer_input = input.clone();
        let pointer_mode = input_mode.clone();
        let targets = file_targets.clone();
        let pointer_opened = file_pointer_opened.clone();
        let pointer_callback = Closure::<dyn FnMut(_)>::new(move |event: web_sys::PointerEvent| {
            let point = Pos2::new(event.offset_x() as f32, event.offset_y() as f32);
            if let Some((_, mode)) = targets
                .borrow()
                .iter()
                .find(|(rect, _)| rect.contains(point))
            {
                pointer_mode.set(*mode);
                pointer_input.set_accept(match mode {
                    InputMode::Graph => ".gfa,.gfa1,.gfa2,.gz",
                    InputMode::Session => ".json,.graphite",
                });
                pointer_opened.set(true);
                pointer_input.click();
            }
        });
        canvas
            .add_event_listener_with_callback(
                "pointerdown",
                pointer_callback.as_ref().unchecked_ref(),
            )
            .unwrap();
        pointer_callback.forget();
        let core = AppCore::new(initial_display, "Open a GFA file to start.".into());
        Self {
            ctx: cc.egui_ctx.clone(),
            core,
            incoming,
            load_queue,
            loading: false,
            input_mode,
            file_targets,
            file_pointer_opened,
            filename: String::new(),
            gfa: None,
            view: None,
            layout: None,
            stats: None,
            pending_session: None,
            running: true,
            error_message: None,
            layout_cache: None,
            rebuild_job: None,
            rebuild_queue: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn pick_file(&self, mode: InputMode) {
        self.input_mode.set(mode);
        let input: web_sys::HtmlInputElement = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .get_element_by_id("gfa-file")
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_accept(match mode {
            InputMode::Graph => ".gfa,.gfa1,.gfa2,.gz",
            InputMode::Session => ".json,.graphite",
        });
        input.click();
    }

    fn start_load(&mut self, name: String, bytes: Vec<u8>) {
        if self.loading {
            self.core.status_msg = "A graph is already loading.".into();
            return;
        }

        let session = self.pending_session.take();
        let retry_session = session.clone();
        let filter = session
            .as_ref()
            .map(|saved| saved.filter.clone())
            .unwrap_or_else(|| self.core.filter.clone());
        let strict_parsing = self.core.strict_parsing;
        let queue = self.load_queue.clone();

        self.loading = true;
        self.error_message = None;
        self.core.status_msg = format!("Loading {name}…");

        rayon::spawn(move || {
            let result = (|| -> anyhow::Result<PreparedWebGraph> {
                let gfa = gfa::parse_gfa_owned(bytes)?;
                anyhow::ensure!(
                    !strict_parsing || gfa.diagnostics.is_empty(),
                    "Strict parsing rejected {} warning(s)",
                    gfa.diagnostics.len()
                );
                if let Some(saved) = &session {
                    saved.validate_source(&gfa)?;
                }

                let stats = AssemblyStats::compute(&gfa);
                let view = ViewGraph::from_gfa(&gfa, &filter);
                let mut layout = if let Some(saved) = &session {
                    Layout::try_from_positions(&view, &saved.positions, &AtomicBool::new(false))?
                } else {
                    Layout::try_new_with_graph_backend(
                        &view,
                        LayoutBackend::Rust,
                        &AtomicBool::new(false),
                    )?
                };

                if let Some(saved) = &session {
                    saved.validate_graph_state(&gfa, &view, &layout)?;
                    layout.restore_positions(&saved.positions)?;
                }

                Ok(PreparedWebGraph {
                    name,
                    gfa,
                    view,
                    layout,
                    stats,
                    session,
                })
            })()
            .map_err(|error| format!("{error:#}"));

            if let Ok(mut slot) = queue.lock() {
                *slot = Some(FinishedWebLoad {
                    result,
                    retry_session,
                });
            }
        });
    }

    fn poll_load(&mut self) {
        let finished = self.load_queue.lock().ok().and_then(|mut slot| slot.take());
        let Some(finished) = finished else {
            return;
        };

        self.loading = false;
        match finished.result {
            Ok(prepared) => {
                let PreparedWebGraph {
                    name,
                    gfa,
                    view,
                    layout,
                    stats,
                    session,
                } = prepared;
                self.core.status_msg = format!(
                    "{name}: {} segments, {} links, {} components, {} warnings",
                    view.node_count(),
                    view.edge_count(),
                    view.components.len(),
                    gfa.diagnostics.len()
                );
                self.error_message = None;
                self.filename = name;
                let filter = session
                    .as_ref()
                    .map(|saved| saved.filter.clone())
                    .unwrap_or_else(|| self.core.filter.clone());
                self.core.reset_for_graph(&view, filter);
                if let Some(saved) = &session {
                    self.core.restore_session_ui(saved);
                }
                // A newly loaded graph supersedes any rebuild of the old one.
                self.abort_rebuild();
                self.layout_cache = None;
                self.stats = Some(stats);
                self.gfa = Some(Arc::new(gfa));
                self.view = Some(view);
                self.layout = Some(layout);
            }
            Err(error) => {
                self.pending_session = finished.retry_session;
                self.core.status_msg = format!("Could not load graph: {error}");
                self.error_message = Some(self.core.status_msg.clone());
            }
        }
    }

    /// Rebuild the filtered view on the worker pool, reusing the geometry of
    /// unchanged components. The previous graph stays visible meanwhile.
    fn rebuild(&mut self) {
        self.finish_edit();
        if self.gfa.is_none() || self.view.is_none() || self.layout.is_none() {
            return;
        }
        // Supersede a running rebuild; the new one carries the latest filter.
        self.abort_rebuild();
        let (Some(gfa), Some(view), Some(layout)) = (&self.gfa, &self.view, &self.layout) else {
            return;
        };
        let cache = Arc::new(LayoutCache::capture(
            self.layout_cache.as_deref(),
            gfa.segments.len(),
            view,
            layout,
        ));
        let gfa = Arc::clone(gfa);
        let filter = self.core.filter.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let stage = Arc::new(AtomicU8::new(0));
        let queue = self.rebuild_queue.clone();
        let (job_cancel, job_stage) = (cancel.clone(), stage.clone());
        rayon::spawn(move || {
            let result = (|| -> anyhow::Result<RebuiltWebGraph> {
                let view = ViewGraph::from_gfa(&gfa, &filter);
                anyhow::ensure!(!job_cancel.load(Ordering::Relaxed), "Layout cancelled");
                job_stage.store(1, Ordering::Relaxed);
                let (layout, reuse) =
                    Layout::try_new_reusing(&view, LayoutBackend::Rust, &job_cancel, &cache)?;
                Ok(RebuiltWebGraph {
                    filter,
                    view,
                    layout,
                    cache,
                    reuse,
                })
            })()
            .map_err(|error| format!("{error:#}"));
            if !job_cancel.load(Ordering::Relaxed)
                && let Ok(mut finished) = queue.lock()
            {
                finished.push((job_cancel, result));
            }
        });
        self.rebuild_job = Some(WebRebuild { cancel, stage });
        self.core.grabbed_phys = None;
        self.core.grab_world = None;
        self.core.status_msg = "Updating filtered graph…".into();
    }

    /// Stop a running rebuild without touching the filter or status.
    fn abort_rebuild(&mut self) -> bool {
        let Some(job) = self.rebuild_job.take() else {
            return false;
        };
        job.cancel.store(true, Ordering::Relaxed);
        true
    }

    /// User-requested cancel: keep the previous graph and applied filter.
    fn cancel_rebuild(&mut self) {
        if self.abort_rebuild() {
            self.core.filter = self.core.applied_filter.clone();
            self.core.status_msg = "Filter update cancelled.".into();
        }
    }

    fn poll_rebuild(&mut self) {
        // Never block the browser main thread on this lock.
        let finished = match self.rebuild_queue.try_lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        let Some(job) = &self.rebuild_job else {
            return;
        };
        let Some((_, result)) = finished
            .into_iter()
            .find(|(token, _)| Arc::ptr_eq(token, &job.cancel))
        else {
            return;
        };
        self.rebuild_job = None;
        match result {
            Ok(rebuilt) => {
                let RebuiltWebGraph {
                    filter,
                    view,
                    layout,
                    cache,
                    reuse,
                } = rebuilt;
                if let (Some(old_view), Some(old_layout)) = (&self.view, &self.layout) {
                    self.core.reset_for_rebuild(
                        (old_view, old_layout),
                        &view,
                        &layout,
                        &reuse,
                        filter,
                    );
                } else {
                    self.core.reset_for_graph(&view, filter);
                }
                self.core.status_msg = format!(
                    "Showing {} segments and {} links; kept positions of {} of {} components.",
                    view.node_count(),
                    view.edge_count(),
                    reuse.reused_components,
                    reuse.components
                );
                self.view = Some(view);
                self.layout = Some(layout);
                self.layout_cache = Some(cache);
            }
            Err(error) => {
                self.core.filter = self.core.applied_filter.clone();
                self.core.status_msg = format!("Layout failed: {error}");
            }
        }
    }

    /// Dimmed previous graph with progress and Cancel while a rebuild runs.
    /// Returns false when no rebuild is running.
    fn rebuild_preview(&mut self, ui: &mut egui::Ui) -> bool {
        let Some(job) = &self.rebuild_job else {
            return false;
        };
        let stage = if job.stage.load(Ordering::Relaxed) == 0 {
            "Filtering and finding components…"
        } else {
            "Reusing positions and laying out changed components…"
        };
        let response = ui.allocate_response(ui.available_size(), egui::Sense::hover());
        if let (Some(gfa), Some(view), Some(layout)) = (&self.gfa, &self.view, &self.layout) {
            self.core
                .draw_canvas_contents(ui, &response, gfa, view, layout, false);
        }
        let viewport = response.rect;
        ui.painter().rect_filled(
            viewport,
            0.0,
            self.core
                .display
                .theme
                .canvas_background()
                .gamma_multiply(0.6),
        );
        let card = Rect::from_center_size(viewport.center(), egui::vec2(340.0, 120.0));
        let mut cancel = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(card), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.label(stage);
                    cancel = ui.button("Cancel").clicked();
                });
            });
        });
        if cancel {
            self.cancel_rebuild();
        }
        ui.ctx().request_repaint_after(Duration::from_millis(50));
        true
    }

    fn output(&mut self, kind: OutputKind) {
        let (Some(gfa), Some(view), Some(layout)) = (&self.gfa, &self.view, &self.layout) else {
            return;
        };
        let options = self.core.figure_options();
        let result: anyhow::Result<(&str, &str, Vec<u8>)> = (|| match kind {
            OutputKind::Svg => Ok((
                "graphite.svg",
                "image/svg+xml",
                export::generate_svg_with_options(
                    gfa,
                    view,
                    layout,
                    &self.core.render_params(),
                    self.core.overlays.selected_path,
                    self.core.overlays.selected_walk,
                    self.core.overlays.show_containments,
                    &options,
                )?,
            )),
            OutputKind::Png => Ok((
                "graphite.png",
                "image/png",
                export::generate_png_with_options(
                    gfa,
                    view,
                    layout,
                    &self.core.render_params(),
                    self.core.overlays.selected_path,
                    self.core.overlays.selected_walk,
                    self.core.overlays.show_containments,
                    &options,
                )?,
            )),
            OutputKind::Fasta => Ok((
                "selection.fasta",
                "text/plain",
                export::generate_fasta(gfa, view, &self.core.selection),
            )),
            OutputKind::Csv => Ok((
                "graphite-stats.csv",
                "text/csv",
                export::generate_csv(gfa, view, &self.core.selection)?,
            )),
            OutputKind::Session => {
                let session = Session::capture(
                    self.filename.clone().into(),
                    "rust".into(),
                    gfa,
                    view,
                    layout,
                    self.core.applied_filter.clone(),
                    self.core.display.clone(),
                    self.core.overlays.clone(),
                    &self.core.selection,
                    self.core.zoom,
                    [self.core.pan.x, self.core.pan.y],
                );
                let bytes = serde_json::to_vec(&session)?;
                anyhow::ensure!(
                    bytes.len() <= session::MAX_WEB_SESSION_BYTES,
                    "Browser sessions are limited to {} MiB",
                    session::MAX_WEB_SESSION_BYTES / (1024 * 1024)
                );
                Ok(("graph.graphite.json", "application/json", bytes))
            }
        })();
        match result {
            Ok((name, mime, bytes)) => match download(name, mime, &bytes) {
                Ok(()) => self.core.status_msg = format!("Downloaded {name}."),
                Err(error) => self.core.status_msg = format!("Download failed: {error:?}"),
            },
            Err(error) => self.core.status_msg = format!("Export failed: {error:#}"),
        }
    }

    fn undo_redo(&mut self, redo: bool) {
        self.finish_edit();
        let (core, layout) = (&mut self.core, &mut self.layout);
        let Some(layout) = layout else {
            return;
        };
        if let Err(error) = core.apply_history(layout, redo) {
            core.status_msg = error.to_string();
        }
    }

    fn finish_edit(&mut self) {
        if self.core.pending_edit.is_none() {
            return;
        }
        let (core, layout) = (&mut self.core, &self.layout);
        if let Some(layout) = layout {
            core.finish_edit(layout);
        }
    }

    fn top_menu(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        self.file_targets.borrow_mut().clear();
        Panel::top("menu_bar").show(root, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    let open_graph = ui.button(if self.pending_session.is_some() {
                        "Open session source GFA…"
                    } else {
                        "Open GFA…"
                    });
                    self.file_targets
                        .borrow_mut()
                        .push((open_graph.rect, InputMode::Graph));
                    if open_graph.clicked() {
                        if !self.file_pointer_opened.replace(false) {
                            self.pick_file(InputMode::Graph);
                        }
                        ui.close();
                    }
                    if ui
                        .add_enabled(!self.loading, egui::Button::new("Open example graph…"))
                        .clicked()
                    {
                        self.start_load(
                            "example.gfa".into(),
                            include_bytes!("../examples/example.gfa").to_vec(),
                        );
                        ui.close();
                    }
                    let open_session = ui.button("Open session…");
                    self.file_targets
                        .borrow_mut()
                        .push((open_session.rect, InputMode::Session));
                    if open_session.clicked() {
                        if !self.file_pointer_opened.replace(false) {
                            self.pick_file(InputMode::Session);
                        }
                        ui.close();
                    }
                    if ui
                        .add_enabled(self.gfa.is_some(), egui::Button::new("Save session…"))
                        .clicked()
                    {
                        self.output(OutputKind::Session);
                        ui.close();
                    }
                });

                let actions = self.core.common_top_menu(
                    ui,
                    &ctx,
                    self.gfa.is_some(),
                    true,
                    self.gfa.as_deref(),
                    self.view.as_ref(),
                );
                if let Some(redo) = actions.undo_redo {
                    self.undo_redo(redo);
                }
                if let Some(kind) = actions.output {
                    self.output(kind);
                }
                if actions.fit {
                    self.core.pending_fit = true;
                }
            });
        });
    }

    fn left_panel(&mut self, root: &mut egui::Ui) {
        if let Some(action) = self.core.show_left_panel(
            root,
            self.gfa.as_deref(),
            self.view.as_ref(),
            self.stats.as_ref(),
            true,
        ) && let (Some(gfa), Some(view)) = (&self.gfa, &self.view)
        {
            self.core.apply_overlay_action(gfa, view, action);
        }
    }

    fn right_panel(&mut self, root: &mut egui::Ui) {
        let mut actions = self
            .core
            .show_right_panel(root, self.gfa.as_deref(), self.view.as_ref());
        self.core
            .apply_right_panel_actions(self.view.as_ref(), &mut actions);

        if actions.copy_sequence {
            self.core.copy_selected_sequences_to_clipboard(
                &root.ctx().clone(),
                self.gfa.as_deref(),
                self.view.as_ref(),
            );
        }
        if actions.export_fasta {
            self.output(OutputKind::Fasta);
        }
    }

    /// Landing and error cards shown while no graph is loaded.
    fn start_card(&mut self, ui: &mut egui::Ui) {
        let (open_requested, open_button, example) = match self.error_message.clone() {
            Some(message) if !self.loading => {
                let card = error_state(ui, self.core.display.theme, &message);
                (card.action.is_some(), card.open_button, false)
            }
            _ => {
                let status = if self.loading || self.pending_session.is_some() {
                    self.core.status_msg.as_str()
                } else {
                    ""
                };
                let card = empty_state(
                    ui,
                    &EmptyState {
                        recent_files: &[],
                        web: true,
                        busy: self.loading,
                        status,
                    },
                );
                (
                    card.action == Some(EmptyStateAction::File),
                    card.open_button,
                    card.action == Some(EmptyStateAction::Example),
                )
            }
        };
        if let Some(rect) = open_button {
            self.file_targets
                .borrow_mut()
                .push((rect, InputMode::Graph));
        }
        if open_requested && !self.file_pointer_opened.replace(false) {
            self.pick_file(InputMode::Graph);
        }
        if example {
            self.start_load(
                "example.gfa".into(),
                include_bytes!("../examples/example.gfa").to_vec(),
            );
        }
    }

    /// Files dropped on the page use the same reader as the file picker.
    fn accept_dropped_file(&self, ctx: &Context) {
        let dropped = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .first()
                .and_then(|file| file.web_file().cloned())
        });
        if let Some(file) = dropped {
            let name = file.name().to_ascii_lowercase();
            let mode = if name.ends_with(".json") || name.ends_with(".graphite") {
                InputMode::Session
            } else {
                InputMode::Graph
            };
            read_browser_file(file, mode, self.incoming.clone(), ctx.clone());
        }
    }

    fn canvas(&mut self, root: &mut egui::Ui) {
        let ctx = root.ctx().clone();
        CentralPanel::default()
            .frame(egui::Frame::new().fill(self.core.display.theme.canvas_background()))
            .show(root, |ui| {
                if self.gfa.is_none() {
                    self.start_card(ui);
                    return;
                }
                if self.rebuild_preview(ui) {
                    return;
                }
                let response =
                    ui.allocate_response(ui.available_size(), egui::Sense::click_and_drag());
                let vp = response.rect;
                if let (Some(view), Some(layout)) = (&self.view, &self.layout) {
                    self.core
                        .prepare_canvas_interaction(&ctx, &response, view, layout);
                }
                let grab = if let (Some(view), Some(layout)) = (&self.view, &self.layout) {
                    self.core.update_grab_interaction(&response, view, layout)
                } else {
                    Default::default()
                };
                if let Some((target, physics_index)) = grab.target
                    && let Some(layout) = &mut self.layout
                {
                    layout.drag_preview_to(target, physics_index);
                }
                if grab.dragging {
                    ctx.request_repaint();
                }

                if let (Some(gfa), Some(view), Some(layout)) = (&self.gfa, &self.view, &self.layout)
                {
                    self.core
                        .draw_canvas_contents(ui, &response, gfa, view, layout, self.running);
                }
            });
    }
}

impl eframe::App for WebApp {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let preferences = session::Preferences {
            display: self.core.display.clone(),
            recent_files: Vec::new(),
        };
        eframe::set_value(storage, "graphite.preferences.v1", &preferences);
    }

    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        self.poll_load();
        self.accept_dropped_file(&ctx);
        self.poll_rebuild();
        let incoming = self.incoming.borrow_mut().take();
        if let Some(result) = incoming {
            match result {
                Ok((InputMode::Graph, name, bytes)) => self.start_load(name, bytes),
                Ok((InputMode::Session, name, bytes)) => {
                    match serde_json::from_slice::<Session>(&bytes) {
                        Ok(session) => match session.validate_basic() {
                            Ok(()) => {
                                self.pending_session = Some(session);
                                self.core.status_msg = format!("Choose the GFA used by {name}.");
                            }
                            Err(error) => {
                                self.core.status_msg = format!("Invalid session: {error:#}")
                            }
                        },
                        Err(error) => self.core.status_msg = format!("Invalid session: {error}"),
                    }
                }
                Err(error) => {
                    self.core.status_msg = error.clone();
                    self.error_message = Some(error);
                }
            }
        }
        if self.core.take_due_rebuild(&ctx) {
            self.rebuild();
        }
        let shortcuts = self.core.shortcut_actions(&ctx);
        if let Some(redo) = shortcuts.undo_redo {
            self.undo_redo(redo);
        }
        if shortcuts.copy {
            self.core.copy_selected_sequences_to_clipboard(
                &ctx,
                self.gfa.as_deref(),
                self.view.as_ref(),
            );
        }
        self.top_menu(root);
        self.left_panel(root);
        self.right_panel(root);
        self.canvas(root);
        drop_overlay(&ctx, self.core.display.theme);
        // Without a graph, the canvas card shows the error instead.
        if self.gfa.is_some()
            && let Some(message) = self.error_message.clone()
        {
            egui::Window::new("Graphite Web input error")
                .collapsible(false)
                .show(&ctx, |ui| {
                    ui.label(message);
                    if ui.button("Close").clicked() {
                        self.error_message = None;
                    }
                });
        }
        self.core.diagnostics_window(&ctx, self.gfa.as_deref());
        if self.running && self.core.grabbed_phys.is_none() {
            if let (Some(view), Some(layout)) = (&self.view, &mut self.layout) {
                let start = js_sys::Date::now();
                while !layout.converged && js_sys::Date::now() - start < 6.0 {
                    layout.step(view, &LayoutParams::default(), None);
                }
                if !layout.converged {
                    ctx.request_repaint();
                }
            }
        }
        {
            let (core, view, layout) = (&mut self.core, &self.view, &self.layout);
            if let (Some(view), Some(layout)) = (view, layout) {
                let allow_cache = core.grabbed_phys.is_none();
                core.refresh_render_cache(view, layout, allow_cache);
            } else {
                core.render_cache = None;
            }
        }
        if self.core.pending_rebuild.is_some() || self.loading || self.rebuild_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
}

/// Read a browser `File` into the incoming queue, enforcing the size limit for
/// its input type before any bytes are copied into WebAssembly memory.
fn read_browser_file(file: web_sys::File, mode: InputMode, queue: Incoming, ctx: Context) {
    let name = file.name();
    let size = file.size();
    let limit = match mode {
        InputMode::Graph => gfa::MAX_WEB_GFA_BYTES,
        InputMode::Session => session::MAX_WEB_SESSION_BYTES,
    };
    if !size.is_finite() || size > limit as f64 {
        *queue.borrow_mut() = Some(Err(format!(
            "{name} is {:.1} MiB. The browser limit for this file type is {:.0} MiB.",
            size / (1024.0 * 1024.0),
            limit as f64 / (1024.0 * 1024.0)
        )));
        ctx.request_repaint();
        return;
    }
    spawn_local(async move {
        let result = match JsFuture::from(file.array_buffer()).await {
            Ok(buffer) => {
                let array = js_sys::Uint8Array::new(&buffer);
                let length = array.length() as usize;
                if length > limit {
                    Err(format!(
                        "{name} exceeds the browser {:.0} MiB limit.",
                        limit as f64 / (1024.0 * 1024.0)
                    ))
                } else {
                    let mut bytes = Vec::new();
                    match bytes.try_reserve_exact(length) {
                        Ok(()) => {
                            bytes.resize(length, 0);
                            array.copy_to(&mut bytes);
                            Ok((mode, name, bytes))
                        }
                        Err(_) => Err(format!(
                            "Not enough browser memory to open {name}; use desktop Graphite."
                        )),
                    }
                }
            }
            Err(error) => Err(format!(
                "Could not read {name}: {error:?}. Try desktop Graphite for large files."
            )),
        };
        *queue.borrow_mut() = Some(result);
        ctx.request_repaint();
    });
}

fn download(name: &str, mime: &str, bytes: &[u8]) -> Result<(), JsValue> {
    let array = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::new();
    parts.push(&array);
    let options = web_sys::BlobPropertyBag::new();
    options.set_type(mime);
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &options)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob)?;
    let anchor: web_sys::HtmlAnchorElement = web_sys::window()
        .unwrap()
        .document()
        .unwrap()
        .create_element("a")?
        .dyn_into()?;
    anchor.set_href(&url);
    anchor.set_download(name);
    anchor.click();
    let callback = Closure::once(move || {
        let _ = web_sys::Url::revoke_object_url(&url);
    });
    web_sys::window()
        .unwrap()
        .set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            5000,
        )?;
    callback.forget();
    Ok(())
}
