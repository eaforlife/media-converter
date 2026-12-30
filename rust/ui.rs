use crate::{
    config::{self, Config, Ini, Result},
    encode::{self, Event, Inputs, Job, Options, Routing, Track, TrackSettings},
    install,
    media::{self, Kind, Scan, Source, Stream},
    runtime::{self, Runtime, Update},
};
use eframe::egui::{self, Color32, RichText, ScrollArea, Ui};
use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

mod landing;
mod layout;
mod track_labels;

const ORANGE: Color32 = Color32::from_rgb(255, 107, 53);
const SURFACE: Color32 = Color32::from_rgb(20, 24, 32);
const MUTED: Color32 = Color32::from_rgb(148, 158, 175);
const SUMMARY: usize = 4;
const TABS: [(usize, &str); 5] = [
    (SUMMARY, "Summary"),
    (0, "Video"),
    (1, "Audio"),
    (2, "Subtitles"),
    (3, "Filters"),
];
const BORDER: Color32 = Color32::from_rgb(37, 43, 54);

enum Message {
    Config(Box<Config>, Update),
    Ready(Box<Runtime>),
    Notice(String),
    Scanned(Vec<Result<Source>>, Selection),
    Progress(usize, Event),
    Finished(usize, Result<()>),
    Error(String),
    Restart,
}

#[derive(Clone, Copy)]
enum Selection {
    Files,
    Append,
    Folder,
    Remux,
}

struct Workspace {
    sources: Vec<Source>,
    tracks: Vec<TrackSettings>,
    options: Vec<Options>,
    previews: Vec<Option<egui::TextureHandle>>,
    selected: usize,
    routing: Option<Routing>,
    tab: usize,
    output: Option<PathBuf>,
    folder: Option<PathBuf>,
    series_folder: Option<String>,
    metadata_only: bool,
    sync_tracks: bool,
    save_preset: Option<String>,
}

fn audio_format(options: &Options) -> &str {
    if matches!(options.format.as_str(), "m4a" | "mka" | "opus" | "source") {
        &options.format
    } else if options.audio_codec == "libopus" {
        "opus"
    } else {
        "m4a"
    }
}

impl Workspace {
    fn setup(
        mut sources: Vec<Source>,
        selection: Selection,
        config: &Config,
        encoders: &[String],
        context: &egui::Context,
    ) -> Result<Self> {
        let routing = matches!(selection, Selection::Remux).then(|| Routing::pair(&sources));
        let mut options = Vec::with_capacity(sources.len());
        let mut tracks = Vec::with_capacity(sources.len());
        let mut previews = Vec::with_capacity(sources.len());
        for (index, source) in sources.iter_mut().enumerate() {
            if source.video().is_some() {
                add_sidecars(source);
            }
            let video = source.video();
            let audio_only = video.is_none() && routing.is_none();
            let short_music_video = video.is_some()
                && source.duration.is_some_and(|duration| {
                    config
                        .ini
                        .number::<f64>("Music Video Workflow", "max_duration_seconds")
                        .is_ok_and(|maximum| duration < maximum)
                })
                && (!config
                    .ini
                    .flag("Music Video Workflow", "require_attached_cover_art")?
                    || source
                        .streams
                        .iter()
                        .any(|stream| stream.flag("attached_pic")));
            let current = config.settings["lastPreset"].as_str().filter(|name| {
                config.presets.0.contains_key(*name) || config.custom.0.contains_key(*name)
            });
            let name = if short_music_video && routing.is_none() {
                "Music Video"
            } else {
                current.unwrap_or(config.ini.required("UI Defaults", "default_video_preset")?)
            };
            let mut preset =
                Options::preset(&config.ini, preset_ini(config, name), name, video, encoders)?;
            if audio_only {
                preset.format = audio_format(&preset).to_owned();
            }
            tracks.push(TrackSettings::new(source, &preset));
            options.push(preset);
            previews.push(
                source
                    .preview
                    .take()
                    .and_then(|bytes| image::load_from_memory(&bytes).ok())
                    .map(|preview| {
                        let image = preview.to_rgba8();
                        context.load_texture(
                            format!("preview-{index}"),
                            egui::ColorImage::from_rgba_unmultiplied(
                                [image.width() as usize, image.height() as usize],
                                image.as_raw(),
                            ),
                            egui::TextureOptions::LINEAR,
                        )
                    }),
            );
        }
        if let Some(routing) = routing {
            let mut selected = options[routing.video].clone();
            if sources.iter().all(|source| source.video().is_none()) {
                selected.format = audio_format(&selected).to_owned();
            }
            tracks = sources
                .iter()
                .map(|source| TrackSettings::new(source, &selected))
                .collect();
            options[0] = selected;
        }
        let tab = SUMMARY;
        let series_folder = if matches!(selection, Selection::Folder) {
            let series: Option<Vec<_>> = sources
                .iter()
                .map(|source| media::episode(&source.path.file_stem()?.to_string_lossy()))
                .collect();
            series.and_then(|episodes| {
                let first = episodes.first()?;
                let years: BTreeSet<_> =
                    episodes.iter().filter_map(|episode| episode.year).collect();
                if years.len() > 1
                    || episodes
                        .iter()
                        .any(|episode| episode.title.to_lowercase() != first.title.to_lowercase())
                {
                    return None;
                }
                Some(media::path_segment(&years.first().map_or_else(
                    || first.title.clone(),
                    |year| format!("{} ({year})", first.title),
                )))
            })
        } else {
            None
        };
        Ok(Self {
            sources,
            tracks,
            options,
            previews,
            selected: 0,
            routing,
            tab,
            output: None,
            folder: None,
            series_folder,
            metadata_only: false,
            sync_tracks: config
                .ini
                .flag("UI Defaults", "apply_metadata_changes_to_queue")?,
            save_preset: None,
        })
    }

    fn route(&self) -> Routing {
        self.routing
            .unwrap_or_else(|| Routing::single(self.selected))
    }

    fn default_output(&self, index: usize, config: &Config) -> PathBuf {
        let source = &self.sources[index];
        let parent = self
            .folder
            .as_deref()
            .or_else(|| source.path.parent())
            .unwrap_or(Path::new("."));
        let directory = parent.join("Converted");
        if self.folder.is_some() && source.video().is_some() {
            let name = source
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy();
            let episode = media::episode(&name);
            if let (Some(series), Some(episode)) = (&self.series_folder, &episode) {
                return directory
                    .join(series)
                    .join(format!("Season {:02}", episode.season));
            }
            if episode.is_none() && setting(config, "smartFileNaming", true) {
                let (title, year) = media::movie(&name);
                return directory
                    .join(year.map_or(title.clone(), |year| format!("{title} ({year})")));
            }
        }
        let directory = if source.video().is_none()
            && self.routing.is_none()
            && config.settings["separateAudioDirectory"]
                .as_bool()
                .unwrap_or(true)
        {
            directory.join("Audio")
        } else {
            directory
        };
        if let Some(root) = &self.folder
            && let Some(parent) = source.path.parent()
            && let Ok(relative) = parent.strip_prefix(root)
        {
            directory.join(relative)
        } else {
            directory
        }
    }

    fn make_job(&self, index: usize, config: &Config, runtime: &Runtime) -> Result<Job> {
        let channel = runtime.channel(setting(config, "useStableFfmpeg", true));
        let cuda = if setting(config, "hardwareAcceleration", true) {
            &channel.capabilities.cuvid[..]
        } else {
            &[]
        };
        let routing = self.routing.unwrap_or_else(|| Routing::single(index));
        let directory = self
            .output
            .clone()
            .unwrap_or_else(|| self.default_output(routing.video, config));
        Inputs {
            sources: &self.sources,
            tracks: &self.tracks,
            routing,
            options: &self.options[index],
        }
        .job(
            &config.ini,
            &directory,
            setting(config, "smartFileNaming", true),
            self.metadata_only,
            cuda,
            channel.capabilities.fdk,
        )
    }
}

fn preset_ini<'a>(config: &'a Config, name: &str) -> &'a Ini {
    if config.custom.0.contains_key(name) {
        &config.custom
    } else {
        &config.presets
    }
}

fn setting(config: &Config, name: &str, default: bool) -> bool {
    config.settings[name].as_bool().unwrap_or(default)
}

fn add_sidecars(source: &mut Source) {
    let Some(folder) = source.path.parent() else {
        return;
    };
    let Some(stem) = source.path.file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let paths: Vec<_> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case(stem)
                        || name
                            .get(..stem.len())
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(stem))
                            && name
                                .get(stem.len()..)
                                .is_some_and(|suffix| suffix.starts_with('.'))
                })
        })
        .collect();
    for path in paths {
        let _ = import_subtitle(source, path);
    }
}

fn import_subtitle(source: &mut Source, path: PathBuf) -> Result<usize> {
    let codec = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "srt" => "subrip",
        "vtt" => "webvtt",
        _ => return Err("Choose a UTF-8 SRT or WebVTT file".into()),
    };
    if fs::metadata(&path)?.len() > 16 * 1024 * 1024 {
        return Err("Subtitle file exceeds 16 MB".into());
    }
    let text = fs::read_to_string(&path)?;
    if text.contains('\0') {
        return Err("Subtitle file must use UTF-8 text".into());
    }
    if let Some(stream) = source
        .streams
        .iter()
        .find(|stream| stream.external.as_ref() == Some(&path))
    {
        return Ok(stream.index);
    }
    let index = source
        .streams
        .iter()
        .map(|stream| stream.index)
        .max()
        .map_or(0, |index| index + 1);
    let tags: Vec<_> = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .split('.')
        .skip(1)
        .collect();
    let language = tags
        .iter()
        .rev()
        .find(|tag| {
            (2..=3).contains(&tag.len())
                && tag.bytes().all(|b| b.is_ascii_alphabetic())
                && !["sdh", "hi"].contains(tag)
        })
        .copied()
        .unwrap_or("und");
    let mut stream: Stream = serde_json::from_value(serde_json::json!({
        "index": index, "codec_type": "subtitle", "codec_name": codec,
        "tags": {"language": language},
        "disposition": {
            "forced": u8::from(tags.contains(&"forced")),
            "hearing_impaired": u8::from(tags.contains(&"sdh") || tags.contains(&"hi"))
        }
    }))?;
    stream.external = Some(path);
    source.streams.push(stream);
    Ok(index)
}

struct Queue {
    jobs: Vec<Job>,
    progress: Vec<f32>,
    status: Vec<String>,
    throughput: Vec<String>,
    bitrate: Vec<String>,
    cancel: Vec<Arc<AtomicBool>>,
    log: Vec<VecDeque<String>>,
    page: JobPage,
    started: Vec<Option<Instant>>,
    ended: Vec<Option<Instant>>,
    finished: usize,
}

#[derive(Default)]
struct JobPage {
    index: usize,
    browsing: bool,
}

impl JobPage {
    fn select(&mut self, index: usize, running: bool) {
        self.index = index;
        self.browsing = !running;
    }

    fn started(&mut self, index: usize) {
        if !self.browsing || self.index == index {
            self.select(index, true);
        }
    }
}

impl Queue {
    fn log(&mut self, job: usize, message: String) {
        let lines = &mut self.log[job];
        if lines.len() == 240 {
            lines.remove(1);
        }
        lines.push_back(message);
    }
}

pub struct App {
    config: Option<Box<Config>>,
    runtime: Option<Runtime>,
    update: Update,
    executable: PathBuf,
    workspace: Option<Workspace>,
    queue: Option<Queue>,
    scan_folder: Option<PathBuf>,
    busy: bool,
    updating: bool,
    close_after_cancel: bool,
    notice: String,
    startup: VecDeque<String>,
    show_settings: bool,
    show_notice: bool,
    #[cfg(windows)]
    taskbar: crate::taskbar::Taskbar,
    tx: mpsc::Sender<Message>,
    rx: mpsc::Receiver<Message>,
}

