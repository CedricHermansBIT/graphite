use crate::{layout::Layout, ui::ThemePreset};
use egui::{Color32, Context, Pos2, Rect, Vec2};
use web_time::Instant;

const MINIMAP_MAX: Vec2 = Vec2::new(190.0, 130.0);
const MINIMAP_MARGIN: f32 = 14.0;

/// Screen rectangle of the minimap, or `None` when the canvas is too small.
/// Fitting keeps graph content clear of this rectangle.
pub fn minimap_rect(viewport: Rect) -> Option<Rect> {
    let size = Vec2::new(
        viewport.width().min(MINIMAP_MAX.x),
        viewport.height().min(MINIMAP_MAX.y),
    );
    if size.x < 80.0 || size.y < 60.0 {
        return None;
    }
    let max = viewport.max - Vec2::splat(MINIMAP_MARGIN);
    Some(Rect::from_min_max(max - size, max))
}

/// Whether the minimap is collapsed (persisted in egui memory).
pub fn minimap_hidden(ctx: &Context) -> bool {
    ctx.data_mut(|data| *data.get_persisted_mut_or(egui::Id::new("graphite_minimap_hidden"), false))
}

fn set_minimap_hidden(ctx: &Context, hidden: bool) {
    ctx.data_mut(|data| {
        *data.get_persisted_mut_or(egui::Id::new("graphite_minimap_hidden"), false) = hidden
    });
}

/// Rasterized thumbnail of the layout, rebuilt when the cached geometry
/// generation changes (at most every 250 ms while geometry keeps changing).
#[derive(Clone)]
struct Thumbnail {
    generation: u64,
    size: [usize; 2],
    built: Instant,
    texture: egui::TextureHandle,
    /// World → texture-pixel mapping: (scale, offset_x, offset_y).
    scale: f32,
    offset: [f32; 2],
}

fn rasterize(layout: &Layout, size: [usize; 2]) -> Option<(egui::ColorImage, f32, [f32; 2])> {
    let mut low = [f32::INFINITY; 2];
    let mut high = [f32::NEG_INFINITY; 2];
    for &[x, y] in &layout.positions {
        low = [low[0].min(x), low[1].min(y)];
        high = [high[0].max(x), high[1].max(y)];
    }
    if !low[0].is_finite() || !high[0].is_finite() {
        return None;
    }
    let (width, height) = (size[0] as f32, size[1] as f32);
    let scale =
        (width / (high[0] - low[0]).max(1.0)).min(height / (high[1] - low[1]).max(1.0)) * 0.92;
    let offset = [
        width * 0.5 - (low[0] + high[0]) * 0.5 * scale,
        height * 0.5 - (low[1] + high[1]) * 0.5 * scale,
    ];
    let mut coverage = vec![0u16; size[0] * size[1]];
    let mut plot = |x: f32, y: f32| {
        if x >= 0.0 && y >= 0.0 && (x as usize) < size[0] && (y as usize) < size[1] {
            let cell = &mut coverage[y as usize * size[0] + x as usize];
            *cell = cell.saturating_add(1);
        }
    };
    for node in 0..layout.num_nodes() {
        let points = layout.pts(node);
        let map = |p: [f32; 2]| (p[0] * scale + offset[0], p[1] * scale + offset[1]);
        let mut previous = map(points[0]);
        plot(previous.0, previous.1);
        for &point in &points[1..] {
            let next = map(point);
            let steps = (next.0 - previous.0)
                .abs()
                .max((next.1 - previous.1).abs())
                .ceil() as usize;
            for step in 1..=steps.min(4096) {
                let t = step as f32 / steps as f32;
                plot(
                    previous.0 + (next.0 - previous.0) * t,
                    previous.1 + (next.1 - previous.1) * t,
                );
            }
            previous = next;
        }
    }
    let pixels = coverage
        .into_iter()
        .map(|count| {
            let alpha = 1.0 - (-0.8 * count as f32).exp();
            Color32::from_white_alpha((alpha * 255.0).round() as u8)
        })
        .collect();
    Some((egui::ColorImage::new(size, pixels), scale, offset))
}

