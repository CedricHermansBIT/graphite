use super::*;
use crate::app_core::InteractionMode;
use crate::ui::ThemePreset;
use eframe::App;
use egui::{Key, Pos2, Rect, Vec2};
use web_time::Instant;

fn empty_app(context: &Context) -> GfaApp {
    GfaApp::new(
        &eframe::CreationContext::_new_kittest(context.clone()),
        None,
        LayoutBackend::Rust,
        false,
    )
}

fn settle(app: &mut GfaApp, context: &Context) {
    let start = Instant::now();
    while matches!(app.load_state, LoadState::Loading(_)) || app.output_job.is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            app.core.status_msg
        );
        app.check_loading(context);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn loaded_app(context: &Context, directory: &std::path::Path) -> GfaApp {
    let source = directory.join("test.gfa");
    std::fs::write(&source, include_bytes!("../../examples/example.gfa")).unwrap();
    let mut app = empty_app(context);
    app.start_load(source);
    settle(&mut app, context);
    assert!(
        matches!(app.load_state, LoadState::Loaded { .. }),
        "{}",
        app.core.status_msg
    );
    app
}

#[test]
fn session_round_trip_restores_geometry_view_selection_and_rejects_changed_source() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    let positions = if let LoadState::Loaded {
        layout_snapshot, ..
    } = &mut app.load_state
    {
        let positions: Vec<_> = layout_snapshot
            .positions
            .iter()
            .map(|p| [p[0] + 150.0, p[1] - 270.0])
            .collect();
        Arc::make_mut(layout_snapshot)
            .restore_positions(&positions)
            .unwrap();
        positions
    } else {
        unreachable!()
    };
    app.core.display.theme = ThemePreset::Paper;
    app.core.zoom = 2.5;
    app.core.pan = Vec2::new(31.0, -14.0);
    app.core.selection.select_node(0, false);
    app.core.overlays.selected_path = Some(0);
    let session = directory.path().join("view.graphite.json");
    app.start_output(session.clone(), OutputKind::Session);
    settle(&mut app, &context);
    assert!(session.is_file(), "{}", app.core.status_msg);
    drop(app);

    let mut restored = empty_app(&context);
    restored.start_load(session.clone());
    settle(&mut restored, &context);
    let LoadState::Loaded {
        layout_snapshot, ..
    } = &restored.load_state
    else {
        panic!("{}", restored.core.status_msg)
    };
    assert_eq!(layout_snapshot.positions, positions);
    assert_eq!(restored.core.display.theme, ThemePreset::Paper);
    assert_eq!(restored.core.zoom, 2.5);
    assert_eq!(restored.core.pan, Vec2::new(31.0, -14.0));
    assert!(restored.core.selection.nodes.contains(&0));
    assert_eq!(restored.core.overlays.selected_path, Some(0));
    assert!(!restored.core.pending_fit);
    drop(restored);

    let source = directory.path().join("test.gfa");
    let changed = String::from_utf8(include_bytes!("../../examples/example.gfa").to_vec())
        .unwrap()
        .replace("DP:f:28", "DP:f:29");
    std::fs::write(source, changed).unwrap();
    let mut rejected = empty_app(&context);
    rejected.start_load(session);
    settle(&mut rejected, &context);
    assert!(!matches!(rejected.load_state, LoadState::Loaded { .. }));
    assert!(
        rejected.core.status_msg.contains("changed since"),
        "{}",
        rejected.core.status_msg
    );
}

#[test]
fn cancel_or_failed_load_retains_previous_graph() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    let source = app.source_path.clone();
    app.start_load(directory.path().join("missing.gfa"));
    app.cancel_load();
    assert!(matches!(app.load_state, LoadState::Loaded { .. }));
    assert_eq!(source, app.source_path);
    app.start_load(directory.path().join("missing.gfa"));
    settle(&mut app, &context);
    assert!(matches!(app.load_state, LoadState::Loaded { .. }));
    assert!(app.core.status_msg.contains("failed"));
}