impl App {
    pub fn new(context: &eframe::CreationContext<'_>, executable: PathBuf) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = layout::BACKGROUND;
        visuals.extreme_bg_color = Color32::from_rgb(10, 12, 16);
        visuals.widgets.noninteractive.bg_stroke.color = BORDER;
        visuals.window_fill = SURFACE;
        visuals.selection.bg_fill = Color32::from_rgb(104, 50, 30);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(25, 30, 38);
        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(25, 30, 38);
        visuals.widgets.inactive.bg_stroke.color = BORDER;
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(34, 40, 49);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(34, 40, 49);
        visuals.widgets.active.bg_fill = Color32::from_rgb(64, 40, 32);
        visuals.widgets.active.fg_stroke.color = Color32::from_rgb(233, 236, 242);
        visuals.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(191, 199, 210);
        visuals.selection.stroke.color = ORANGE;
        visuals.widgets.inactive.fg_stroke.color = Color32::from_rgb(222, 226, 234);
        visuals.widgets.hovered.bg_stroke.color = Color32::from_rgb(69, 77, 89);
        visuals.widgets.active.bg_stroke.color = ORANGE;
        #[cfg(windows)]
        if let Some(font) = std::env::var_os("WINDIR")
            .and_then(|dir| std::fs::read(PathBuf::from(dir).join("Fonts/segoeui.ttf")).ok())
        {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("Segoe UI".into(), egui::FontData::from_owned(font).into());
            fonts
                .families
                .get_mut(&egui::FontFamily::Proportional)
                .unwrap()
                .insert(0, "Segoe UI".into());
            context.egui_ctx.set_fonts(fonts);
        }
        context.egui_ctx.set_theme(egui::Theme::Dark);
        context.egui_ctx.set_visuals_of(egui::Theme::Dark, visuals);
        context.egui_ctx.style_mut_of(egui::Theme::Dark, |style| {
            style.spacing.item_spacing = egui::vec2(12.0, 10.0);
            style.spacing.button_padding = egui::vec2(12.0, 7.0);
            style.spacing.interact_size = egui::vec2(44.0, 44.0);
            style.spacing.combo_width = 180.0;
            style.spacing.slider_width = 300.0;
            style.spacing.slider_rail_height = 6.0;
            style.spacing.icon_width = 22.0;
            style.spacing.icon_width_inner = 14.0;
            style.spacing.scroll.bar_width = 10.0;
            style.animation_time = 0.16;
            for widgets in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
            ] {
                widgets.corner_radius = egui::CornerRadius::same(8);
            }
            style.visuals.popup_shadow = egui::epaint::Shadow {
                offset: [0, 5],
                blur: 18,
                spread: 2,
                color: Color32::from_black_alpha(100),
            };
            style.spacing.window_margin = egui::Margin::same(16);
            style
                .text_styles
                .insert(egui::TextStyle::Body, egui::FontId::proportional(15.0));
            style
                .text_styles
                .insert(egui::TextStyle::Button, egui::FontId::proportional(15.0));
        });
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            config: None,
            runtime: None,
            update: Update {
                available: None,
                required: None,
            },
            executable,
            workspace: None,
            queue: None,
            scan_folder: None,
            busy: true,
            updating: false,
            close_after_cancel: false,
            notice: "Loading configuration".into(),
            startup: VecDeque::new(),
            show_settings: false,
            show_notice: false,
            #[cfg(windows)]
            taskbar: crate::taskbar::Taskbar::new(),
            tx,
            rx,
        };
        app.initialize(&context.egui_ctx);
        app
    }

    fn initialize(&mut self, context: &egui::Context) {
        self.busy = true;
        let executable = self.executable.clone();
        let send = sender(&self.tx, context);
        thread::spawn(move || {
            match install::cleanup(&executable) {
                Ok(messages) => {
                    for message in messages {
                        send(Message::Notice(message));
                    }
                }
                Err(error) => send(Message::Notice(format!("Install cleanup: {error}"))),
            }
            match Config::load(&executable) {
                Ok(mut config) => {
                    let update = if config.packaged {
                        match runtime::check_update(&config.ini) {
                            Ok(update) => update,
                            Err(err) => {
                                send(Message::Error(err.to_string()));
                                return;
                            }
                        }
                    } else {
                        Update {
                            available: None,
                            required: None,
                        }
                    };
                    if config.packaged && update.required.is_none() {
                        for detail in runtime::refresh_configuration(&mut config) {
                            send(Message::Notice(detail));
                        }
                    }
                    send(Message::Config(Box::new(config), update));
                }
                Err(error) => send(Message::Error(error.to_string())),
            }
        });
    }

    fn initialize_runtime(&mut self, context: &egui::Context) {
        let send = sender(&self.tx, context);
        let executable = self.executable.clone();
        thread::spawn(move || {
            match Config::load(&executable).and_then(|config| {
                Runtime::load(&config, &|message| send(Message::Notice(message)))
            }) {
                Ok(runtime) => send(Message::Ready(Box::new(runtime))),
                Err(error) => send(Message::Error(error.to_string())),
            }
        });
    }

    fn messages(&mut self, context: &egui::Context) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Message::Config(config, update) => {
                    self.config = Some(config);
                    self.update = update;
                    self.busy = self.update.required.is_none();
                    if self.busy {
                        self.initialize_runtime(context);
                    }
                }
                Message::Ready(runtime) => {
                    crate::logs::app(format!(
                        "Ready: {}. Encoders {:?}, decoders {:?}, FDK AAC {}",
                        runtime.stable.version,
                        runtime.stable.capabilities.encoders,
                        runtime.stable.capabilities.cuvid,
                        runtime.stable.capabilities.fdk
                    ));
                    self.runtime = Some(*runtime);
                    self.busy = false;
                    self.notice.clear();
                }
                Message::Notice(notice) => {
                    crate::logs::app(&notice);
                    push(&mut self.startup, notice.clone());
                    self.notice = notice;
                }
                Message::Scanned(results, selection) => {
                    let mut sources = Vec::new();
                    let mut errors = Vec::new();
                    for result in results {
                        match result {
                            Ok(source) => sources.push(source),
                            Err(error) => errors.push(error.to_string()),
                        }
                    }
                    if matches!(selection, Selection::Append)
                        && let Some(workspace) = &self.workspace
                    {
                        let video = workspace.sources[0].video().is_some();
                        sources.retain(|source| {
                            source.video().is_some() == video
                                && !workspace.sources.iter().any(|existing| {
                                    existing.path == source.path
                                        || cfg!(windows)
                                            && existing
                                                .path
                                                .as_os_str()
                                                .eq_ignore_ascii_case(source.path.as_os_str())
                                })
                        });
                    }
                    let ready = if matches!(selection, Selection::Remux) {
                        sources.len() == 2
                    } else {
                        !sources.is_empty()
                    };
                    if ready {
                        if !matches!(selection, Selection::Remux) {
                            let video_batch = sources[0].video().is_some();
                            sources.retain(|source| source.video().is_some() == video_batch);
                        }
                        let config = self.config.as_mut().unwrap();
                        let channel = self.runtime.as_ref().unwrap().channel(setting(
                            config,
                            "useStableFfmpeg",
                            true,
                        ));
                        let encoders = if setting(config, "hardwareAcceleration", true) {
                            &channel.capabilities.encoders[..]
                        } else {
                            &[]
                        };
                        match Workspace::setup(sources, selection, config, encoders, context) {
                            Ok(mut workspace) => {
                                if matches!(selection, Selection::Append)
                                    && let Some(current) = &mut self.workspace
                                {
                                    let options = current.options[current.selected].clone();
                                    let presets = preset_ini(config, &options.preset);
                                    for ((new, tracks), source) in workspace
                                        .options
                                        .iter_mut()
                                        .zip(&mut workspace.tracks)
                                        .zip(&workspace.sources)
                                    {
                                        *new = options.clone();
                                        if let Err(error) =
                                            new.update_profile(&config.ini, presets, source.video())
                                        {
                                            errors.push(error.to_string());
                                        }
                                        *tracks = TrackSettings::new(source, new);
                                    }
                                    current.sources.append(&mut workspace.sources);
                                    current.tracks.append(&mut workspace.tracks);
                                    current.options.append(&mut workspace.options);
                                    current.previews.append(&mut workspace.previews);
                                    self.notice = errors.join("\n");
                                    if !self.notice.is_empty() {
                                        crate::logs::app(&self.notice);
                                    }
                                    self.busy = false;
                                    continue;
                                }
                                workspace.folder = self.scan_folder.take();
                                let last = workspace.folder.as_deref().or_else(|| {
                                    workspace
                                        .sources
                                        .first()
                                        .and_then(|source| source.path.parent())
                                });
                                if let Some(last) = last {
                                    config.settings["lastSourceDirectory"] =
                                        serde_json::json!(last.to_string_lossy());
                                    if let Err(error) = config.save_settings() {
                                        errors.push(error.to_string());
                                    }
                                }
                                self.workspace = Some(workspace);
                            }
                            Err(error) => errors.push(error.to_string()),
                        }
                    } else if errors.is_empty() {
                        errors.push("No supported media files were found".to_owned());
                    }
                    self.busy = false;
                    self.notice = errors.join("\n");
                    if !self.notice.is_empty() {
                        crate::logs::app(&self.notice);
                    }
                }
                Message::Progress(index, event) => {
                    if let Some(queue) = &mut self.queue {
                        if queue.started[index].is_none() {
                            queue.started[index] = Some(Instant::now());
                            queue.page.started(index);
                            queue.status[index] = "Encoding".into();
                        }
                        match event {
                            Event::Progress(progress) => {
                                queue.progress[index] = queue.progress[index].max(progress);
                                queue.status[index] = "Encoding".into();
                            }
                            Event::Throughput(fps) => {
                                queue.throughput[index] = format!("{fps:.0} fps")
                            }
                            Event::Bitrate(bitrate) => queue.bitrate[index] = bitrate,
                            Event::Message(message) => queue.log(index, message),
                            Event::Detail(_) => (),
                        }
                    }
                }
                Message::Finished(index, result) => {
                    if let Some(queue) = &mut self.queue {
                        queue.finished += 1;
                        queue.ended[index] = Some(Instant::now());
                        queue.progress[index] = 1.0;
                        if !queue.page.browsing
                            && queue.page.index == index
                            && let Some(active) =
                                queue.started.iter().enumerate().rfind(|(i, start)| {
                                    start.is_some() && queue.ended[*i].is_none()
                                })
                        {
                            queue.page.index = active.0;
                        }
                        queue.status[index] = match result {
                            Ok(()) => "Completed".into(),
                            Err(error) => {
                                queue.log(index, error.to_string());
                                if queue.cancel[index].load(Ordering::Relaxed) {
                                    "Cancelled".into()
                                } else {
                                    format!("Failed. {error}")
                                }
                            }
                        };
                    }
                }
                Message::Error(error) => {
                    crate::logs::app(&error);
                    self.busy = false;
                    self.updating = false;
                    self.notice = error;
                }
                Message::Restart => {
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn pick(&mut self, selection: Selection, context: &egui::Context) {
        let config = self.config.as_ref().unwrap();
        let audio: Vec<_> = config.extensions("audio").map(str::to_owned).collect();
        let video: Vec<_> = config.extensions("video").map(str::to_owned).collect();
        let filters: Vec<_> = video.iter().chain(&audio).cloned().collect();
        let dialog = |title| {
            let mut dialog = rfd::FileDialog::new()
                .set_title(title)
                .add_filter("Media files", &filters);
            if let Some(directory) = config.settings["lastSourceDirectory"]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                dialog = dialog.set_directory(directory);
            }
            dialog
        };
        let (paths, folder) = match selection {
            Selection::Files | Selection::Append => {
                (dialog("Select media files").pick_files(), None)
            }
            Selection::Folder => (None, dialog("Select a media folder").pick_folder()),
            Selection::Remux => {
                let Some(a) = dialog("Select Source A").pick_file() else {
                    return;
                };
                let Some(b) = dialog("Select Source B").pick_file() else {
                    return;
                };
                if a.canonicalize()
                    .ok()
                    .zip(b.canonicalize().ok())
                    .is_some_and(|(a, b)| a == b)
                {
                    self.notice = "Choose a different file for Source B".to_owned();
                    return;
                }
                (Some(vec![a, b]), None)
            }
        };
        if paths.is_none() && folder.is_none() {
            return;
        }
        self.scan_folder = folder.clone();
        self.scan(paths.unwrap_or_default(), folder, selection, context);
    }

    fn scan(
        &mut self,
        paths: Vec<PathBuf>,
        folder: Option<PathBuf>,
        selection: Selection,
        context: &egui::Context,
    ) {
        let config = self.config.as_ref().unwrap();
        let channel = self
            .runtime
            .as_ref()
            .unwrap()
            .channel(setting(config, "useStableFfmpeg", true))
            .clone();
        let hardware = setting(config, "hardwareAcceleration", true);
        let samples = config
            .ini
            .number("Video Filters", "auto_crop_samples")
            .unwrap();
        let frames = config
            .ini
            .number("Video Filters", "auto_crop_frames")
            .unwrap();
        let audio: Vec<_> = config.extensions("audio").map(str::to_owned).collect();
        let video: Vec<_> = config.extensions("video").map(str::to_owned).collect();
        let send = sender(&self.tx, context);
        self.notice = "Scanning sources".into();
        self.busy = true;
        thread::spawn(move || {
            let paths = if let Some(folder) = folder {
                send(Message::Notice("Finding media files".into()));
                match media::discover(&folder, &[video.clone(), audio.clone()].concat()) {
                    Ok(mut paths) => {
                        if paths.iter().any(|path| media::extension_is(path, &video)) {
                            paths.retain(|path| media::extension_is(path, &video));
                        }
                        paths
                    }
                    Err(error) => {
                        send(Message::Error(error.to_string()));
                        return;
                    }
                }
            } else {
                paths
            };
            let audio_only = paths.iter().all(|path| media::extension_is(path, &audio));
            let scanner = Scan {
                ffmpeg: &channel.ffmpeg,
                ffprobe: &channel.ffprobe,
                samples,
                frames,
                cuda_decoders: if hardware {
                    &channel.capabilities.cuvid[..]
                } else {
                    &[]
                },
            };
            let results = scanner.run(
                &paths,
                audio_only,
                !matches!(selection, Selection::Remux),
                |completed, path| {
                    send(Message::Notice(format!(
                        "Scanned {completed} of {} · {}",
                        paths.len(),
                        path.file_name().unwrap_or_default().to_string_lossy()
                    )));
                },
            );
            send(Message::Scanned(results, selection));
        });
    }

    fn start_update(&mut self, context: &egui::Context) {
        let Some(config) = &self.config else {
            return;
        };
        let executable = self.executable.clone();
        let repository = config
            .ini
            .get("App", "update_repository")
            .unwrap_or_default()
            .to_owned();
        let required = self.update.required.clone();
        if install::updater(&executable).is_none() {
            let release = required.map_or_else(|| "latest".to_owned(), |v| format!("tag/v{v}"));
            context.open_url(egui::OpenUrl::new_tab(format!(
                "https://github.com/{repository}/releases/{release}"
            )));
            return;
        }
        self.updating = true;
        self.notice = "Installing update".into();
        let send = sender(&self.tx, context);
        thread::spawn(move || {
            match install::install_update(&executable, &repository, required.as_ref()) {
                Ok(()) => send(Message::Restart),
                Err(error) => send(Message::Error(error.to_string())),
            }
        });
    }

    fn start_encode(&mut self, context: &egui::Context) -> Result<()> {
        let workspace = self.workspace.as_ref().unwrap();
        let config = self.config.as_ref().unwrap();
        let runtime = self.runtime.as_ref().unwrap();
        let selected = runtime.channel(setting(config, "useStableFfmpeg", true));
        let mut jobs = Vec::new();
        let mut outputs = BTreeSet::new();
        let count = if workspace.routing.is_some() {
            1
        } else {
            workspace.sources.len()
        };
        for index in 0..count {
            let job = workspace.make_job(index, config, runtime)?;
            let name = job.output.to_string_lossy();
            let target = if cfg!(windows) {
                name.to_lowercase()
            } else {
                name.into_owned()
            };
            if !job.replace && job.output.exists() {
                return Err(format!("Output already exists. {}", job.output.display()).into());
            }
            if !outputs.insert(target) {
                return Err(format!("Multiple jobs would write {}", job.output.display()).into());
            }
            jobs.push(job);
        }
        let queue = Queue {
            progress: vec![0.0; jobs.len()],
            status: vec!["Queued".into(); jobs.len()],
            throughput: vec![String::new(); jobs.len()],
            bitrate: vec![String::new(); jobs.len()],
            log: vec![VecDeque::new(); jobs.len()],
            page: JobPage::default(),
            started: vec![None; jobs.len()],
            ended: vec![None; jobs.len()],
            finished: 0,
            cancel: (0..jobs.len())
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect(),
            jobs: jobs.clone(),
        };
        let cancel = queue.cancel.clone();
        let ffmpeg = selected.ffmpeg.clone();
        let gain = runtime.gain.clone();
        let captions = runtime.captions.clone();
        let send = sender(&self.tx, context);
        let metadata_jobs = config
            .ini
            .number("Encode Concurrency", "metadata_edit_jobs")?;
        let minimum_fps = config
            .ini
            .get("Encode Concurrency", "minimum_fps_per_job")
            .unwrap_or("0")
            .parse()?;
        let logs = config.root.join("logs");
        let simultaneous = setting(config, "simultaneousEncoding", true);
        self.queue = Some(queue);
        thread::spawn(move || {
            crate::queue::Schedule {
                logs: &logs,
                jobs: &jobs,
                cancel: &cancel,
                ffmpeg: &ffmpeg,
                gain: gain.as_deref(),
                captions: captions.as_deref(),
                simultaneous,
                metadata_jobs,
                minimum_fps,
            }
            .run(|event| match event {
                crate::queue::Update::Progress(index, progress) => {
                    send(Message::Progress(index, progress))
                }
                crate::queue::Update::Finished(index, result) => {
                    send(Message::Finished(index, result))
                }
            });
        });
        Ok(())
    }
}

