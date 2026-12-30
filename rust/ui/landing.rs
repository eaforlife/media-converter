use super::{BORDER, MUTED, ORANGE, Selection};
use eframe::egui::{
    self, Align2, Color32, FontId, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};

pub(super) fn background(ui: &Ui) {
    let bounds = ui.max_rect();
    let painter = ui.painter();
    painter.rect_filled(bounds, 0, Color32::from_rgb(8, 10, 14));
    let center = pos2(bounds.center().x, bounds.top() + bounds.height() * 0.42);
    let mut mesh = egui::Mesh::default();
    let color = Color32::from_rgb(25, 25, 32);
    mesh.colored_vertex(center, color);
    for index in 0..=64 {
        let angle = std::f32::consts::TAU * index as f32 / 64.0;
        mesh.colored_vertex(
            center + vec2(angle.cos() * bounds.width(), angle.sin() * bounds.height()),
            Color32::from_rgb(8, 10, 14),
        );
        if index > 0 {
            mesh.add_triangle(0, index, index + 1);
        }
    }
    painter.add(egui::Shape::mesh(mesh));
    for (x, y, tint) in [
        (0.28, 0.39, Color32::from_rgba_unmultiplied(255, 94, 40, 20)),
        (
            0.80,
            0.84,
            Color32::from_rgba_unmultiplied(121, 71, 255, 14),
        ),
    ] {
        let mut glow = egui::Mesh::default();
        let center = bounds.min + vec2(bounds.width() * x, bounds.height() * y);
        glow.colored_vertex(center, tint);
        for i in 0..=48 {
            let angle = std::f32::consts::TAU * i as f32 / 48.0;
            glow.colored_vertex(
                center + egui::Vec2::angled(angle) * 370.0,
                Color32::TRANSPARENT,
            );
            if i > 0 {
                glow.add_triangle(0, i, i + 1);
            }
        }
        painter.add(egui::Shape::mesh(glow));
    }
    for x in (0..bounds.width() as usize).step_by(52) {
        painter.vline(
            bounds.left() + x as f32,
            bounds.y_range(),
            Stroke::new(1.0_f32, Color32::from_white_alpha(4)),
        );
    }
    for y in (0..bounds.height() as usize).step_by(52) {
        painter.hline(
            bounds.x_range(),
            bounds.top() + y as f32,
            Stroke::new(1.0_f32, Color32::from_white_alpha(4)),
        );
    }
}

pub(super) fn loading_status(notice: &str) -> &'static str {
    let notice = notice.to_ascii_lowercase();
    if notice.starts_with("downloading") {
        "Downloading prerequisites"
    } else if notice.starts_with("extracting") {
        "Preparing prerequisites"
    } else if notice.contains("installing update") {
        "Installing update"
    } else if notice.contains("hardware") {
        "Checking hardware capabilities"
    } else if notice.contains("scanned") || notice.contains("scanning") {
        "Reading streams and media details"
    } else if notice.contains("finding media") {
        "Finding media files"
    } else if notice.contains("configuration")
        || notice.contains("config refresh")
        || notice.contains("preset refresh")
    {
        "Loading configuration"
    } else {
        "Checking prerequisites"
    }
}

pub(super) fn orbit(ui: &mut Ui, error: bool) {
    let (bounds, _) = ui.allocate_exact_size(vec2(84.0, 84.0), Sense::hover());
    let center = bounds.center();
    let color = if error {
        Color32::from_rgb(239, 119, 119)
    } else {
        ORANGE
    };
    ui.painter().circle_filled(
        center,
        40.0,
        Color32::from_rgba_unmultiplied(255, 107, 53, 10),
    );
    ui.painter().circle_stroke(
        center,
        39.0,
        Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 107, 53, 45)),
    );
    ui.painter()
        .circle_filled(center, 25.0, Color32::from_rgb(36, 25, 21));
    if error {
        for direction in [-1.0, 1.0] {
            ui.painter().line_segment(
                [
                    center + vec2(-8.0, direction * -8.0),
                    center + vec2(8.0, direction * 8.0),
                ],
                Stroke::new(2.0_f32, color),
            );
        }
    } else {
        let time = ui.input(|input| input.time) as f32;
        let points: Vec<_> = (0..28)
            .map(|step| {
                let angle = time * 4.0 + step as f32 * 0.045;
                center + vec2(angle.cos(), angle.sin()) * 39.0
            })
            .collect();
        ui.painter()
            .add(egui::Shape::line(points, Stroke::new(2.0_f32, color)));
        icon(
            ui,
            Rect::from_center_size(center, vec2(25.0, 25.0)),
            Selection::Files,
            color,
        );
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(24));
    }
}