#[test]
fn warnings_are_visible_and_strict_mode_rejects_them() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let path = directory.path().join("warnings.gfa");
    std::fs::write(&path, "S\ta\tACGT\nL\ta\t+\tmissing\t+\t0M\n").unwrap();
    let mut app = empty_app(&context);
    app.start_load(path.clone());
    settle(&mut app, &context);
    assert!(app.core.show_diagnostics);
    assert!(app.core.status_msg.contains("1 warnings"));
    let mut strict = empty_app(&context);
    strict.core.strict_parsing = true;
    strict.start_load(path);
    settle(&mut strict, &context);
    assert!(!matches!(strict.load_state, LoadState::Loaded { .. }));
    assert!(strict.core.status_msg.contains("Strict parsing rejected"));
}

#[test]
fn typing_into_search_does_not_change_mode_or_fit_view() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    app.core.pending_fit = false;
    app.core.interaction_mode = InteractionMode::Pan;
    app.core.zoom = 1.75;
    let mut query = String::new();
    for key in [Key::G, Key::F, Key::S, Key::P] {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| {
            Panel::top("test_search").show(ui, |ui| {
                ui.add(egui::TextEdit::singleline(&mut query).id(egui::Id::new("search")))
                    .request_focus();
            });
            app.canvas(ui);
        });
        output.textures_delta.clear();
        assert!(app.core.interaction_mode == InteractionMode::Pan);
        assert_eq!(app.core.zoom, 1.75);
    }
}

#[test]
fn appearance_and_recent_files_persist_without_sequences() {
    #[derive(Default)]
    struct MemoryStorage(std::collections::BTreeMap<String, String>);
    impl eframe::Storage for MemoryStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }
    let context = Context::default();
    let mut app = empty_app(&context);
    app.core.display.theme = ThemePreset::Light;
    app.core.display.show_labels = false;
    app.preferences.remember(PathBuf::from("example.gfa"));
    let mut storage = MemoryStorage::default();
    app.save(&mut storage);
    let mut cc = eframe::CreationContext::_new_kittest(context);
    cc.storage = Some(&storage);
    let restored = GfaApp::new(&cc, None, LayoutBackend::Rust, false);
    assert_eq!(restored.core.display.theme, ThemePreset::Light);
    assert!(!restored.core.display.show_labels);
    assert_eq!(
        restored.preferences.recent_files,
        vec![PathBuf::from("example.gfa")]
    );
}

#[test]
fn background_session_uses_stable_snapshot_and_source_cannot_be_overwritten() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    let source = app.source_path.clone().unwrap();
    let input = std::fs::read(&source).unwrap();
    app.start_output(source.clone(), OutputKind::Csv);
    assert!(app.output_job.is_none());
    assert_eq!(std::fs::read(source).unwrap(), input);

    let original = match &app.load_state {
        LoadState::Loaded {
            layout_snapshot, ..
        } => layout_snapshot.positions.clone(),
        _ => unreachable!(),
    };
    let session = directory.path().join("snapshot.json");
    app.start_output(session.clone(), OutputKind::Session);
    if let LoadState::Loaded {
        layout_snapshot, ..
    } = &mut app.load_state
    {
        let changed: Vec<_> = original.iter().map(|p| [p[0] + 400.0, p[1]]).collect();
        Arc::make_mut(layout_snapshot)
            .restore_positions(&changed)
            .unwrap();
    }
    settle(&mut app, &context);
    assert_eq!(Session::read(&session).unwrap().positions, original);

    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&session).unwrap()).unwrap();
    json["format_version"] = 99.into();
    std::fs::write(&session, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(
        Session::read(&session)
            .err()
            .unwrap()
            .to_string()
            .contains("Unsupported session version")
    );
}