fn sender(
    tx: &mpsc::Sender<Message>,
    context: &egui::Context,
) -> impl Fn(Message) + Send + Sync + 'static {
    let tx = tx.clone();
    let context = context.clone();
    move |message| {
        let _ = tx.send(message);
        context.request_repaint();
    }
}

fn push(lines: &mut VecDeque<String>, message: String) {
    if lines.len() == 240 {
        lines.pop_front();
    }
    lines.push_back(message);
}

impl eframe::App for App {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.messages(context);
        #[cfg(windows)]
        self.taskbar.set(
            _frame,
            self.queue
                .as_ref()
                .filter(|queue| queue.finished < queue.jobs.len())
                .map(|queue| queue.progress.iter().sum::<f32>() / queue.jobs.len() as f32),
        );
        if self.close_after_cancel
            && self
                .queue
                .as_ref()
                .is_none_or(|queue| queue.finished == queue.jobs.len())
        {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if context.input(|input| input.viewport().close_requested())
            && let Some(queue) = &self.queue
            && queue.finished < queue.jobs.len()
        {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.close_after_cancel
                && rfd::MessageDialog::new()
                    .set_title("Cancel encoding and exit?")
                    .set_buttons(rfd::MessageButtons::YesNo)
                    .show()
                    == rfd::MessageDialogResult::Yes
            {
                self.close_after_cancel = true;
                for cancelled in &queue.cancel {
                    cancelled.store(true, Ordering::Relaxed);
                }
            }
        }
        let splash = self.runtime.is_none() || self.updating;
        if !splash {
            egui::TopBottomPanel::top("header")
                .frame(
                    egui::Frame::new()
                        .fill(layout::TOPBAR)
                        .inner_margin(egui::Margin::symmetric(26, 12)),
                )
                .show(context, |ui| {
                    ui.horizontal(|ui| {
                        landing::brand(ui);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.show_settings {
                                if ui.button("Close settings").clicked()
                                    || context.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    self.show_settings = false;
                                }
                            } else if ui
                                .add_enabled(
                                    self.config.is_some()
                                        && !self.busy
                                        && !self.updating
                                        && self.queue.is_none(),
                                    egui::Button::new("Settings"),
                                )
                                .clicked()
                            {
                                self.show_settings = true;
                            }
                            if let Some(workspace) = &self.workspace {
                                ui.label(
                                    RichText::new(format!(
                                        "Queue  {}",
                                        if workspace.routing.is_some() {
                                            1
                                        } else {
                                            workspace.sources.len()
                                        }
                                    ))
                                    .color(MUTED),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                        .color(MUTED),
                                );
                            }
                        });
                    });
                });
        }
        let scanning = self.busy && self.runtime.is_some();
        if self.runtime.is_some() && !self.busy && !self.updating && !self.notice.is_empty() {
            self.show_notice = true;
        }
        if splash {
            self.splash(context);
        } else if self.show_settings {
            self.settings(context);
        } else if self.workspace.is_some() {
            self.workspace(context);
        } else {
            self.welcome(context);
        }
        if let Some(queue) = &mut self.queue
            && queue_page(context, queue)
        {
            self.queue = None;
            self.workspace = None;
        }
        if scanning {
            egui::Modal::new(egui::Id::new("scan_progress"))
                .backdrop_color(Color32::from_black_alpha(175))
                .show(context, |ui| {
                    ui.set_width(390.0_f32.min(context.content_rect().width() - 48.0));
                    ui.vertical_centered(|ui| {
                        landing::orbit(ui, false);
                        ui.add_space(16.0);
                        ui.heading("Inspecting selected media");
                        ui.label(RichText::new(landing::loading_status(&self.notice)).color(MUTED));
                        if self.notice.starts_with("Scanned ") {
                            let count = self.notice.split('?').next().unwrap_or_default().trim();
                            ui.label(RichText::new(count).size(13.0).color(MUTED));
                        }
                    });
                });
        }
        if self.show_notice {
            let mut open = true;
            egui::Window::new("Details")
                .open(&mut open)
                .default_width(580.0)
                .show(context, |ui| {
                    ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                        ui.add(egui::Label::new(&self.notice).wrap());
                    });
                });
            if !open {
                self.show_notice = false;
                self.notice.clear();
            }
        }
    }
}