pub(super) fn brand(ui: &mut Ui) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
        ui.painter().rect_filled(rect, 9, ORANGE);
        icon(ui, rect.shrink(6.0), Selection::Files, Color32::WHITE);
        ui.label(RichText::new("EA Media Tools").size(21.0).strong());
    });
}

pub(super) fn welcome(ui: &mut Ui) -> Option<Selection> {
    background(ui);
    let bounds = ui.max_rect();
    let compact = bounds.width() < 950.0;
    let title_size = if compact { 48.0 } else { 62.0 };
    let block_height = if compact { 410.0 } else { 440.0 };
    let top = bounds.top() + ((bounds.height() - block_height) / 2.0).max(12.0);
    let content = Rect::from_min_max(
        pos2(bounds.left() + 28.0, top),
        pos2(bounds.right() - 28.0, top + block_height),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("welcome_content")
            .max_rect(content)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    child.label(
        RichText::new("MEDIA CONVERSION, MADE SIMPLE")
            .size(13.0)
            .strong()
            .color(ORANGE),
    );
    child.add_space(12.0);
    child.label(
        RichText::new("What would you like")
            .size(title_size)
            .strong(),
    );
    child.label(
        RichText::new("to convert?")
            .size(title_size)
            .strong()
            .color(Color32::from_rgb(255, 141, 82)),
    );
    child.add_space(14.0);
    child.label(
        RichText::new("Start with video or music files, an entire folder, or combine two sources.")
            .size(if compact { 16.0 } else { 18.0 })
            .color(MUTED),
    );
    child.add_space(22.0);
    let width = ((content.width() - 28.0) / 3.0).min(345.0);
    let height = if compact { 116.0 } else { 122.0 };
    let row_width = width * 3.0 + 28.0;
    let row_left = bounds.center().x - row_width / 2.0;
    let row_top = child.cursor().top();
    let mut selected = None;
    for (index, (title, detail, selection)) in [
        (
            "Open media files",
            "Select video or audio files",
            Selection::Files,
        ),
        (
            "Open a media folder",
            "Scan a folder and subfolders",
            Selection::Folder,
        ),
        ("Remux", "Combine tracks from two files", Selection::Remux),
    ]
    .into_iter()
    .enumerate()
    {
        let rect = Rect::from_min_size(
            pos2(row_left + index as f32 * (width + 14.0), row_top),
            vec2(width, height),
        );
        if source_card(&mut child, rect, selection, title, detail, compact) {
            selected = Some(selection);
        }
    }
    let strip_top = row_top + height + 25.0;
    ui.painter().text(
        pos2(bounds.center().x, strip_top),
        Align2::CENTER_TOP,
        "MP4    MKV    FLAC    ALAC    MP3",
        FontId::monospace(12.0),
        Color32::from_rgb(112, 122, 137),
    );
    selected
}

fn source_card(
    ui: &mut Ui,
    rect: Rect,
    selection: Selection,
    title: &str,
    detail: &str,
    compact: bool,
) -> bool {
    let response = ui
        .interact(rect, ui.id().with(title), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title));
    let primary = matches!(selection, Selection::Files);
    let lift = ui.ctx().animate_bool(response.id, response.hovered());
    let rect = rect.translate(vec2(0.0, -3.0 * lift));
    let fill = if response.hovered() {
        Color32::from_rgb(26, 30, 37)
    } else if primary {
        Color32::from_rgb(30, 24, 23)
    } else {
        Color32::from_rgb(20, 23, 29)
    };
    let line = if response.hovered() {
        if primary {
            ORANGE
        } else {
            Color32::from_rgb(69, 77, 89)
        }
    } else if primary {
        Color32::from_rgb(160, 80, 49)
    } else {
        BORDER
    };
    ui.painter().rect(
        rect,
        13,
        fill,
        Stroke::new(1.0_f32, line),
        StrokeKind::Inside,
    );
    let tile = Rect::from_min_size(
        pos2(
            rect.left() + 16.0,
            if compact {
                rect.top() + 10.0
            } else {
                rect.center().y - 23.0
            },
        ),
        vec2(46.0, 46.0),
    );
    ui.painter().rect(
        tile,
        10,
        if primary {
            Color32::from_rgb(48, 31, 24)
        } else {
            Color32::from_rgb(31, 36, 44)
        },
        Stroke::new(1.0_f32, line),
        StrokeKind::Inside,
    );
    icon(
        ui,
        tile.shrink(11.0),
        selection,
        if primary { ORANGE } else { MUTED },
    );
    let text_left = if compact {
        rect.left() + 16.0
    } else {
        tile.right() + 13.0
    };
    let title_top = if compact {
        rect.top() + 69.0
    } else {
        rect.center().y - 21.0
    };
    ui.painter().text(
        pos2(text_left, title_top),
        Align2::LEFT_TOP,
        title,
        FontId::proportional(if compact { 17.0 } else { 18.0 }),
        Color32::from_rgb(237, 240, 247),
    );
    if !compact {
        ui.painter().text(
            pos2(text_left, title_top + 29.0),
            Align2::LEFT_TOP,
            detail,
            FontId::proportional(13.0),
            MUTED,
        );
    }
    response.on_hover_text(detail).clicked()
}