#[test]
fn move_tool_grabs_on_press_and_tracks_small_moves_through_release() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    app.core.interaction_mode = InteractionMode::Grab;
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
    let frame = |app: &mut GfaApp, events| {
        let mut output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                app.check_loading(ui.ctx());
                app.canvas(ui);
            },
        );
        output.textures_delta.clear();
        output
    };
    let positions = |app: &GfaApp| match &app.load_state {
        LoadState::Loaded {
            layout_snapshot, ..
        } => layout_snapshot.positions.clone(),
        _ => unreachable!(),
    };
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(&mut app, vec![]);
    let viewport = app.core.last_viewport.unwrap();
    let original = positions(&app);
    let start = viewport.center();
    app.core.zoom = 1.0;
    app.core.pan = -Vec2::from(original[0]);
    frame(&mut app, vec![egui::Event::PointerMoved(start)]);
    let pressed = frame(&mut app, vec![button(start, true)]);
    assert_eq!(
        pressed.platform_output.cursor_icon,
        egui::CursorIcon::Grabbing
    );
    let grabbed = app.core.grabbed_phys.unwrap();
    assert_eq!(positions(&app), original);

    let moved = start + Vec2::new(1.0, 0.0);
    frame(&mut app, vec![egui::Event::PointerMoved(moved)]);
    let held = positions(&app);
    assert!((held[grabbed][0] - original[grabbed][0] - 1.0).abs() < 0.001);
    frame(&mut app, vec![]);
    assert_eq!(positions(&app), held);
    let released = moved + Vec2::new(2.0, 0.0);
    frame(&mut app, vec![button(released, false)]);
    assert!(app.core.grabbed_phys.is_none());
    let changed = positions(&app);
    assert!((changed[grabbed][0] - original[grabbed][0] - 3.0).abs() < 0.001);

    frame(&mut app, vec![]);
    assert_eq!(positions(&app), changed);
    app.undo_redo(false);
    assert_eq!(positions(&app), original);
    app.undo_redo(true);
    assert_eq!(positions(&app), changed);
}

#[test]
fn legend_reports_the_effective_render_range() {
    use crate::filter::ColorMode;
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    app.core.display.color_mode = ColorMode::Depth;
    app.core.display.auto_color_scale = true;
    let params = app.core.render_params();
    let legend = app.core.legend_info();
    assert_eq!(legend.mode, ColorMode::Depth);
    assert!(legend.fitted);
    assert_eq!(
        legend.range,
        (params.min_depth_color, params.max_depth_color)
    );
    // Example depths span 5×–82×, not the 0×–100× manual defaults.
    assert_ne!(legend.range, (0.0, 100.0));
    assert!(
        legend.range.0 >= 5.0 && legend.range.1 <= 82.0,
        "{:?}",
        legend.range
    );

    app.core.display.auto_color_scale = false;
    app.core.display.min_depth_color = 2.0;
    app.core.display.max_depth_color = 40.0;
    let legend = app.core.legend_info();
    assert!(!legend.fitted);
    assert_eq!(legend.range, (2.0, 40.0));
    assert_eq!(
        crate::ui::legend_labels(&legend).unwrap(),
        ["2.0×".to_string(), "8.9×".to_string(), "40×".to_string()]
    );
}

#[test]
fn color_mode_without_data_renders_uniform_and_keeps_preference() {
    use crate::filter::ColorMode;
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let path = directory.path().join("plain.gfa");
    std::fs::write(&path, "S\ta\tACGT\nS\tb\tACGTACGT\nL\ta\t+\tb\t+\t0M\n").unwrap();
    let mut app = empty_app(&context);
    app.start_load(path);
    settle(&mut app, &context);
    app.core.display.color_mode = ColorMode::Depth;
    assert_eq!(app.core.render_params().color_mode, ColorMode::Uniform);
    let legend = app.core.legend_info();
    assert_eq!(legend.unavailable, Some(ColorMode::Depth));
    assert_eq!(app.core.display.color_mode, ColorMode::Depth);
    app.core.display.color_mode = ColorMode::ReadCount;
    assert_eq!(app.core.render_params().color_mode, ColorMode::Uniform);
    app.core.display.color_mode = ColorMode::Length;
    assert_eq!(app.core.render_params().color_mode, ColorMode::Length);
    assert_eq!(app.core.legend_info().unavailable, None);
}