impl App {
    fn splash(&mut self, context: &egui::Context) {
        let failed = !self.busy && !self.updating && self.update.required.is_none();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(context, |ui| {
                landing::background(ui);
                let bounds = ui.max_rect();
                let width = (bounds.width() - 64.0).min(510.0);
                let height = if failed { 430.0 } else { 400.0 };
                let rect = egui::Rect::from_center_size(bounds.center(), egui::vec2(width, height));
                let mut content = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect)
                        .layout(egui::Layout::top_down(egui::Align::Center)),
                );
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .corner_radius(18)
                    .inner_margin(30)
                    .show(&mut content, |ui| {
                        ui.set_width(width - 60.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("EA Media Tools").size(22.0).strong());
                            ui.add_space(25.0);
                            landing::orbit(ui, failed);
                            ui.add_space(20.0);
                            if let Some(minimum) = &self.update.required {
                                ui.heading("Update required");
                                ui.label(format!("Version {minimum} is required."));
                                if ui
                                    .add_enabled(!self.updating, action("Update and restart"))
                                    .clicked()
                                {
                                    self.start_update(context);
                                }
                                if !self.updating && !self.notice.is_empty() {
                                    ui.add(egui::Label::new(&self.notice).wrap());
                                }
                                if ui.button("Exit").clicked() {
                                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            } else {
                                ui.label(
                                    RichText::new(if failed {
                                        "RUNTIME CHECK FAILED"
                                    } else {
                                        "PREPARING YOUR WORKSPACE"
                                    })
                                    .size(12.0)
                                    .color(ORANGE),
                                );
                                ui.label(
                                    RichText::new(if failed {
                                        "Startup needs attention"
                                    } else {
                                        "Getting things ready"
                                    })
                                    .size(28.0)
                                    .strong(),
                                );
                                ui.add_space(8.0);
                                if failed {
                                    ScrollArea::vertical().max_height(80.0).show(ui, |ui| {
                                        ui.add(egui::Label::new(&self.notice).wrap())
                                    });
                                    if ui.button("Retry startup").clicked() {
                                        self.initialize(context);
                                    }
                                } else {
                                    ui.label(
                                        RichText::new(landing::loading_status(&self.notice))
                                            .size(16.0)
                                            .color(MUTED),
                                    );
                                }
                            }
                            ui.add_space(24.0);
                            ui.label(
                                RichText::new(format!(
                                    "EA Media Tools {}",
                                    env!("CARGO_PKG_VERSION")
                                ))
                                .size(12.0)
                                .color(MUTED),
                            );
                        });
                    });
            });
    }

    fn welcome(&mut self, context: &egui::Context) {
        egui::TopBottomPanel::bottom("welcome_footer")
            .frame(egui::Frame::new().fill(layout::BACKGROUND).inner_margin(14))
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("EA Media Tools {}", env!("CARGO_PKG_VERSION")))
                            .size(12.0)
                            .color(MUTED),
                    );
                    if let Some(runtime) = &self.runtime {
                        let stable = self
                            .config
                            .as_ref()
                            .is_none_or(|config| setting(config, "useStableFfmpeg", true));
                        let channel = runtime.channel(stable);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let version = channel
                                .version
                                .strip_prefix("ffmpeg version ")
                                .unwrap_or(&channel.version)
                                .split_whitespace()
                                .next()
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!(
                                    "{} · FFmpeg {version}",
                                    if stable { "Stable" } else { "Pre-release" }
                                ))
                                .size(12.0)
                                .color(MUTED),
                            );
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(7.0, 14.0), egui::Sense::hover());
                            ui.painter().circle_filled(
                                dot.center(),
                                2.5,
                                Color32::from_rgb(71, 186, 117),
                            );
                        });
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(context, |ui| {
                if let Some(selection) = landing::welcome(ui) {
                    self.pick(selection, context);
                }
                if let Some(tag) = &self.update.available {
                    let label = format!("Install {tag}");
                    egui::Area::new(egui::Id::new("available_update"))
                        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -62.0))
                        .show(context, |ui| {
                            if ui.button(label).clicked() {
                                self.start_update(context);
                            }
                        });
                }
            });
    }

    fn settings(&mut self, context: &egui::Context) {
        let Some(config) = self.config.as_mut() else {
            return;
        };
        let mut changed = false;
        let can_switch = self.workspace.is_none();
        let runtime = self.runtime.as_ref();
        let margin = ((context.content_rect().width() - 780.0) / 2.0).clamp(24.0, 127.0) as i8;
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(layout::BACKGROUND)
                    .inner_margin(egui::Margin::symmetric(margin, 24)),
            )
            .show(context, |ui| {
                ScrollArea::vertical()
                    .id_salt("settings_page")
                    .show(ui, |ui| {
                        ui.label(RichText::new("Settings").size(28.0).strong());
                        card(ui, |ui| {
                            section_label(ui, "CONVERSION");
                            if !can_switch {
                                ui.label(
                                    RichText::new(
                                        "Start a new queue to change hardware or FFmpeg settings.",
                                    )
                                    .color(MUTED),
                                );
                            }
                            for (key, text, fallback) in [
                                (
                                    "hardwareAcceleration",
                                    "Use available hardware encoders and decode",
                                    true,
                                ),
                                (
                                    "smartFileNaming",
                                    "Use show and episode names for output",
                                    true,
                                ),
                                (
                                    "separateAudioDirectory",
                                    "Put audio conversions in a separate folder",
                                    true,
                                ),
                                ("simultaneousEncoding", "Allow simultaneous encoding", true),
                            ] {
                                let mut enabled = setting(config, key, fallback);
                                if ui
                                    .add_enabled_ui(
                                        key != "hardwareAcceleration" || can_switch,
                                        |ui| checkbox(ui, &mut enabled, text),
                                    )
                                    .inner
                                    .changed()
                                {
                                    config.settings[key] = serde_json::json!(enabled);
                                    changed = true;
                                }
                            }
                            if self
                                .runtime
                                .as_ref()
                                .is_some_and(|runtime| runtime.prerelease.is_some())
                            {
                                let mut stable = setting(config, "useStableFfmpeg", true);
                                if ui
                                    .add_enabled_ui(can_switch, |ui| {
                                        checkbox(ui, &mut stable, "Use stable Jellyfin FFmpeg")
                                    })
                                    .inner
                                    .changed()
                                {
                                    config.settings["useStableFfmpeg"] = serde_json::json!(stable);
                                    changed = true;
                                }
                            }
                        });
                        if let Some(runtime) = runtime {
                            card(ui, |ui| {
                                section_label(ui, "JELLYFIN FFMPEG");
                                let channel =
                                    runtime.channel(setting(config, "useStableFfmpeg", true));
                                ui.label(&channel.version);
                                let path = channel.ffmpeg.display().to_string();
                                ui.add(
                                    egui::Label::new(RichText::new(path).monospace().color(MUTED))
                                        .wrap(),
                                );
                            });
                        }
                        if ui.button("Open logs folder").clicked() {
                            reveal_output(config.root.join("logs"));
                        }
                        section_label(ui, "STARTUP LOG");
                        terminal_log(
                            ui,
                            "startup_log",
                            180.0,
                            self.startup.iter().map(String::as_str),
                        );
                    });
            });
        if changed && let Err(error) = config.save_settings() {
            self.notice = error.to_string();
        }
    }

    fn workspace(&mut self, context: &egui::Context) {
        let workspace = self.workspace.as_mut().unwrap();
        let config = self.config.as_mut().unwrap();
        let runtime = self.runtime.as_ref().unwrap();
        let mut reset = false;
        let mut start = false;
        let mut append = false;
        let mut removed = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(context, |ui| {
                let panes = layout::Panes::new(ui.available_rect_before_wrap());
                let source_action = layout::pane(
                    ui,
                    "sources",
                    panes.sidebar,
                    egui::vec2(12.0, 14.0),
                    layout::SIDEBAR,
                    |ui| layout::sources(ui, workspace, self.busy || self.queue.is_some()),
                );
                ui.painter().vline(
                    panes.sidebar.right(),
                    panes.sidebar.y_range(),
                    egui::Stroke::new(1.0_f32, BORDER),
                );
                if let Some(selected) = source_action.select {
                    workspace.selected = selected;
                }
                removed = source_action.remove;
                append = source_action.append;

                layout::pane(
                    ui,
                    "work",
                    panes.work,
                    egui::Vec2::ZERO,
                    layout::BACKGROUND,
                    |ui| {
                        ScrollArea::vertical()
                            .id_salt("work_scroll")
                            .auto_shrink([false, false])
                            .max_height(panes.work.height())
                            .show(ui, |ui| {
                                let compact = panes.work.width() < 680.0;
                                ui.spacing_mut().item_spacing.y = 0.0;
                                source_hero(ui, workspace, compact);
                                if let Err(error) = preset_bar(ui, workspace, config, runtime) {
                                    self.notice = error.to_string();
                                }
                                workspace_tabs(ui, workspace, compact);
                                egui::Frame::new()
                                    .inner_margin(egui::Margin::symmetric(
                                        24,
                                        if compact { 10 } else { 18 },
                                    ))
                                    .show(ui, |ui| {
                                        ui.spacing_mut().item_spacing.y = 12.0;
                                        if let Err(error) =
                                            workspace_tab(ui, workspace, config, runtime)
                                        {
                                            self.notice = error.to_string();
                                        }
                                    });
                            });
                    },
                );

                layout::pane(
                    ui,
                    "destination",
                    panes.footer,
                    egui::vec2(16.0, 11.0),
                    layout::TOPBAR,
                    |ui| {
                        section_label(
                            ui,
                            if workspace.metadata_only {
                                "SOURCE REPLACEMENT"
                            } else {
                                "DESTINATION"
                            },
                        );
                        let source_index = workspace.route().video;
                        let directory = workspace
                            .output
                            .clone()
                            .unwrap_or_else(|| workspace.default_output(source_index, config));
                        ui.horizontal(|ui| {
                            let available = ui.available_width();
                            let browse_width = if workspace.metadata_only { 0.0 } else { 78.0 };
                            let start_label = if workspace.metadata_only {
                                "Apply metadata".to_owned()
                            } else {
                                let count = if workspace.routing.is_some() {
                                    1
                                } else {
                                    workspace.sources.len()
                                };
                                format!(
                                    "Encode {count} {}",
                                    if count == 1 { "file" } else { "files" }
                                )
                            };
                            let path = if workspace.metadata_only {
                                workspace.sources[source_index].path.display().to_string()
                            } else {
                                directory.display().to_string()
                            };
                            ui.allocate_ui_with_layout(
                                egui::vec2((available - browse_width - 230.0).max(70.0), 36.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(egui::Label::new(&path).truncate())
                                        .on_hover_text(&path);
                                },
                            );
                            if self.queue.is_none()
                                && !workspace.metadata_only
                                && ui
                                    .add_sized([66.0, 35.0], egui::Button::new("Browse"))
                                    .clicked()
                            {
                                let initial = if directory.is_dir() {
                                    &directory
                                } else {
                                    workspace.sources[source_index]
                                        .path
                                        .parent()
                                        .unwrap_or(Path::new("."))
                                };
                                if let Some(folder) =
                                    rfd::FileDialog::new().set_directory(initial).pick_folder()
                                {
                                    workspace.output = Some(folder);
                                }
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    start = ui
                                        .add_enabled(
                                            !self.busy && self.queue.is_none(),
                                            action(start_label).min_size(egui::vec2(106.0, 38.0)),
                                        )
                                        .clicked();
                                    reset = ui
                                        .add_enabled(
                                            !self.busy && self.queue.is_none(),
                                            egui::Button::new("Start New")
                                                .min_size(egui::vec2(88.0, 38.0)),
                                        )
                                        .clicked();
                                },
                            );
                        });
                        if workspace.routing.is_none() && workspace.sources.len() > 1 {
                            checkbox(
                                ui,
                                &mut workspace.sync_tracks,
                                "Apply track changes to queue",
                            );
                        }
                    },
                );
                ui.painter().hline(
                    panes.footer.x_range(),
                    panes.footer.top(),
                    egui::Stroke::new(1.0_f32, BORDER),
                );
            });
        if let Some(index) = removed {
            workspace.sources.remove(index);
            workspace.options.remove(index);
            workspace.tracks.remove(index);
            workspace.previews.remove(index);
            workspace.selected = workspace
                .selected
                .min(workspace.sources.len().saturating_sub(1));
            reset |= workspace.sources.is_empty();
        }
        if reset {
            self.workspace = None;
            self.notice.clear();
        }
        if append {
            self.pick(Selection::Append, context);
        }
        if !reset
            && start
            && let Err(error) = self.start_encode(context)
        {
            crate::logs::app(format!("Cannot start conversion: {error}"));
            self.notice = error.to_string();
        }
    }
}