fn icon(ui: &Ui, rect: Rect, selection: Selection, color: Color32) {
    let point = |x, y| {
        pos2(
            rect.left() + rect.width() * x / 24.0,
            rect.top() + rect.height() * y / 24.0,
        )
    };
    let stroke = Stroke::new(1.6_f32, color);
    let line = |points: &[(f32, f32)]| {
        ui.painter().add(egui::Shape::line(
            points.iter().map(|&(x, y)| point(x, y)).collect(),
            stroke,
        ));
    };
    match selection {
        Selection::Folder => line(&[
            (3.0, 7.0),
            (10.0, 7.0),
            (12.0, 9.0),
            (21.0, 9.0),
            (21.0, 20.0),
            (3.0, 20.0),
            (3.0, 5.0),
            (10.0, 5.0),
            (12.0, 7.0),
        ]),
        Selection::Remux => {
            line(&[(3.0, 7.0), (20.0, 7.0), (16.0, 3.0)]);
            line(&[(21.0, 17.0), (4.0, 17.0), (8.0, 21.0)]);
        }
        _ => {
            line(&[
                (14.0, 3.0),
                (5.0, 3.0),
                (5.0, 21.0),
                (20.0, 21.0),
                (20.0, 9.0),
                (14.0, 3.0),
                (14.0, 9.0),
                (20.0, 9.0),
            ]);
            line(&[(10.0, 12.0), (15.0, 15.0), (10.0, 18.0), (10.0, 12.0)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_three_start_cards_share_bounds_and_remux_is_clickable() {
        for size in [vec2(820.0, 460.0), vec2(1150.0, 680.0)] {
            let context = egui::Context::default();
            let screen = Rect::from_min_size(pos2(0.0, 0.0), size);
            let mut selected = None;
            let mut render = |events| {
                context.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |context| {
                        egui::CentralPanel::default().frame(egui::Frame::NONE).show(
                            context,
                            |ui| {
                                selected = welcome(ui).or(selected);
                            },
                        );
                    },
                )
            };
            let output = render(Vec::new());
            let cards: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Rect(rect) = &shape.shape
                        && rect.rect.height() >= 110.0
                        && rect.rect.height() < 130.0
                    {
                        return Some(rect.rect);
                    }
                    None
                })
                .collect();
            assert_eq!(cards.len(), 3);
            for card in &cards {
                assert!(screen.contains_rect(*card));
                assert_eq!(card.size(), cards[0].size());
                assert_eq!(card.top(), cards[0].top());
            }
            let point = cards[2].center();
            render(vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            render(vec![egui::Event::PointerButton {
                pos: point,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert!(matches!(selected, Some(Selection::Remux)));
        }
    }
}