#[test]
fn percentile_ranges_ignore_outliers() {
    use crate::app_core::robust_log_range;
    let mut values: Vec<f32> = (1..=100).map(|v| v as f32).collect();
    values.push(1.0e9);
    values.push(0.0);
    let (lo, hi) = robust_log_range(values).unwrap();
    assert!((1.0..4.0).contains(&lo), "{lo}");
    assert!((90.0..=100.0).contains(&hi), "{hi}");
    assert_eq!(robust_log_range(Vec::new()), None);
    assert_eq!(robust_log_range(vec![0.0, 0.0]), Some((0.0, 1.0)));
    assert_eq!(
        robust_log_range(vec![7.0; 10]).map(|r| r.1 > r.0),
        Some(true)
    );
    // Small graphs keep their full range.
    let (lo, hi) = robust_log_range(vec![5.0, 50.0]).unwrap();
    assert!(
        (lo - 5.0).abs() < 1.5 && (hi - 50.0).abs() < 8.0,
        "{lo} {hi}"
    );
}

#[test]
fn shift_and_command_extend_the_selection() {
    use crate::app_core::is_additive_selection;
    use egui::Modifiers;
    assert!(!is_additive_selection(Modifiers::NONE));
    assert!(is_additive_selection(Modifiers::SHIFT));
    assert!(is_additive_selection(Modifiers::COMMAND));
    assert!(is_additive_selection(Modifiers::CTRL));
    assert!(!is_additive_selection(Modifiers::ALT));
    assert!(crate::ui::ADD_TO_SELECTION_HINT.contains("Shift"));
    assert!(crate::ui::ADD_TO_SELECTION_HINT.contains("Ctrl/Cmd"));
}

#[test]
fn wheel_forward_zooms_in_unless_inverted() {
    use crate::app_core::scroll_zoom_factor;
    assert!(scroll_zoom_factor(50.0, false) > 1.0);
    assert!(scroll_zoom_factor(-50.0, false) < 1.0);
    assert!(scroll_zoom_factor(50.0, true) < 1.0);

    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    for invert in [false, true] {
        let mut app = loaded_app(&context, directory.path());
        app.core.display.invert_scroll_zoom = invert;
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0));
        let mut zoom_after_fit = None;
        for frame in 0..6 {
            let mut events = vec![egui::Event::PointerMoved(Pos2::new(450.0, 350.0))];
            if frame == 2 {
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: Vec2::new(0.0, 1.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| app.canvas(ui));
            output.textures_delta.clear();
            if frame == 1 {
                zoom_after_fit = Some(app.core.zoom);
            }
        }
        let before = zoom_after_fit.unwrap();
        if invert {
            assert!(app.core.zoom < before, "{} !< {before}", app.core.zoom);
        } else {
            assert!(app.core.zoom > before, "{} !> {before}", app.core.zoom);
        }
    }
}

#[test]
fn old_display_preferences_load_with_scroll_default() {
    let old = r#"{"theme":"Paper","color_mode":"Length","auto_color_scale":true,
        "show_labels":false,"edge_opacity":0.5,"min_depth_color":0.0,
        "max_depth_color":100.0,"node_scale":1.0}"#;
    let display: DisplayOptions = serde_json::from_str(old).unwrap();
    assert!(!display.invert_scroll_zoom);
    assert!(!display.show_labels);
    let saved: crate::session::Preferences =
        serde_json::from_str(&format!(r#"{{"display":{old},"recent_files":[]}}"#)).unwrap();
    assert!(!saved.display.invert_scroll_zoom);
}

#[test]
fn selection_summary_cache_tracks_selection_changes() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    let GfaApp {
        core, load_state, ..
    } = &mut app;
    let LoadState::Loaded { gfa, view, .. } = load_state else {
        unreachable!()
    };
    let (gfa, view) = (gfa.as_ref(), view.as_ref());
    let total: usize = view.nodes.iter().map(|node| node.length).sum();

    assert_eq!(core.selection_summary(gfa, view).node_count, 0);
    core.select_all(view);
    let summary = core.selection_summary(gfa, view);
    assert_eq!(summary.node_count, view.nodes.len());
    assert_eq!(summary.total_length, total);
    assert_eq!(summary.sequence_count, view.nodes.len());
    let (min, mean, max) = summary.depth.unwrap();
    assert!(min <= mean && mean <= max);
    assert!(core.selection_summary.is_cached_for(&core.selection));

    core.selection.select_node(0, false);
    assert!(!core.selection_summary.is_cached_for(&core.selection));
    let summary = core.selection_summary(gfa, view);
    assert_eq!(summary.node_count, 1);
    assert_eq!(summary.total_length, view.nodes[0].length);

    core.invert_selection(view);
    assert_eq!(
        core.selection_summary(gfa, view).node_count,
        view.nodes.len() - 1
    );
    core.selection.clear();
    assert_eq!(
        core.selection_summary(gfa, view),
        crate::selection::SelectionSummary::default()
    );
}