fn card<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> egui::InnerResponse<R> {
    let width = ui.available_width();
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(11)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_min_width((width - 30.0).max(0.0));
            content(ui)
        })
}

fn section_label(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).strong().color(MUTED));
}

fn processing(ui: &mut Ui, value: &mut bool, title: &str, passthrough: &str, enabled: bool) {
    let width = ui.available_width();
    egui::Frame::new()
        .fill(if *value && enabled {
            Color32::from_rgb(36, 26, 24)
        } else {
            SURFACE
        })
        .stroke(egui::Stroke::new(1.0_f32, BORDER))
        .corner_radius(9)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_min_width((width - 26.0).max(0.0));
            ui.spacing_mut().icon_width = 21.0;
            ui.spacing_mut().interact_size.y = 44.0;
            if *value && enabled {
                let widgets = &mut ui.visuals_mut().widgets;
                let accent = |style: &mut egui::style::WidgetVisuals| {
                    style.bg_fill = ORANGE;
                    style.bg_stroke.color = ORANGE;
                    style.fg_stroke.color = Color32::from_rgb(34, 24, 20);
                };
                accent(&mut widgets.inactive);
                accent(&mut widgets.hovered);
                accent(&mut widgets.active);
            }
            ui.add_enabled(
                enabled,
                egui::Checkbox::new(
                    value,
                    RichText::new(title)
                        .size(16.0)
                        .strong()
                        .color(Color32::from_rgb(228, 231, 235)),
                ),
            );
            if !*value || !enabled {
                ui.label(RichText::new(passthrough).color(MUTED));
            }
        });
}

fn source_hero(ui: &mut Ui, workspace: &Workspace, compact: bool) {
    let route = workspace.route();
    let source = &workspace.sources[route.video];
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(24, if compact { 12 } else { 19 }))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                let preview_size = if compact {
                    egui::vec2(116.0, 73.0)
                } else {
                    egui::vec2(154.0, 96.0)
                };
                let (rect, _) = ui.allocate_exact_size(preview_size, egui::Sense::hover());
                ui.painter().rect(
                    rect,
                    9,
                    SURFACE,
                    egui::Stroke::new(1.0_f32, BORDER),
                    egui::StrokeKind::Inside,
                );
                if let Some(preview) = &workspace.previews[route.video] {
                    let bounds = rect.shrink(1.0);
                    let size = preview.size_vec2();
                    let scale = (bounds.width() / size.x).min(bounds.height() / size.y);
                    let inset = egui::Rect::from_center_size(bounds.center(), size * scale);
                    ui.put(
                        inset,
                        egui::Image::new((preview.id(), inset.size())).corner_radius(7),
                    );
                }
                ui.painter().text(
                    rect.right_bottom() - egui::vec2(7.0, 6.0),
                    egui::Align2::RIGHT_BOTTOM,
                    layout::extension(source),
                    egui::FontId::monospace(11.0),
                    Color32::WHITE,
                );
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = if compact { 3.0 } else { 5.0 };
                    section_label(
                        ui,
                        if workspace.routing.is_some() {
                            if route.video == 0 {
                                "VIDEO SOURCE A"
                            } else {
                                "VIDEO SOURCE B"
                            }
                        } else if source.video().is_some() {
                            "CURRENT VIDEO SOURCE"
                        } else {
                            "CURRENT AUDIO SOURCE"
                        },
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(source.name())
                                .size(if compact { 19.0 } else { 23.0 })
                                .strong(),
                        )
                        .truncate(),
                    );
                    let path = source.path.display().to_string();
                    ui.add(egui::Label::new(RichText::new(&path).color(MUTED)).truncate())
                        .on_hover_text(path);
                    if !compact {
                        ui.add_space(5.0);
                    }
                    ui.horizontal(|ui| {
                        if let Some(video) = source.video() {
                            source_stat(
                                ui,
                                "VIDEO",
                                format!(
                                    "{} · {} × {}",
                                    video.codec.to_uppercase(),
                                    video.width,
                                    video.height
                                ),
                            );
                            if !compact {
                                source_stat(ui, "DYNAMIC RANGE", video.dynamic_range());
                            }
                        } else if let Some(format) = source
                            .format
                            .split(',')
                            .next()
                            .filter(|value| !value.is_empty())
                        {
                            source_stat(ui, "CONTAINER", format.to_uppercase());
                        }
                        source_stat(
                            ui,
                            "AUDIO",
                            layout::track_count(&workspace.sources[route.audio], Kind::Audio)
                                .to_string(),
                        );
                        if !compact {
                            source_stat(
                                ui,
                                "SUBTITLES",
                                layout::track_count(
                                    &workspace.sources[route.subtitle],
                                    Kind::Subtitle,
                                )
                                .to_string(),
                            );
                        }
                        source_stat(ui, "DURATION", layout::duration(source));
                    });
                });
            });
        });
    ui.separator();
}

fn source_stat(ui: &mut Ui, label: &str, value: impl Into<String>) {
    let value = value.into();
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.add(egui::Label::new(RichText::new(label).size(11.0).strong().color(MUTED)).extend());
        ui.add(egui::Label::new(value).extend());
    });
}

fn action(label: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(label.into())
            .strong()
            .color(Color32::from_rgb(28, 18, 15)),
    )
    .fill(ORANGE)
}

fn terminal_log<'a>(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    height: f32,
    lines: impl IntoIterator<Item = &'a str>,
) {
    let width = ui.available_width();
    egui::Frame::new()
        .fill(Color32::BLACK)
        .inner_margin(10)
        .corner_radius(5)
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(0.0));
            ScrollArea::vertical()
                .id_salt(id)
                .max_height(height)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for line in lines {
                        ui.add(
                            egui::Label::new(
                                RichText::new(line)
                                    .monospace()
                                    .size(13.0)
                                    .color(Color32::WHITE),
                            )
                            .wrap(),
                        );
                    }
                });
        });
}

fn queue_page(context: &egui::Context, queue: &mut Queue) -> bool {
    let complete = queue.finished == queue.jobs.len();
    let index = queue.page.index;
    let job = &queue.jobs[index];
    let elapsed = queue.started[index].map(|start| {
        queue.ended[index]
            .unwrap_or_else(Instant::now)
            .duration_since(start)
    });
    let fraction = queue.progress[index];
    let remaining = if queue.ended[index].is_some() {
        Some(0)
    } else if fraction > 0.0 {
        elapsed
            .map(|elapsed| (elapsed.as_secs_f64() * f64::from((1.0 - fraction) / fraction)) as u64)
    } else {
        None
    };
    if !complete {
        context.request_repaint_after(Duration::from_secs(1));
    }
    let width = (context.content_rect().width() - 56.0).min(750.0);
    let mut reset = false;
    egui::Modal::new(egui::Id::new("encode_progress"))
        .backdrop_color(Color32::from_rgba_unmultiplied(4, 6, 9, 209))
        .frame(
            egui::Frame::new()
                .fill(layout::TOPBAR)
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(54, 61, 72)))
                .inner_margin(22)
                .corner_radius(15),
        )
        .show(context, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 10.0;
            let summary = format!(
                "ENCODE {} OF {} · {}",
                index + 1,
                queue.jobs.len(),
                queue.status[index]
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .to_uppercase()
            );
            ui.label(RichText::new(summary).size(12.0).strong().color(ORANGE));
            ui.add(egui::Label::new(RichText::new(&job.name).size(22.0).strong()).truncate());
            ui.add(
                egui::ProgressBar::new(fraction)
                    .fill(ORANGE)
                    .show_percentage()
                    .desired_height(16.0),
            );
            let elapsed = layout::timestamp(elapsed.map_or(0, |elapsed| elapsed.as_secs()));
            let remaining = remaining.map_or_else(|| "—".into(), layout::timestamp);
            ui.columns(4, |columns| {
                for (column, (label, value)) in columns.iter_mut().zip([
                    ("CURRENT BITRATE", queue.bitrate[index].as_str()),
                    ("FPS", queue.throughput[index].as_str()),
                    ("RUN TIME", elapsed.as_str()),
                    ("ETA", remaining.as_str()),
                ]) {
                    card(column, |ui| {
                        source_stat(ui, label, if value.is_empty() { "—" } else { value })
                    });
                }
            });
            card(ui, |ui| {
                section_label(ui, "OUTPUT FILE");
                ui.add(
                    egui::Label::new(job.output.file_name().unwrap_or_default().to_string_lossy())
                        .truncate(),
                );
                section_label(ui, "DIRECTORY");
                let directory = output_directory(&job.output).display().to_string();
                ui.add(egui::Label::new(&directory).truncate())
                    .on_hover_text(directory);
                if ui.button("Show in folder").clicked() {
                    reveal_output(output_directory(&job.output).to_owned());
                }
            });
            if queue.status[index].starts_with("Failed.") {
                ui.add(
                    egui::Label::new(RichText::new(&queue.status[index]).color(Color32::LIGHT_RED))
                        .truncate(),
                )
                .on_hover_text(&queue.status[index]);
            }
            section_label(ui, "LIVE LOG");
            let log_height = (context.content_rect().height() - 490.0).clamp(65.0, 155.0);
            terminal_log(
                ui,
                ("live_output", index),
                log_height,
                queue.log[index].iter().map(String::as_str),
            );
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(index > 0, egui::Button::new("Previous"))
                    .clicked()
                {
                    let target = index - 1;
                    queue.page.select(
                        target,
                        queue.started[target].is_some() && queue.ended[target].is_none(),
                    );
                }
                ui.label(format!("{} / {}", index + 1, queue.jobs.len()));
                if ui
                    .add_enabled(index + 1 < queue.jobs.len(), egui::Button::new("Next"))
                    .clicked()
                {
                    let target = index + 1;
                    queue.page.select(
                        target,
                        queue.started[target].is_some() && queue.ended[target].is_none(),
                    );
                }
                if queue.progress[index] < 1.0 {
                    let cancelling = queue.cancel[index].load(Ordering::Relaxed);
                    if ui
                        .add_enabled(
                            !cancelling,
                            egui::Button::new(if cancelling {
                                "Cancelling…"
                            } else {
                                "Cancel encode"
                            }),
                        )
                        .clicked()
                    {
                        queue.cancel[index].store(true, Ordering::Relaxed);
                    }
                }
                if complete {
                    reset = ui.add(action("Start New")).clicked();
                    if ui.button("Done").clicked() {
                        context.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                } else if ui.button("Cancel all encodes").clicked() {
                    for cancel in &queue.cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            });
        });
    reset
}

