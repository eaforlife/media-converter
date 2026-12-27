use super::{MUTED, ORANGE, Workspace, card, section_label};
use crate::media::{Kind, Source};
use eframe::egui::{self, Color32, FontId, Rect, RichText, Ui, Vec2, pos2, vec2};

pub(super) const BACKGROUND: Color32 = Color32::from_rgb(11, 14, 19);
pub(super) const TOPBAR: Color32 = Color32::from_rgb(16, 19, 25);
pub(super) const SIDEBAR: Color32 = Color32::from_rgb(14, 17, 22);
const SELECTED: Color32 = Color32::from_rgb(26, 30, 38);
const SOURCE_ROW_HEIGHT: f32 = 76.0;

pub(super) struct Panes {
    pub sidebar: Rect,
    pub work: Rect,
    pub footer: Rect,
}

impl Panes {
    pub fn new(window: Rect) -> Self {
        let sidebar_width: f32 = if window.width() > 1220.0 {
            290.0
        } else {
            250.0
        };
        let divider = window.left() + sidebar_width.min(window.width() * 0.33);
        let footer_top = window.bottom() - 148.0_f32.min(window.height() * 0.33);
        Self {
            sidebar: Rect::from_min_max(window.min, pos2(divider, window.bottom())),
            work: Rect::from_min_max(
                pos2(divider, window.top()),
                pos2(window.right(), footer_top),
            ),
            footer: Rect::from_min_max(pos2(divider, footer_top), window.max),
        }
    }
}

pub(super) fn pane<R>(
    ui: &mut Ui,
    id: &str,
    bounds: Rect,
    padding: Vec2,
    fill: Color32,
    draw: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.painter().rect_filled(bounds, 0, fill);
    let content = bounds.shrink2(padding);
    let mut child = ui.new_child(egui::UiBuilder::new().id_salt(id).max_rect(content));
    child.set_clip_rect(ui.clip_rect().intersect(bounds));
    child.set_width(content.width());
    draw(&mut child)
}

#[derive(Default)]
pub(super) struct SourceAction {
    pub select: Option<usize>,
    pub remove: Option<usize>,
    pub append: bool,
}