#[test]
fn side_panel_shortcut_toggles_and_ignores_text_fields() {
    let context = Context::default();
    let mut app = empty_app(&context);
    let press = |app: &mut GfaApp, focus_text: bool| {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::H,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut text = String::new();
        let mut output = context.run_ui(input, |ui| {
            if focus_text {
                ui.add(egui::TextEdit::singleline(&mut text).id(egui::Id::new("t")))
                    .request_focus();
            }
            app.core.shortcut_actions(ui.ctx());
        });
        output.textures_delta.clear();
    };
    press(&mut app, false);
    assert!(app.core.side_panels_hidden);
    press(&mut app, false);
    assert!(!app.core.side_panels_hidden);
    press(&mut app, true);
    assert!(!app.core.side_panels_hidden);
}

#[test]
fn filter_rebuild_keeps_selection_view_and_cached_geometry() {
    let directory = tempfile::tempdir().unwrap();
    let context = Context::default();
    let mut app = loaded_app(&context, directory.path());
    let (old_view, old_layout) = match &app.load_state {
        LoadState::Loaded {
            view,
            layout_snapshot,
            layout_cache,
            ..
        } => {
            assert!(layout_cache.is_none(), "fresh loads start without a cache");
            (view.clone(), layout_snapshot.clone())
        }
        _ => unreachable!(),
    };
    // Select every segment of the first (largest) component, then hide the
    // last component with a top-N filter.
    let kept: Vec<usize> = old_view.components[0].nodes.clone();
    let kept_segments: Vec<usize> = kept.iter().map(|&n| old_view.nodes[n].seg_idx).collect();
    app.core.selection.extend_nodes(kept.iter().copied());
    app.core.pending_fit = false;
    app.core.zoom = 1.7;
    app.core.pan = Vec2::new(12.0, -8.0);
    app.core.filter.top_components = old_view.components.len() - 1;
    app.rebuild_view();
    assert!(matches!(&app.load_state, LoadState::Loading(job) if job.is_rebuild()));
    settle(&mut app, &context);

    let LoadState::Loaded {
        view,
        layout_snapshot,
        layout_cache,
        ..
    } = &app.load_state
    else {
        panic!("{}", app.core.status_msg)
    };
    assert!(layout_cache.is_some());
    assert_eq!(view.components.len(), old_view.components.len() - 1);
    assert_eq!(app.core.zoom, 1.7, "zoom is kept when geometry is reused");
    assert!(!app.core.pending_fit);
    let mapped: std::collections::HashSet<usize> = kept_segments
        .iter()
        .map(|segment| view.seg_to_node[segment])
        .collect();
    assert_eq!(app.core.selection.nodes, mapped);
    // The anchored segment stays at the same screen position.
    let old_node = kept[0];
    let new_node = view.seg_to_node[&kept_segments[0]];
    let before = old_layout.center(old_node);
    let after = layout_snapshot.center(new_node);
    let pan = Vec2::new(12.0, -8.0);
    let screen_before = Vec2::new(before[0], before[1]) * 1.7 + pan;
    let screen_after = Vec2::new(after[0], after[1]) * 1.7 + app.core.pan;
    assert!((screen_before - screen_after).length() < 0.01);
    assert!(
        app.core.status_msg.contains("kept positions"),
        "{}",
        app.core.status_msg
    );
}