fn output_directory(output: &Path) -> &Path {
    output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn reveal_output(directory: PathBuf) {
    thread::spawn(move || {
        let program = if cfg!(windows) {
            "explorer.exe"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let directory = std::path::absolute(&directory).unwrap_or(directory);
        let _ = std::process::Command::new(program).arg(directory).status();
    });
}

fn preset_bar(
    ui: &mut Ui,
    workspace: &mut Workspace,
    config: &mut Config,
    runtime: &Runtime,
) -> Result<()> {
    let route = workspace.route();
    let index = workspace.selected;
    let channel = runtime.channel(setting(config, "useStableFfmpeg", true));
    let encoders = if setting(config, "hardwareAcceleration", true) {
        &channel.capabilities.encoders[..]
    } else {
        &[]
    };
    let mut preset = workspace.options[index].preset.clone();
    let before = preset.clone();
    egui::Frame::new()
        .fill(layout::TOPBAR)
        .inner_margin(egui::Margin::symmetric(24, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                section_label(ui, "PRESET");
                egui::ComboBox::from_id_salt("preset")
                    .width(180.0)
                    .truncate()
                    .selected_text(&preset)
                    .show_ui(ui, |ui| {
                        for name in config
                            .presets
                            .0
                            .keys()
                            .chain(config.custom.0.keys())
                            .filter(|name| !name.starts_with("Version:"))
                        {
                            ui.selectable_value(&mut preset, name.clone(), name);
                        }
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!workspace.metadata_only, egui::Button::new("Add preset"))
                        .clicked()
                    {
                        workspace.save_preset = Some(String::new());
                    }
                    if let Some(description) = preset_ini(config, &preset)
                        .get(&preset, "description")
                        .filter(|text| *text != preset)
                    {
                        ui.add(
                            egui::Label::new(RichText::new(description).color(MUTED)).truncate(),
                        )
                        .on_hover_text(description);
                    }
                });
            });
        });
    let selecting_preset = preset != before;
    if selecting_preset {
        let mut preset_options = Options::preset(
            &config.ini,
            preset_ini(config, &preset),
            &preset,
            workspace.sources[route.video].video(),
            encoders,
        )?;
        if workspace.sources[route.video].video().is_none() && workspace.routing.is_none() {
            preset_options.format = audio_format(&preset_options).to_owned();
        }
        workspace.options[index] = preset_options;
        if workspace.routing.is_some() {
            workspace.tracks = workspace
                .sources
                .iter()
                .map(|source| TrackSettings::new(source, &workspace.options[index]))
                .collect();
        } else {
            workspace.tracks[index] =
                TrackSettings::new(&workspace.sources[index], &workspace.options[index]);
            for (target, source) in workspace
                .sources
                .iter()
                .enumerate()
                .filter(|(target, _)| *target != index)
            {
                let mut options = Options::preset(
                    &config.ini,
                    preset_ini(config, &preset),
                    &preset,
                    source.video(),
                    encoders,
                )?;
                if source.video().is_none() {
                    options.format = audio_format(&options).to_owned();
                }
                workspace.tracks[target] = TrackSettings::new(source, &options);
                workspace.options[target] = options;
            }
        }
        config.settings["lastPreset"] = serde_json::json!(preset);
        config.save_settings()?;
    }
    if let Some(name) = &mut workspace.save_preset {
        let (mut save, mut cancel) = (false, false);
        ui.horizontal(|ui| {
            ui.text_edit_singleline(name).on_hover_text("Preset name");
            save = ui.button("Save preset").clicked();
            cancel = ui.button("Cancel").clicked();
        });
        if save {
            let name = name.trim();
            if name.is_empty()
                || name.contains(['[', ']', '\n', '\r'])
                || config.presets.0.contains_key(name)
                || name.starts_with("Version:")
            {
                return Err("Enter a unique preset name without brackets or line breaks".into());
            }
            let section = workspace.options[index].saved(&config.ini)?;
            let builtin_collision = config
                .custom
                .0
                .keys()
                .any(|candidate| candidate.eq_ignore_ascii_case(name) && candidate != name);
            if builtin_collision {
                return Err("A preset with this name already exists".into());
            }
            let mut block = format!("[{name}]\n");
            for (key, value) in &section {
                if value.contains(['\r', '\n']) {
                    return Err("Preset fields must fit on one line".into());
                }
                block.push_str(&format!("{key}={value}\n"));
            }
            block.push('\n');
            let path = config.root.join("custom_preset.ini");
            let current = fs::read_to_string(&path).unwrap_or_default();
            config::write_atomic(
                &path,
                &config::replace_section(&current, name, Some(&block)),
            )?;
            config.custom.0.insert(name.to_owned(), section);
            workspace.options[index].preset = name.to_owned();
            config.settings["lastPreset"] = serde_json::json!(name);
            config.save_settings()?;
            workspace.save_preset = None;
        } else if cancel {
            workspace.save_preset = None;
        }
    }

    Ok(())
}

fn workspace_tabs(ui: &mut Ui, workspace: &mut Workspace, compact: bool) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(24, 0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                let route = workspace.route();
                for (tab, label) in TABS {
                    let tracks = match tab {
                        1 => Some(layout::track_count(
                            &workspace.sources[route.audio],
                            Kind::Audio,
                        )),
                        2 => Some(layout::track_count(
                            &workspace.sources[route.subtitle],
                            Kind::Subtitle,
                        )),
                        _ => None,
                    };
                    let title = tracks
                        .map_or_else(|| label.to_owned(), |count| format!("{label}  {count}"));
                    let active = workspace.tab == tab;
                    let button = egui::Button::new(RichText::new(title).size(15.0).strong().color(
                        if active {
                            ui.visuals().strong_text_color()
                        } else {
                            MUTED
                        },
                    ))
                    .frame(false)
                    .min_size(egui::vec2(62.0, if compact { 38.0 } else { 48.0 }));
                    let response = ui.add(button);
                    if active {
                        ui.painter().hline(
                            response.rect.x_range(),
                            response.rect.bottom() - 1.0,
                            egui::Stroke::new(2.0_f32, ORANGE),
                        );
                    }
                    if response.clicked() {
                        workspace.tab = tab;
                    }
                }
            });
        });
    ui.separator();
}

fn workspace_tab(
    ui: &mut Ui,
    workspace: &mut Workspace,
    config: &mut Config,
    runtime: &Runtime,
) -> Result<()> {
    let kind = match workspace.tab {
        0 => Some(Kind::Video),
        1 => Some(Kind::Audio),
        2 => Some(Kind::Subtitle),
        _ => None,
    };
    let channel = runtime.channel(setting(config, "useStableFfmpeg", true));
    let hardware = setting(config, "hardwareAcceleration", true);
    let encoders = if hardware {
        &channel.capabilities.encoders[..]
    } else {
        &[]
    };
    let index = workspace.selected;
    let original_options = workspace.options[index].clone();
    let was_keep =
        original_options.keep_surround && original_options.encode_audio && !workspace.metadata_only;
    let mut route = workspace.route();
    if let (Some(kind), Some(current)) = (kind, workspace.routing) {
        let mut selected = current.index(kind);
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (source_index, source) in workspace.sources.iter().enumerate() {
                    let tracks = source.tracks(kind).count();
                    let label = format!(
                        "Source {} · {} track{}",
                        if source_index == 0 { "A" } else { "B" },
                        tracks,
                        if tracks == 1 { "" } else { "s" }
                    );
                    let mut checked = selected == source_index;
                    if ui
                        .checkbox(&mut checked, label)
                        .on_hover_text(source.name())
                        .changed()
                        && checked
                    {
                        selected = source_index;
                    }
                }
            });
        });
        if selected != current.index(kind) {
            route.select(kind, selected);
            workspace.routing = Some(route);
            if kind == Kind::Video {
                let options = &mut workspace.options[index];
                let video = workspace.sources[selected].video();
                options.update_profile(&config.ini, preset_ini(config, &options.preset), video)?;
            }
        }
    }
    if workspace.tab == SUMMARY {
        layout::summary(ui, workspace);
    }
    if workspace.routing.is_none() && workspace.tab == SUMMARY {
        card(ui, |ui| {
            let was_metadata = workspace.metadata_only;
            checkbox(ui, &mut workspace.metadata_only, "Edit metadata only");
            if !was_metadata && workspace.metadata_only {
                for (source, tracks) in workspace.sources.iter().zip(&mut workspace.tracks) {
                    for stream in &source.streams {
                        if stream.external.is_none()
                            && let Some(track) = tracks.0.get_mut(&stream.index)
                        {
                            track.enabled = true;
                        }
                    }
                }
                for options in &mut workspace.options {
                    options.include_audio = true;
                    options.include_subtitle = true;
                    options.strip_metadata = config
                        .ini
                        .flag("Metadata Edit Defaults", "strip_metadata")
                        .unwrap_or_default();
                }
            }
        });
    }
    let options = &mut workspace.options[index];
    let metadata = workspace.metadata_only;
    let mut changes = Vec::new();
    match workspace.tab {
        0 => {
            if let Some(video) = workspace.sources[route.video].video() {
                let selected = &workspace.sources[route.video];
                processing(
                    ui,
                    &mut options.encode_video,
                    "Encode video streams",
                    "Copy video from the selected source",
                    !metadata,
                );
                if !metadata {
                    let presets = preset_ini(config, &options.preset);
                    video_settings(ui, options, &config.ini, presets, video, encoders)?;
                }
                for (n, video) in selected
                    .tracks(Kind::Video)
                    .take(if metadata { usize::MAX } else { 1 })
                    .enumerate()
                {
                    let Some(track) = workspace.tracks[route.video].0.get_mut(&video.index) else {
                        continue;
                    };
                    let previous = track.clone();
                    card(ui, |ui| {
                        section_label(ui, &format!("VIDEO METADATA ? {}", n + 1));
                        ui.push_id(video.index, |ui| edit_metadata(ui, track, Kind::Video));
                    });
                    if *track != previous {
                        changes.push((route.video, video.index, previous, track.clone()));
                    }
                }
                if let Some(crop) = selected.crop {
                    ui.label(RichText::new(format!("Detected crop {crop}")).color(MUTED))
                        .on_hover_text("Auto Crop applies this crop when encoding video.");
                }
            } else if workspace
                .sources
                .iter()
                .all(|source| source.video().is_none())
            {
                ui.label("No video tracks");
            } else {
                ui.label("The selected source has no video");
            }
        }
        1 => {
            let source = &workspace.sources[route.audio];
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_enabled_ui(!metadata && options.include_audio, |ui| {
                        checkbox(ui, &mut options.encode_audio, "Encode audio streams")
                    });
                });
            });
            if workspace.sources[route.video].video().is_none() {
                choose(
                    ui,
                    "audio_format",
                    "Container",
                    &mut options.format,
                    &["m4a", "opus", "mka", "source"],
                );
            }
            let mut number = 0;
            let any_video = workspace.sources[route.video].video().is_some();
            for stream in source.tracks(Kind::Audio) {
                let Some(track) = workspace.tracks[route.audio].0.get_mut(&stream.index) else {
                    continue;
                };
                let before = track.clone();
                let keep = options.keep_surround
                    && stream.channels > 2
                    && options.encode_audio
                    && !metadata;
                let multichannel = stream.channels > 2 && (keep || !any_video && !options.downmix);
                let title = track_labels::audio_description(stream);
                if track.enabled && options.include_audio {
                    number += 1;
                }
                audio_track(
                    ui,
                    (&config.ini, options),
                    (stream.index, false),
                    &title,
                    track,
                    multichannel,
                    metadata || !options.encode_audio,
                    number,
                );
                if keep && let Some(stereo) = &mut track.stereo {
                    if stereo.enabled && options.include_audio {
                        number += 1;
                    }
                    audio_track(
                        ui,
                        (&config.ini, options),
                        (stream.index, true),
                        "Stereo downmix",
                        stereo,
                        false,
                        false,
                        number,
                    );
                }
                if *track != before {
                    changes.push((route.audio, stream.index, before, track.clone()));
                }
            }
            if source.tracks(Kind::Audio).next().is_none() {
                ui.label("No audio tracks");
            }
        }
        2 => {
            ui.horizontal(|ui| -> Result<()> {
                ui.add_enabled_ui(!metadata && options.include_subtitle, |ui| {
                    checkbox(ui, &mut options.encode_subtitle, "Process subtitles")
                });
                if ui
                    .add_enabled(
                        options.include_subtitle,
                        egui::Button::new("Import subtitles"),
                    )
                    .clicked()
                    && let Some(paths) = rfd::FileDialog::new()
                        .add_filter("Subtitles", &["srt", "vtt"])
                        .pick_files()
                {
                    let source = &mut workspace.sources[route.subtitle];
                    for path in paths {
                        let index = import_subtitle(source, path)?;
                        let defaults = TrackSettings::new(source, options);
                        if let Some(track) = defaults.0.get(&index) {
                            workspace.tracks[route.subtitle]
                                .0
                                .entry(index)
                                .or_insert_with(|| {
                                    let mut track = track.clone();
                                    track.enabled = true;
                                    track
                                });
                        }
                    }
                }
                Ok(())
            })
            .inner?;
            let source = &workspace.sources[route.subtitle];
            if source.tracks(Kind::Subtitle).next().is_none() {
                ui.label("No subtitle tracks");
            }
            for stream in source.tracks(Kind::Subtitle) {
                let Some(track) = workspace.tracks[route.subtitle].0.get_mut(&stream.index) else {
                    continue;
                };
                let before = track.clone();
                ui.push_id(stream.index, |ui| {
                    card(ui, |ui| {
                        section_label(ui, "SOURCE SUBTITLE TRACK");
                        ui.horizontal_wrapped(|ui| {
                            checkbox(ui, &mut track.enabled, "Include track");
                            ui.strong(track_labels::subtitle_description(stream));
                            if let Some(path) = &stream.external {
                                ui.label(
                                    RichText::new(
                                        path.file_name().unwrap_or_default().to_string_lossy(),
                                    )
                                    .color(MUTED),
                                );
                            }
                        });
                        ui.label(
                            RichText::new(if stream.text_subtitle() {
                                "Text subtitles"
                            } else {
                                "Image subtitles"
                            })
                            .color(MUTED),
                        );
                        ui.separator();
                        section_label(ui, "OUTPUT LANGUAGE AND DISPOSITIONS");
                        ui.vertical(|ui| edit_metadata(ui, track, Kind::Subtitle));
                        if !metadata
                            && options.encode_subtitle
                            && stream.text_subtitle()
                            && options.format == "mkv"
                        {
                            choose(
                                ui,
                                "subtitle_codec",
                                "Codec",
                                &mut track.codec,
                                &["copy", "subrip", "webvtt", "ass"],
                            );
                        }
                    });
                });
                if *track != before {
                    changes.push((route.subtitle, stream.index, before, track.clone()));
                }
            }
        }
        3 => {
            let source = &workspace.sources[route.video];
            let surround = workspace.sources[route.audio]
                .tracks(Kind::Audio)
                .any(|stream| {
                    stream.channels > 2
                        && workspace.tracks[route.audio]
                            .0
                            .get(&stream.index)
                            .is_some_and(|track| {
                                track.enabled
                                    || options.keep_surround
                                        && track
                                            .stereo
                                            .as_ref()
                                            .is_some_and(|downmix| downmix.enabled)
                            })
                });
            card(ui, |ui| {
                ui.heading("Output behavior");
                checkbox(ui, &mut options.include_audio, "Include audio");
                checkbox(ui, &mut options.include_subtitle, "Include subtitles");
                checkbox(ui, &mut options.strip_metadata, "Strip metadata");
            });
            if !metadata && source.video().is_some() {
                card(ui, |ui| {
                    ui.heading("Video filters");
                    checkbox(ui, &mut options.crop, "Auto Crop");
                    ui.add_enabled_ui(source.video().is_some_and(Stream::hdr), |ui| {
                        checkbox(ui, &mut options.tone_map, "Tone map HDR to SDR")
                    });
                    ui.add_enabled_ui(options.include_subtitle && options.encode_subtitle, |ui| {
                        checkbox(
                            ui,
                            &mut options.captions,
                            "Extract selected closed captions",
                        )
                    });
                });
            }
            if !metadata {
                card(ui, |ui| {
                    ui.heading("Audio filters");
                    ui.add_enabled_ui(
                        surround && options.include_audio && options.encode_audio,
                        |ui| {
                            checkbox(ui, &mut options.downmix, "Downmix surround to stereo");
                            checkbox(
                                ui,
                                &mut options.keep_surround,
                                "Keep surround audio and add a stereo downmix",
                            );
                            checkbox(ui, &mut options.compress, "Compress downmix dynamic range");
                        },
                    );
                    if source.video().is_none() {
                        ui.add_enabled_ui(
                            options.encode_audio
                                && options.include_audio
                                && options.format != "source",
                            |ui| {
                                checkbox(
                                    ui,
                                    &mut options.resample,
                                    "Resample lossless audio to 48 kHz",
                                );
                            },
                        );
                        checkbox(ui, &mut options.normalize, "Apply ReplayGain");
                    }
                });
            }
        }
        _ => {
            card(ui, |ui| {
                section_label(ui, "OUTPUT");
                let options = &workspace.options[index];
                ui.heading(if workspace.metadata_only {
                    "Metadata update"
                } else {
                    "Conversion summary"
                });
                if !workspace.metadata_only {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("{} container", options.format.to_uppercase()));
                        if workspace.sources[route.video].video().is_some() {
                            ui.label(if options.encode_video {
                                format!("{} video", options.codec)
                            } else {
                                "Copy video".into()
                            });
                        }
                        if !options.include_audio {
                            ui.label("Audio excluded");
                        }
                        if !options.include_subtitle {
                            ui.label("Subtitles excluded");
                        }
                    });
                }
                if workspace.routing.is_some() {
                    let source = |index| if index == 0 { "A" } else { "B" };
                    ui.label(format!(
                        "Video from {} · Audio from {} · Subtitles from {}",
                        source(route.video),
                        source(route.audio),
                        source(route.subtitle)
                    ));
                }
            });
            ui.vertical(|ui| match workspace.make_job(index, config, runtime) {
                Ok(job) => {
                    let mut command =
                        encode::display_command(&channel.ffmpeg, &job.args, &job.output);
                    ui.add(
                        egui::TextEdit::multiline(&mut command)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false)
                            .desired_width(f32::INFINITY),
                    );
                }
                Err(error) => {
                    ui.label(error.to_string());
                }
            });
        }
    }
    let keep = workspace.options[index].keep_surround
        && workspace.options[index].encode_audio
        && !metadata;
    if was_keep != keep {
        for (tracks, source) in workspace.tracks.iter_mut().zip(&workspace.sources) {
            tracks.surround(source, keep);
        }
    }
    for (source, index, before, after) in changes {
        workspace.tracks[source].exclusive(&workspace.sources[source], index, &before, &after);
        if workspace.routing.is_none() && workspace.sync_tracks {
            sync_track(workspace, source, index, &before, &after);
        }
    }
    if workspace.routing.is_none()
        && !workspace.metadata_only
        && workspace.options[index] != original_options
    {
        let active = workspace.options[index].clone();
        let presets = preset_ini(config, &active.preset);
        for (target, source) in workspace
            .sources
            .iter()
            .enumerate()
            .filter(|(target, _)| *target != index)
        {
            let mut options = active.clone();
            if active.scale != "disabled" {
                options.update_profile(&config.ini, presets, source.video())?;
                if active.resolution != original_options.resolution
                    && active.scale == original_options.scale
                {
                    options.resolution.clone_from(&active.resolution);
                }
            }
            workspace.options[target] = options;
        }
    }
    Ok(())
}