pub(super) fn sources(ui: &mut Ui, workspace: &Workspace, busy: bool) -> SourceAction {
    let mut result = SourceAction::default();
    let width = ui.available_width();
    let can_append = workspace.routing.is_none() && workspace.folder.is_none();
    ui.horizontal(|ui| {
        section_label(ui, "SOURCES");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(workspace.sources.len().to_string()).color(MUTED));
        });
    });
    let list_height = (ui.available_height() - if can_append { 54.0 } else { 0.0 }).max(0.0);
    egui::ScrollArea::vertical()
        .id_salt("source_list")
        .auto_shrink([false, true])
        .max_height(list_height)
        .show_rows(
            ui,
            SOURCE_ROW_HEIGHT,
            workspace.sources.len(),
            |ui, rows| {
                let width = ui.available_width().min(width);
                for index in rows {
                    let source = &workspace.sources[index];
                    let remux = workspace.routing.is_some();
                    let allow_remove = !remux;
                    let (rect, _) = ui
                        .allocate_exact_size(vec2(width, SOURCE_ROW_HEIGHT), egui::Sense::hover());
                    let row = rect.shrink2(vec2(0.0, 2.0));
                    let remove_rect = Rect::from_center_size(
                        pos2(row.right() - 25.0, row.center().y),
                        vec2(44.0, 44.0),
                    );
                    let response = ui
                        .interact(
                            row,
                            ui.id().with(("source", index)),
                            if remux || busy {
                                egui::Sense::hover()
                            } else {
                                egui::Sense::click()
                            },
                        )
                        .on_hover_text(source.path.display().to_string());
                    let active = !remux && index == workspace.selected;
                    if !remux {
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                !busy,
                                active,
                                source.name(),
                            )
                        });
                    }
                    ui.painter().rect(
                        row,
                        10,
                        if active {
                            SELECTED
                        } else if response.hovered() {
                            Color32::from_rgb(22, 27, 34)
                        } else {
                            Color32::from_rgb(17, 21, 27)
                        },
                        egui::Stroke::new(
                            1.0_f32,
                            if active {
                                Color32::from_rgb(111, 65, 46)
                            } else {
                                super::BORDER
                            },
                        ),
                        egui::StrokeKind::Inside,
                    );
                    if active {
                        ui.painter().rect_filled(
                            Rect::from_center_size(
                                pos2(row.right() - 2.0, row.center().y),
                                vec2(2.0, 23.0),
                            ),
                            1,
                            ORANGE,
                        );
                    }
                    let tag = if remux {
                        if index == 0 {
                            "A".to_owned()
                        } else {
                            "B".to_owned()
                        }
                    } else {
                        extension(source)
                    };
                    let tile = Rect::from_min_size(
                        pos2(row.left() + 8.0, row.center().y - 19.0),
                        vec2(38.0, 38.0),
                    );
                    ui.painter().rect(
                        tile,
                        7,
                        Color32::from_rgb(43, 29, 25),
                        egui::Stroke::new(1.0_f32, Color32::from_rgb(77, 43, 32)),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().text(
                        tile.center(),
                        egui::Align2::CENTER_CENTER,
                        tag,
                        FontId::monospace(11.0),
                        ORANGE,
                    );
                    let text_rect = Rect::from_min_max(
                        pos2(tile.right() + 9.0, row.center().y - 19.0),
                        pos2(
                            if allow_remove {
                                remove_rect.left() - 4.0
                            } else {
                                row.right() - 9.0
                            },
                            row.center().y + 23.0,
                        ),
                    );
                    let painter = ui
                        .painter()
                        .with_clip_rect(ui.clip_rect().intersect(text_rect));
                    let name = source.name();
                    let mut job = egui::text::LayoutJob::simple(
                        name,
                        FontId::proportional(14.0),
                        Color32::from_rgb(228, 231, 235),
                        text_rect.width(),
                    );
                    job.wrap.max_rows = 1;
                    let text = painter.layout_job(job);
                    painter.galley(text_rect.min, text, Color32::from_rgb(228, 231, 235));
                    if let Some(size) = source.size {
                        painter.text(
                            text_rect.min + vec2(0.0, 23.0),
                            egui::Align2::LEFT_TOP,
                            format_size(size),
                            FontId::proportional(12.0),
                            MUTED,
                        );
                    }
                    let mut remove_clicked = false;
                    if allow_remove {
                        let remove = ui
                            .interact(
                                remove_rect,
                                ui.id().with(("remove_source", index)),
                                if busy {
                                    egui::Sense::hover()
                                } else {
                                    egui::Sense::click()
                                },
                            )
                            .on_hover_text("Remove source");
                        remove.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                !busy,
                                format!("Remove {}", source.name()),
                            )
                        });
                        if remove.hovered() && !busy {
                            ui.painter().rect_filled(
                                remove_rect.shrink(3.0),
                                8,
                                Color32::from_rgb(55, 29, 33),
                            );
                        }
                        let center = remove_rect.center();
                        let stroke = egui::Stroke::new(
                            1.6_f32,
                            if busy {
                                MUTED
                            } else {
                                Color32::from_rgb(223, 134, 130)
                            },
                        );
                        ui.painter().line_segment(
                            [center - vec2(5.0, 5.0), center + vec2(5.0, 5.0)],
                            stroke,
                        );
                        ui.painter().line_segment(
                            [center + vec2(-5.0, 5.0), center + vec2(5.0, -5.0)],
                            stroke,
                        );
                        remove_clicked = remove.clicked();
                        if remove_clicked {
                            result.remove = Some(index);
                        }
                    }
                    if response.clicked() && !remove_clicked {
                        result.select = Some(index);
                    }
                }
            },
        );
    if can_append {
        result.append = ui
            .add_enabled(
                !busy,
                egui::Button::new("+  Add files").min_size(vec2(width, 44.0)),
            )
            .clicked();
    }
    result
}

pub(super) fn extension(source: &Source) -> String {
    source
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .map_or_else(
            || "FILE".into(),
            |ext| ext.chars().take(4).collect::<String>().to_uppercase(),
        )
}

pub(super) fn duration(source: &Source) -> String {
    source.duration.map_or_else(
        || "Unknown".into(),
        |seconds| timestamp(seconds.round() as u64),
    )
}