/// Cached overview of the whole layout in the bottom-right corner. Clicking
/// or dragging returns the world position to centre; a small button
/// collapses it. A missing generation defers thumbnail refresh during a drag.
pub fn draw_minimap(
    ui: &mut egui::Ui,
    viewport: Rect,
    layout: &Layout,
    zoom: f32,
    pan: Vec2,
    theme: ThemePreset,
    generation: Option<u64>,
) -> Option<[f32; 2]> {
    if layout.positions.is_empty() {
        return None;
    }
    let rect = minimap_rect(viewport)?;
    let ctx = ui.ctx().clone();
    let foreground = theme.canvas_foreground();
    if minimap_hidden(&ctx) {
        let button = Rect::from_min_size(rect.max - Vec2::new(78.0, 22.0), Vec2::new(78.0, 22.0));
        if ui
            .put(
                button,
                egui::Button::new(egui::RichText::new("Overview").size(11.0)).small(),
            )
            .on_hover_text("Show the overview map")
            .clicked()
        {
            set_minimap_hidden(&ctx, false);
        }
        return None;
    }

    let ppp = ctx.pixels_per_point();
    let size = [
        (rect.width() * ppp).round().max(1.0) as usize,
        (rect.height() * ppp).round().max(1.0) as usize,
    ];
    let id = ui.id().with("assembly_minimap_texture");
    let stored: Option<Thumbnail> = ctx.data(|data| data.get_temp(id));
    let stale = stored.as_ref().is_none_or(|thumb| {
        generation.is_some_and(|generation| {
            thumb.size != size
                || (thumb.generation != generation && thumb.built.elapsed().as_millis() >= 250)
        })
    });
    let thumbnail = if stale {
        let (image, scale, offset) = rasterize(layout, size)?;
        let generation = generation.unwrap_or(0);
        let thumb = match stored {
            Some(mut thumb) => {
                thumb.texture.set(image, egui::TextureOptions::LINEAR);
                thumb.generation = generation;
                thumb.size = size;
                thumb.built = Instant::now();
                thumb.scale = scale;
                thumb.offset = offset;
                thumb
            }
            None => Thumbnail {
                generation,
                size,
                built: Instant::now(),
                texture: ctx.load_texture("graphite-minimap", image, egui::TextureOptions::LINEAR),
                scale,
                offset,
            },
        };
        ctx.data_mut(|data| data.insert_temp(id, thumb.clone()));
        thumb
    } else {
        let thumb = stored?;
        if generation.is_some_and(|generation| thumb.generation != generation) {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        thumb
    };

    // Texture pixels → screen points.
    let scale = thumbnail.scale / ppp;
    let offset = rect.min.to_vec2() + Vec2::new(thumbnail.offset[0], thumbnail.offset[1]) / ppp;
    let to_map =
        |point: [f32; 2]| Pos2::new(point[0] * scale + offset.x, point[1] * scale + offset.y);
    let from_map = |point: Pos2| [(point.x - offset.x) / scale, (point.y - offset.y) / scale];

    let painter = ui.painter();
    let background = theme.canvas_background();
    painter.rect_filled(
        rect,
        6.0,
        Color32::from_rgba_unmultiplied(background.r(), background.g(), background.b(), 235),
    );
    painter.rect_stroke(
        rect,
        6.0,
        egui::Stroke::new(1.0, foreground.gamma_multiply(0.55)),
        egui::StrokeKind::Inside,
    );
    painter.image(
        thumbnail.texture.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        foreground.gamma_multiply(0.9),
    );

    let center = viewport.center();
    let visible_min = [
        (viewport.min.x - center.x - pan.x) / zoom,
        (viewport.min.y - center.y - pan.y) / zoom,
    ];
    let visible_max = [
        (viewport.max.x - center.x - pan.x) / zoom,
        (viewport.max.y - center.y - pan.y) / zoom,
    ];
    painter.rect_stroke(
        Rect::from_two_pos(to_map(visible_min), to_map(visible_max)).intersect(rect),
        2.0,
        egui::Stroke::new(1.5, theme.selection_color()),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.min + Vec2::new(6.0, 5.0),
        egui::Align2::LEFT_TOP,
        "Overview",
        egui::FontId::proportional(10.0),
        foreground.gamma_multiply(0.8),
    );

    let response = ui.interact(
        rect,
        ui.id().with("assembly_minimap"),
        egui::Sense::click_and_drag(),
    );
    let close = Rect::from_min_size(rect.right_top() + Vec2::new(-20.0, 3.0), Vec2::splat(17.0));
    if ui
        .put(
            close,
            egui::Button::new(egui::RichText::new("–").size(11.0))
                .small()
                .frame(false),
        )
        .on_hover_text("Hide the overview map")
        .clicked()
    {
        set_minimap_hidden(&ctx, true);
        return None;
    }
    if (response.clicked() || response.dragged()) && response.interact_pointer_pos().is_some() {
        return response.interact_pointer_pos().map(from_map);
    }
    None
}

pub fn configure_style(ctx: &Context, theme: ThemePreset) {
    ctx.set_theme(match theme {
        ThemePreset::Graphite | ThemePreset::Midnight => egui::Theme::Dark,
        ThemePreset::Light | ThemePreset::Paper => egui::Theme::Light,
    });

    let (mut visuals, panel, extreme, card, inactive, hovered, active, accent) = match theme {
        ThemePreset::Graphite => (
            egui::Visuals::dark(),
            Color32::from_rgb(24, 28, 36),
            Color32::from_rgb(14, 17, 22),
            Color32::from_rgb(31, 36, 46),
            Color32::from_rgb(38, 44, 55),
            Color32::from_rgb(48, 57, 70),
            Color32::from_rgb(39, 104, 132),
            Color32::from_rgb(112, 211, 255),
        ),
        ThemePreset::Midnight => (
            egui::Visuals::dark(),
            Color32::from_rgb(15, 23, 42),
            Color32::from_rgb(7, 12, 25),
            Color32::from_rgb(23, 34, 58),
            Color32::from_rgb(29, 43, 70),
            Color32::from_rgb(39, 57, 91),
            Color32::from_rgb(28, 86, 148),
            Color32::from_rgb(105, 183, 255),
        ),
        ThemePreset::Light => (
            egui::Visuals::light(),
            Color32::from_rgb(244, 247, 251),
            Color32::from_rgb(255, 255, 255),
            Color32::from_rgb(229, 235, 243),
            Color32::from_rgb(222, 228, 237),
            Color32::from_rgb(207, 220, 234),
            Color32::from_rgb(164, 207, 224),
            Color32::from_rgb(16, 106, 144),
        ),
        ThemePreset::Paper => (
            egui::Visuals::light(),
            Color32::from_rgb(247, 243, 234),
            Color32::from_rgb(255, 252, 245),
            Color32::from_rgb(235, 229, 215),
            Color32::from_rgb(228, 220, 204),
            Color32::from_rgb(218, 207, 185),
            Color32::from_rgb(213, 171, 139),
            Color32::from_rgb(150, 68, 46),
        ),
    };
    // Body and weak (hint) text colours, chosen for at least 4.5:1 contrast
    // on both the panel fill and the section card fill (weak text is
    // 5.1:1 or better on cards in every theme; egui's default faded weak text
    // was about 2.6:1).
    let (text, weak) = match theme {
        ThemePreset::Graphite => (
            Color32::from_rgb(200, 208, 220),
            Color32::from_rgb(146, 156, 172),
        ),
        ThemePreset::Midnight => (
            Color32::from_rgb(198, 210, 230),
            Color32::from_rgb(140, 158, 186),
        ),
        ThemePreset::Light => (
            Color32::from_rgb(40, 46, 56),
            Color32::from_rgb(88, 98, 114),
        ),
        ThemePreset::Paper => (
            Color32::from_rgb(52, 46, 38),
            Color32::from_rgb(104, 92, 76),
        ),
    };
    visuals.widgets.noninteractive.fg_stroke.color = text;
    visuals.weak_text_color = Some(weak);
    visuals.panel_fill = panel;
    visuals.window_fill = panel;
    visuals.extreme_bg_color = extreme;
    visuals.faint_bg_color = card;
    visuals.selection.bg_fill = active;
    visuals.selection.stroke = egui::Stroke::new(1.0, accent);
    visuals.widgets.noninteractive.bg_fill = card;
    visuals.widgets.inactive.bg_fill = inactive;
    visuals.widgets.hovered.bg_fill = hovered;
    visuals.widgets.active.bg_fill = active;
    visuals.widgets.open.bg_fill = hovered;
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(5);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(5);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(5);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(5);
    visuals.widgets.open.corner_radius = egui::CornerRadius::same(5);
    visuals.window_corner_radius = egui::CornerRadius::same(7);
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 7.0);
        style.spacing.button_padding = Vec2::new(10.0, 6.0);
        style.spacing.indent = 16.0;
        style.spacing.slider_width = 150.0;
        // egui's 9 pt "small" style is hard to read for hint text.
        if let Some(small) = style.text_styles.get_mut(&egui::TextStyle::Small) {
            small.size = 10.5;
        }
    });
}