fn checkbox(ui: &mut Ui, value: &mut bool, label: &str) -> egui::Response {
    ui.scope(|ui| {
        let color = ui.visuals().text_color();
        if *value {
            {
                let style = &mut ui.style_mut().visuals.widgets.inactive;
                style.bg_fill = ORANGE;
                style.bg_stroke.color = ORANGE;
                style.fg_stroke.color = Color32::from_rgb(33, 22, 17);
                style.corner_radius = egui::CornerRadius::same(4);
            }
            ui.visuals_mut().widgets.hovered.bg_fill = ORANGE;
            ui.visuals_mut().widgets.active.bg_fill = ORANGE;
        }
        ui.add(egui::Checkbox::new(
            value,
            RichText::new(label).color(color),
        ))
    })
    .inner
}

fn edit_metadata(ui: &mut Ui, track: &mut Track, kind: Kind) {
    ui.horizontal_wrapped(|ui| {
        ui.label("Language");
        let name = track_labels::language_name(&track.language);
        egui::ComboBox::from_id_salt("metadata_language")
            .width(230.0)
            .selected_text(format!("{name} ({})", track.language))
            .show_ui(ui, |ui| {
                for &(code, name) in track_labels::LANGUAGES {
                    ui.selectable_value(
                        &mut track.language,
                        code.to_owned(),
                        format!("{name} ({code})"),
                    );
                }
            });
        checkbox(ui, &mut track.default, "Default");
        checkbox(ui, &mut track.forced, "Forced");
        if kind != Kind::Video {
            checkbox(ui, &mut track.hearing_impaired, "Hearing impaired");
        }
    });
}

fn choose(ui: &mut Ui, id: &str, text: &str, value: &mut String, choices: &[&str]) -> bool {
    ui.horizontal(|ui| {
        ui.label(text);
        choice(ui, id, value, choices, ui.available_width().min(220.0))
    })
    .inner
}

fn choice(ui: &mut Ui, id: &str, value: &mut String, choices: &[&str], width: f32) -> bool {
    let before = value.clone();
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .truncate()
        .height(300.0)
        .selected_text(value.as_str())
        .show_ui(ui, |ui| {
            for &choice in choices {
                ui.selectable_value(value, choice.to_owned(), choice);
            }
        });
    *value != before
}

fn property_slider(
    ui: &mut Ui,
    label: &str,
    value: &mut u32,
    range: std::ops::RangeInclusive<u32>,
) -> egui::Response {
    ui.vertical(|ui| {
        ui.label(RichText::new(label).strong());
        let response = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = (ui.available_width() - 90.0).max(160.0);
                ui.spacing_mut().interact_size.y = 44.0;
                ui.visuals_mut().selection.bg_fill = ORANGE;
                ui.add(
                    egui::Slider::new(value, range)
                        .trailing_fill(true)
                        .handle_shape(egui::style::HandleShape::Circle),
                )
            })
            .inner;
        let (left, right) = match label {
            "Constant quality" => ("Higher quality", "Lower quality"),
            "Encoder speed preset" => ("Faster encoding", "Better compression"),
            "Rate-control lookahead" => ("Off", "More analysis"),
            "Spatial AQ" => ("Off", "Stronger detail allocation"),
            "Multipass" => ("Single pass", "Full-resolution analysis"),
            _ => ("Lower", "Higher"),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(left).size(12.0).color(MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(right).size(12.0).color(MUTED));
            });
        });
        response
    })
    .inner
}