pub(super) fn timestamp(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn format_size(size: u64) -> String {
    if size >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", size as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if size >= 1024 * 1024 {
        format!("{:.1} MB", size as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", size as f64 / 1024.0)
    }
}

pub(super) fn track_count(source: &Source, kind: Kind) -> usize {
    source.tracks(kind).count()
}

pub(super) fn summary(ui: &mut Ui, workspace: &Workspace) {
    let route = workspace.route();
    let source = &workspace.sources[route.video];
    if let Some(video) = source.video() {
        card(ui, |ui| {
            section_label(ui, "VIDEO SOURCE");
            ui.heading("Detected video properties");
            let hdr = if video.hdr() { "HDR" } else { "SDR" };
            let details = [
                ("Codec", video.codec.to_uppercase()),
                ("Profile", video.profile.clone()),
                ("Pixel format", video.pix_fmt.clone()),
                ("Dimensions", format!("{} × {}", video.width, video.height)),
                (
                    "Frame rate",
                    video
                        .fps()
                        .map_or_else(|| "Unknown".into(), |fps| format!("{fps:.3} fps")),
                ),
                ("Dynamic range", hdr.to_owned()),
                ("Duration", duration(source)),
                ("Dolby Vision", yes_no(video.dolby_vision())),
                (
                    "HEVC Main10",
                    yes_no(
                        video.codec == "hevc"
                            && (video.profile.contains("Main 10") || video.pix_fmt.contains("10")),
                    ),
                ),
            ];
            details_grid(ui, &details);
        });
    } else if let Some(track) = workspace.sources[route.audio].tracks(Kind::Audio).next() {
        card(ui, |ui| {
            section_label(ui, "AUDIO SOURCE");
            ui.heading("Detected audio properties");
            let selected = &workspace.sources[route.audio];
            details_grid(
                ui,
                &[
                    ("Codec", track.codec.to_uppercase()),
                    ("Channels", track.channels.to_string()),
                    ("Layout", track.channel_layout.clone()),
                    (
                        "Sample rate",
                        track
                            .sample_rate
                            .parse::<f64>()
                            .ok()
                            .map_or_else(String::new, |hz| format!("{} kHz", hz / 1000.0)),
                    ),
                    ("Duration", duration(selected)),
                    (
                        "Lyrics",
                        if selected.path.with_extension("lrc").is_file() {
                            "Sidecar detected".into()
                        } else {
                            "None detected".into()
                        },
                    ),
                ],
            );
        });
    }
    for (kind, index, label) in [
        (Kind::Audio, route.audio, "AUDIO SOURCE"),
        (Kind::Subtitle, route.subtitle, "SUBTITLE SOURCE"),
    ] {
        if source.video().is_none() && workspace.routing.is_none() {
            continue;
        }
        detected_tracks(ui, &workspace.sources[index], kind, label);
    }
    if source.video().is_some() {
        card(ui, |ui| {
            ui.horizontal(|ui| {
                section_label(ui, "CHAPTERS");
                ui.label(if source.chapter_count == 0 {
                    "No chapters detected".to_owned()
                } else {
                    format!(
                        "{} {} detected",
                        source.chapter_count,
                        if source.chapter_count == 1 {
                            "chapter"
                        } else {
                            "chapters"
                        }
                    )
                });
            });
        });
    }
}

fn yes_no(value: bool) -> String {
    if value { "Yes" } else { "No" }.to_owned()
}

fn details_grid(ui: &mut Ui, details: &[(&str, String)]) {
    for row in details.chunks(3) {
        ui.columns(3, |columns| {
            for (column, (label, value)) in columns.iter_mut().zip(row) {
                egui::Frame::new()
                    .fill(BACKGROUND)
                    .corner_radius(7)
                    .inner_margin(10)
                    .show(column, |ui| {
                        ui.set_min_width(ui.available_width());
                        section_label(ui, label);
                        ui.add(
                            egui::Label::new(
                                RichText::new(if value.is_empty() { "Unknown" } else { value })
                                    .size(15.0)
                                    .strong(),
                            )
                            .truncate(),
                        );
                    });
            }
        });
    }
}

fn detected_tracks(ui: &mut Ui, selected: &Source, kind: Kind, label: &str) {
    let count = track_count(selected, kind);
    card(ui, |ui| {
        section_label(ui, label);
        ui.heading(format!(
            "{count} detected {}",
            if count == 1 { "track" } else { "tracks" }
        ));
        for (order, stream) in selected.tracks(kind).enumerate() {
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong(format!("{}. {}", order + 1, stream.language()));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let description = if kind == Kind::Audio {
                        format!(
                            "{} · {} channels",
                            stream.codec.to_uppercase(),
                            stream.channels
                        )
                    } else {
                        format!(
                            "{} · {}",
                            stream.codec.to_uppercase(),
                            if stream.text_subtitle() {
                                "Text"
                            } else {
                                "Image based"
                            }
                        )
                    };
                    ui.add(egui::Label::new(RichText::new(description).color(MUTED)).truncate());
                });
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn workspace_bounds_keep_queue_out_of_work_and_destination() {
        for size in [
            vec2(820.0, 560.0),
            vec2(1150.0, 780.0),
            vec2(1920.0, 1080.0),
        ] {
            let window = Rect::from_min_size(pos2(0.0, 60.0), size);
            let panes = Panes::new(window);
            assert_eq!(panes.sidebar.right(), panes.work.left());
            assert_eq!(panes.work.left(), panes.footer.left());
            assert_eq!(panes.work.bottom(), panes.footer.top());
            assert_eq!(panes.footer.right_bottom(), window.right_bottom());
            assert!(panes.sidebar.width() <= 290.0);
            assert!(panes.work.width() >= 550.0);
        }
    }

    #[test]
    fn long_batches_render_and_select_rows_inside_the_sidebar() {
        let video: crate::media::Stream = serde_json::from_value(serde_json::json!({
            "index": 0,
            "codec_type": "video",
            "codec_name": "hevc",
            "width": 3840,
            "height": 2160,
        }))
        .unwrap();
        let workspace = Workspace {
            sources: (0..250)
                .map(|index| Source {
                    path: PathBuf::from(format!(
                        "Episode {index:03} {}.mkv",
                        "very long name ".repeat(15)
                    )),
                    size: Some(1024 * 1024),
                    chapter_count: 0,
                    duration: None,
                    streams: vec![video.clone()],
                    format: "matroska".into(),
                    crop: None,
                    preview: None,
                })
                .collect(),
            tracks: Vec::new(),
            options: Vec::new(),
            previews: vec![None; 250],
            selected: 0,
            routing: None,
            tab: super::super::SUMMARY,
            output: None,
            folder: None,
            series_folder: None,
            metadata_only: false,
            sync_tracks: false,
            save_preset: None,
        };
        let context = egui::Context::default();
        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(820.0, 560.0));
        let panes = Panes::new(rect);
        let selected = std::cell::Cell::new(None);
        let removed = std::cell::Cell::new(None);
        let render = |events| {
            context.run(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |context| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(context, |ui| {
                            let action = pane(
                                ui,
                                "sources",
                                panes.sidebar,
                                vec2(12.0, 14.0),
                                SIDEBAR,
                                |ui| sources(ui, &workspace, false),
                            );
                            selected.set(action.select);
                            removed.set(action.remove);
                            pane(ui, "work", panes.work, vec2(16.0, 12.0), BACKGROUND, |ui| {
                                let preview =
                                    ui.scope(|ui| super::super::source_hero(ui, &workspace, true));
                                assert!(preview.response.rect.height() < 150.0);
                                ui.label("Active workspace");
                            });
                            pane(
                                ui,
                                "destination",
                                panes.footer,
                                vec2(16.0, 11.0),
                                TOPBAR,
                                |ui| ui.label("Destination"),
                            );
                        });
                },
            )
        };
        let output = render(Vec::new());
        let rows: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.text().starts_with("Episode")
                    && text.pos.x < panes.sidebar.right()
                {
                    assert!(clipped.clip_rect.right() <= panes.sidebar.right());
                    return Some(text.pos);
                }
                None
            })
            .collect();
        assert!(
            (2..12).contains(&rows.len()),
            "row rendering should stay bounded by the visible list"
        );
        let point = rows[1] + vec2(10.0, 7.0);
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
        assert_eq!(selected.get(), Some(1));
        let blank = pos2(panes.sidebar.right() - 15.0, rows[1].y + 42.0);
        for pressed in [true, false] {
            render(vec![
                egui::Event::PointerMoved(blank),
                egui::Event::PointerButton {
                    pos: blank,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert_eq!(
            selected.get(),
            Some(1),
            "blank card space must select the source"
        );
        assert_eq!(removed.get(), None);
        let remove = pos2(panes.sidebar.right() - 37.0, rows[1].y + 19.0);
        for pressed in [true, false] {
            render(vec![
                egui::Event::PointerMoved(remove),
                egui::Event::PointerButton {
                    pos: remove,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert_eq!(removed.get(), Some(1));
        assert_eq!(
            selected.get(),
            None,
            "remove must not also select the source"
        );
    }
}