fn video_settings(
    ui: &mut Ui,
    options: &mut Options,
    ini: &Ini,
    presets: &Ini,
    video: &Stream,
    encoders: &[String],
) -> Result<()> {
    card(ui, |ui| {
        section_label(ui, "OUTPUT SETTINGS");
        ui.heading("Container & frame rate");
        let changed = ui.columns(2, |columns| {
            let ui = &mut columns[0];
            ui.label(RichText::new("Format").color(MUTED));
            choice(
                ui,
                "video_format",
                &mut options.format,
                &["mp4", "mkv", "webm"],
                ui.available_width(),
            );
            let ui = &mut columns[1];
            ui.label(RichText::new("Scale").color(MUTED));
            ui.add_enabled_ui(options.encode_video && !options.scale_locked, |ui| {
                choice(
                    ui,
                    "scale",
                    &mut options.scale,
                    &["auto", "1080p", "720p", "360p", "disabled"],
                    ui.available_width(),
                )
            })
            .inner
        });
        if changed {
            options.update_profile(ini, presets, Some(video))?;
        }
        ui.add_space(5.0);
        ui.add_enabled_ui(options.encode_video, |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("Frame rate").color(MUTED));
                choice(
                    ui,
                    "rate",
                    &mut options.frame_rate,
                    &[
                        "passthrough",
                        "23.976",
                        "24",
                        "25",
                        "29.97",
                        "30",
                        "50",
                        "59.94",
                        "60",
                    ],
                    ui.available_width(),
                );
            });
        });
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .inner?;
    if !options.encode_video {
        return Ok(());
    }
    card(ui, |ui| {
        section_label(ui, "ENCODING");
        ui.heading("Video encoder");
        let mut codec = options.codec.clone();
        if choose(ui, "codec", "Codec", &mut codec, &["H.264", "HEVC", "AV1"]) {
            let encoder = encoders
                .iter()
                .find(|encoder| ini.get(&format!("Encoder: {encoder}"), "codec") == Some(&codec))
                .map_or_else(|| encode::software_encoder(&codec), String::as_str);
            options.set_encoder(&codec, encoder, presets, ini)?;
        }
        let mut encoder = options.encoder.clone();
        ui.horizontal(|ui| {
            ui.label("Encoder");
            egui::ComboBox::from_id_salt("encoder")
                .width(ui.available_width().min(350.0))
                .truncate()
                .selected_text(
                    ini.get(&format!("Encoder: {encoder}"), "label")
                        .unwrap_or(&encoder),
                )
                .show_ui(ui, |ui| {
                    for id in encoders
                        .iter()
                        .map(String::as_str)
                        .filter(|id| {
                            ini.get(&format!("Encoder: {id}"), "codec") == Some(&options.codec)
                        })
                        .chain([encode::software_encoder(&options.codec)])
                    {
                        ui.selectable_value(
                            &mut encoder,
                            id.to_owned(),
                            ini.get(&format!("Encoder: {id}"), "label").unwrap_or(id),
                        );
                    }
                });
        });
        if encoder != options.encoder {
            options.set_encoder(&codec, &encoder, presets, ini)?;
        }
        if options.codec == "H.264" {
            checkbox(ui, &mut options.high, "High");
        } else {
            let supported = ini
                .flag(&format!("Encoder: {}", options.encoder), "main10")
                .unwrap_or(true);
            let label = if options.codec == "HEVC" {
                "Main 10"
            } else {
                "10 bit"
            };
            if ui
                .add_enabled_ui(supported, |ui| checkbox(ui, &mut options.main10, label))
                .inner
                .changed()
            {
                options.refresh_rates(ini)?;
            }
        }
        property_slider(ui, "Constant quality", &mut options.quality, 0..=63);
        property_slider(ui, "Encoder speed preset", &mut options.speed, 1..=7);
        ui.separator();
        ui.heading("Bitrate control");
        ui.vertical(|ui| {
            checkbox(ui, &mut options.bitrate_control, "Limit bitrate");
            let (mut bitrate, mut max_rate) = (false, false);
            ui.horizontal_wrapped(|ui| {
                ui.label("Bitrate (kbit/s)");
                bitrate = ui.add(egui::DragValue::new(&mut options.bitrate)).changed();
                ui.label("Max rate (kbit/s)");
                max_rate = ui
                    .add(egui::DragValue::new(&mut options.max_rate))
                    .changed();
                ui.label(format!("Buffer {} kbit", options.buffer()));
            });
            options.manage_manual_rates(bitrate, max_rate);
        });
        ui.separator();
        ui.heading("Advanced encoder settings");
        ui.vertical(|ui| {
            for (key, label) in [
                ("b_frames", "B-frames"),
                ("adaptive_b_frames", "Adaptive B-frames"),
                ("scene_cut_detection", "Scene-cut detection"),
                ("non_reference_p", "Non-reference P-frames"),
                ("temporal_aq", "Temporal AQ"),
            ] {
                let mut flag = options
                    .advanced
                    .get(key)
                    .and_then(|value| config::boolean(value))
                    .unwrap_or(false);
                if checkbox(ui, &mut flag, label).changed() {
                    options
                        .advanced
                        .insert(key.to_owned(), u8::from(flag).to_string());
                }
            }
            for (key, label, maximum) in [
                ("rc_lookahead", "Rate-control lookahead", 63),
                ("spatial_aq", "Spatial AQ", 15),
            ] {
                let mut value = options
                    .advanced
                    .get(key)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                if property_slider(ui, label, &mut value, 0..=maximum).changed() {
                    options.advanced.insert(key.to_owned(), value.to_string());
                }
            }
            let passes = ["None", "Quarter resolution", "Full resolution"];
            let mut multipass = options
                .advanced
                .get("multipass")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or_default()
                .min(passes.len() - 1);
            let previous = multipass;
            ui.horizontal(|ui| {
                ui.label("Multipass");
                egui::ComboBox::from_id_salt("multipass")
                    .width(ui.available_width().min(220.0))
                    .selected_text(passes[multipass])
                    .show_ui(ui, |ui| {
                        for (index, label) in passes.into_iter().enumerate() {
                            ui.selectable_value(&mut multipass, index, label);
                        }
                    });
            });
            if multipass != previous {
                options
                    .advanced
                    .insert("multipass".into(), multipass.to_string());
            }
            let mut mode = options
                .advanced
                .get("b_ref_mode")
                .cloned()
                .unwrap_or_else(|| "disabled".into());
            if choose(
                ui,
                "b_ref_mode",
                "B-frame references",
                &mut mode,
                &["disabled", "each", "middle"],
            ) {
                options.advanced.insert("b_ref_mode".into(), mode);
            }
        });
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .inner?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn audio_track(
    ui: &mut Ui,
    config: (&Ini, &Options),
    id: (usize, bool),
    title: &str,
    track: &mut Track,
    multichannel: bool,
    copy: bool,
    number: usize,
) {
    let (ini, options) = config;
    ui.push_id(id, |ui| {
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(if id.1 {
                    "Generated stereo track"
                } else {
                    "Source audio track"
                });
                checkbox(ui, &mut track.enabled, "Include track");
                if track.enabled && options.include_audio && number > 0 {
                    ui.label(RichText::new(format!("Output track {number}")).color(ORANGE));
                }
            });
            ui.label(RichText::new(title).color(MUTED));
            ui.separator();
            section_label(ui, "OUTPUT SETTINGS");
            if !copy {
                if multichannel && track.codec == "libopus" {
                    track.codec = "libfdk_aac".to_owned();
                }
                if matches!(track.codec.as_str(), "aac" | "libfdk_aac") {
                    track.codec = "libfdk_aac".to_owned();
                }
                ui.horizontal(|ui| {
                    ui.label("Codec");
                    let label = match track.codec.as_str() {
                        "libopus" => "OPUS",
                        "copy" => "Passthrough",
                        _ => "AAC",
                    };
                    egui::ComboBox::from_id_salt("audio_codec")
                        .width(220.0)
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut track.codec, "libfdk_aac".into(), "AAC");
                            if !multichannel {
                                ui.selectable_value(&mut track.codec, "libopus".into(), "OPUS");
                            }
                            if !id.1 {
                                ui.selectable_value(&mut track.codec, "copy".into(), "Passthrough");
                            }
                        });
                });
                if track.codec != "copy" {
                    let key = if multichannel {
                        "aac_multichannel_base"
                    } else if track.codec == "libopus" {
                        "opus"
                    } else {
                        "aac"
                    };
                    let rates: Vec<_> = ini
                        .get("Audio Bitrates", key)
                        .unwrap_or_default()
                        .split(',')
                        .map(str::trim)
                        .collect();
                    choose(
                        ui,
                        "bitrate",
                        if multichannel {
                            "Stereo-equivalent bitrate"
                        } else {
                            "Bitrate"
                        },
                        &mut track.bitrate,
                        &rates,
                    );
                }
            }
            ui.separator();
            section_label(ui, "OUTPUT LANGUAGE AND DISPOSITIONS");
            ui.vertical(|ui| edit_metadata(ui, track, Kind::Audio));
        });
    });
}

fn sync_track(
    workspace: &mut Workspace,
    origin: usize,
    index: usize,
    before: &Track,
    after: &Track,
) {
    let Some(stream) = workspace.sources[origin]
        .streams
        .iter()
        .find(|stream| stream.index == index)
    else {
        return;
    };
    let matches = |candidate: &Stream| {
        candidate.kind == stream.kind
            && match stream.kind {
                Kind::Subtitle => {
                    candidate.language() == stream.language()
                        && candidate.text_subtitle() == stream.text_subtitle()
                        && candidate.hearing_impaired() == stream.hearing_impaired()
                }
                Kind::Audio => {
                    candidate.language() == stream.language()
                        && candidate.channels == stream.channels
                        && ["default", "forced", "hearing_impaired"]
                            .into_iter()
                            .all(|flag| candidate.flag(flag) == stream.flag(flag))
                }
                Kind::Video => !candidate.flag("attached_pic"),
                _ => false,
            }
    };
    let matching = workspace.sources[origin]
        .streams
        .iter()
        .filter(|stream| matches(stream));
    let Some(position) = matching
        .into_iter()
        .position(|stream| stream.index == index)
    else {
        return;
    };
    for (target, source) in workspace.sources.iter().enumerate() {
        if target == origin {
            continue;
        }
        let Some(other) = source
            .streams
            .iter()
            .filter(|candidate| matches(candidate))
            .nth(position)
        else {
            continue;
        };
        if let Some(track) = workspace.tracks[target].0.get_mut(&other.index) {
            propagate(track, before, after);
            if let (Some(track), Some(before), Some(after)) =
                (&mut track.stereo, &before.stereo, &after.stereo)
            {
                propagate(track, before, after);
            }
            workspace.tracks[target].exclusive(source, other.index, before, after);
        }
    }
}

fn propagate(target: &mut Track, before: &Track, after: &Track) {
    if before.enabled != after.enabled {
        target.enabled = after.enabled;
    }
    if before.default != after.default {
        target.default = after.default;
    }
    if before.forced != after.forced {
        target.forced = after.forced;
    }
    if before.hearing_impaired != after.hearing_impaired {
        target.hearing_impaired = after.hearing_impaired;
    }
    if before.language != after.language {
        target.language.clone_from(&after.language);
    }
    if before.codec != after.codec {
        target.codec.clone_from(&after.codec);
    }
    if before.bitrate != after.bitrate {
        target.bitrate.clone_from(&after.bitrate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsing_pauses_until_returning_to_a_running_or_starting_job() {
        let mut page = JobPage::default();
        page.started(1);
        assert_eq!(page.index, 1);
        page.select(0, false);
        page.started(2);
        assert_eq!(page.index, 0);
        page.select(2, true);
        page.started(3);
        assert_eq!(page.index, 3);
        page.select(5, false);
        page.started(4);
        assert_eq!(page.index, 5);
        page.started(5);
        page.started(6);
        assert_eq!(page.index, 6);
    }

    #[test]
    fn new_workspace_loads_saved_preset_values() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let name = ini.required("UI Defaults", "default_video_preset").unwrap();
        let settings = serde_json::json!({
            "lastPreset": name,
            "workingPresetNative": {
                "name": name,
                "audioOnly": true,
                "options": { "audio_codec": "copy", "audio_bitrate": "1" },
            },
        });
        let config = Config {
            root: PathBuf::new(),
            packaged: false,
            ini,
            presets,
            custom: Ini::default(),
            settings,
        };
        let name = config.settings["lastPreset"].as_str().unwrap();
        let expected = Options::preset(&config.ini, &config.presets, name, None, &[]).unwrap();
        let source = Source {
            path: PathBuf::from("source.flac"),
            size: None,
            chapter_count: 0,
            duration: None,
            streams: vec![],
            format: "flac".into(),
            crop: None,
            preview: None,
        };
        let workspace = Workspace::setup(
            vec![source],
            Selection::Files,
            &config,
            &[],
            &egui::Context::default(),
        )
        .unwrap();
        assert_eq!(workspace.options[0].audio_codec, expected.audio_codec);
        assert_eq!(workspace.options[0].audio_bitrate, expected.audio_bitrate);
    }

    #[test]
    fn reveal_uses_the_destination_directory() {
        assert_eq!(
            output_directory(Path::new("My Output/video.mp4")),
            Path::new("My Output")
        );
        assert_eq!(output_directory(Path::new("video.mp4")), Path::new("."));
    }
}
