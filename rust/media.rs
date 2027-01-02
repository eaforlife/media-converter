use crate::{
    config::Result,
    process::{capture, command},
};
use regex::Regex;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, OnceLock,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
    #[serde(other)]
    Other,
}

impl Kind {
    pub fn specifier(self) -> &'static str {
        match self {
            Self::Video => "v",
            Self::Audio => "a",
            Self::Subtitle => "s",
            Self::Other => "",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Stream {
    pub index: usize,
    #[serde(rename = "codec_type")]
    pub kind: Kind,
    #[serde(rename = "codec_name", default)]
    pub codec: String,
    #[serde(default)]
    pub codec_long_name: String,
    #[serde(default)]
    pub codec_tag_string: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub pix_fmt: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub sample_aspect_ratio: String,
    #[serde(default)]
    pub channels: u32,
    #[serde(default)]
    pub channel_layout: String,
    #[serde(default)]
    pub sample_rate: String,
    #[serde(default)]
    pub avg_frame_rate: String,
    #[serde(default)]
    pub field_order: String,
    #[serde(default)]
    pub color_transfer: String,
    #[serde(default)]
    pub color_primaries: String,
    #[serde(default)]
    pub color_space: String,
    #[serde(default)]
    pub closed_captions: u8,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    #[serde(default)]
    pub disposition: BTreeMap<String, u8>,
    #[serde(default)]
    pub side_data_list: Vec<serde_json::Value>,
    #[serde(skip)]
    pub external: Option<PathBuf>,
    #[serde(skip)]
    pub synthetic_caption: bool,
}

impl Stream {
    pub fn cuda_input(&self, decoder: &str) -> [String; 6] {
        let i = self.index;
        [
            format!("-hwaccel:{i}"),
            "cuda".into(),
            format!("-hwaccel_output_format:{i}"),
            "cuda".into(),
            format!("-c:{i}"),
            decoder.into(),
        ]
    }

    pub fn flag(&self, name: &str) -> bool {
        self.disposition.get(name) == Some(&1)
    }

    pub fn language(&self) -> &str {
        self.tags
            .get("language")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("und")
    }

    fn video_metadata(&self) -> String {
        let mut text = format!(
            "{} {} {} {}",
            self.codec, self.codec_long_name, self.codec_tag_string, self.profile
        );
        for tag in self.tags.values() {
            text.push(' ');
            text.push_str(tag);
        }
        for data in &self.side_data_list {
            text.push(' ');
            text.push_str(&data.to_string());
        }
        text.make_ascii_lowercase();
        text
    }

    pub fn dynamic_range(&self) -> &'static str {
        let text = self.video_metadata();
        if self.color_transfer.eq_ignore_ascii_case("arib-std-b67") {
            "HLG"
        } else if ["hdr10+", "dynamic hdr plus", "smpte2094"]
            .iter()
            .any(|s| text.contains(s))
        {
            "HDR10+"
        } else if self.color_transfer.eq_ignore_ascii_case("smpte2084")
            || ["mastering display", "content light level", "hdr10"]
                .iter()
                .any(|s| text.contains(s))
        {
            "HDR10"
        } else if Self::has_dv(&text) {
            "Dolby Vision"
        } else {
            "SDR"
        }
    }

    pub fn hdr(&self) -> bool {
        self.dynamic_range() != "SDR"
    }

    fn has_dv(text: &str) -> bool {
        static DV: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("dolby.?vision|dovi|dvhe|dvh1").unwrap());
        DV.is_match(text)
    }

    pub fn dolby_vision(&self) -> bool {
        Self::has_dv(&self.video_metadata())
    }

    pub fn text_subtitle(&self) -> bool {
        matches!(
            self.codec.as_str(),
            "subrip"
                | "srt"
                | "webvtt"
                | "mov_text"
                | "ass"
                | "ssa"
                | "text"
                | "eia_608"
                | "eia_708"
        )
    }

    pub fn hearing_impaired(&self) -> bool {
        static SDH: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(?:SDH|HI|hearing[ _-]impaired|hard[ _-]of[ _-]hearing)\b").unwrap()
        });
        self.flag("hearing_impaired")
            || ["title", "description", "handler_name", "handler", "comment"]
                .iter()
                .any(|tag| self.tags.get(*tag).is_some_and(|value| SDH.is_match(value)))
    }

    pub fn fps(&self) -> Option<f64> {
        let (n, d) = self.avg_frame_rate.split_once('/')?;
        let rate = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
        (rate.is_finite() && rate > 0.0).then_some(rate)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Crop {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
}

impl std::fmt::Display for Crop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}:{}", self.width, self.height, self.x, self.y)
    }
}

#[derive(Clone)]
pub struct Source {
    pub path: PathBuf,
    pub size: Option<u64>,
    pub chapter_count: usize,
    pub duration: Option<f64>,
    pub streams: Vec<Stream>,
    pub format: String,
    pub crop: Option<Crop>,
    pub preview: Option<Vec<u8>>,
}

impl Source {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    pub fn video(&self) -> Option<&Stream> {
        self.tracks(Kind::Video).next()
    }

    pub fn tracks(&self, kind: Kind) -> impl Iterator<Item = &Stream> {
        self.streams
            .iter()
            .filter(move |s| s.kind == kind && !(kind == Kind::Video && s.flag("attached_pic")))
    }
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    #[serde(default)]
    format: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    chapters: Vec<serde_json::Value>,
}

pub fn probe(ffprobe: &Path, path: &Path) -> Result<Source> {
    let inspect = |extra: &[&str]| {
        capture(
            command(ffprobe)
                .args(extra)
                .args([
                    "-v",
                    "error",
                    "-show_streams",
                    "-show_format",
                    "-show_chapters",
                    "-of",
                    "json",
                    "-i",
                ])
                .arg(path),
            Duration::from_secs(30),
        )
    };
    // New FFprobe versions only report embedded CC after decoding frames.
    let mut output = inspect(&["-analyze_frames", "-read_intervals", "%+3"])?;
    if !output.status.success()
        && String::from_utf8_lossy(&output.stderr).contains("analyze_frames")
    {
        output = inspect(&[])?;
    }
    if !output.status.success() {
        return Err(format!(
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let probe: Probe = serde_json::from_slice(&output.stdout)?;
    let mut source = Source {
        path: path.to_owned(),
        size: fs::metadata(path).ok().map(|metadata| metadata.len()),
        chapter_count: probe.chapters.len(),
        duration: probe
            .format
            .get("duration")
            .and_then(|value| value.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0),
        format: probe
            .format
            .get("format_name")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned(),
        streams: probe.streams,
        crop: None,
        preview: None,
    };
    if source.video().is_none() && source.tracks(Kind::Audio).next().is_none() {
        return Err(format!("{} has no video or audio tracks", path.display()).into());
    }
    if source
        .video()
        .is_some_and(|video| video.closed_captions != 0)
        && !source
            .tracks(Kind::Subtitle)
            .any(|stream| matches!(stream.codec.as_str(), "eia_608" | "eia_708"))
    {
        let index = source
            .streams
            .iter()
            .map(|stream| stream.index)
            .max()
            .unwrap_or(0)
            + 1;
        let mut stream: Stream = serde_json::from_value(serde_json::json!({
            "index": index, "codec_type": "subtitle", "codec_name": "eia_608"
        }))?;
        stream.synthetic_caption = true;
        source.streams.push(stream);
    }
    Ok(source)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Episode {
    pub title: String,
    pub year: Option<u16>,
    pub season: u16,
    pub episode: u16,
    pub group: Option<String>,
}

pub fn path_segment(value: &str) -> String {
    let safe: String = value
        .chars()
        .take(150)
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*[]".contains(character) {
                ' '
            } else {
                character
            }
        })
        .filter(|character| *character != '!')
        .collect();
    let safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    let safe = safe.trim_matches([' ', '.']);
    let device = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ["con", "prn", "aux", "nul"].contains(&device.as_str())
        || (device.len() == 4
            && (device.starts_with("com") || device.starts_with("lpt"))
            && device.as_bytes()[3].is_ascii_digit())
    {
        format!("_{safe}")
    } else if safe.is_empty() {
        "Untitled".into()
    } else {
        safe.to_owned()
    }
}

pub fn movie(name: &str) -> (String, Option<u16>) {
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ ._(-]((?:19|20)\d{2})(?:$|[ ._)-])").unwrap());
    static DETAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)[ ._-](?:\d{3,4}[pi]|4k|uhd|blu[ ._-]?ray|bdrip|remux|web[ ._-]?(?:dl|rip)|hdtv|dvdrip|[xh][ ._-]?26[45]|avc|hevc|av1)(?:$|[ ._-])").unwrap()
    });
    let detail = DETAIL.find(name).map_or(name.len(), |found| found.start());
    let year = YEAR.captures_iter(&name[..detail]).last();
    let end = year
        .as_ref()
        .and_then(|found| found.get(0))
        .map_or(detail, |year| year.start());
    (
        path_segment(&name[..end].replace(['.', '_'], " ")),
        year.and_then(|year| year[1].parse().ok()),
    )
}

pub fn episode(name: &str) -> Option<Episode> {
    static EPISODE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)[ ._-](?:s(\d{1,2})[ ._-]*e(\d{1,3})|(\d{1,2})x(\d{1,3}))(?:$|[ ._-])")
            .unwrap()
    });
    static YEAR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:^|[ ._(-])((?:19|20)\d{2})\)?$").unwrap());
    static GROUP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)-([a-z0-9][a-z0-9_]{1,31})$").unwrap());
    static RELEASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[ ._-])(?:\d{3,4}[pi]|4k|uhd|web[ ._-]?(?:dl|rip)|blu[ ._-]?ray|hdtv|remux|[hx][ ._-]?26[45]|hevc|av1)(?:$|[ ._-])").unwrap()
    });
    let marker = EPISODE.captures(name)?;
    let prefix = &name[..marker.get(0)?.start()];
    let year = YEAR.captures(prefix);
    let title = year
        .as_ref()
        .map_or(prefix, |year| &prefix[..year.get(0).unwrap().start()]);
    let title = title
        .replace(['.', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let title = title.trim_matches([' ', '-']).to_owned();
    if title.is_empty() {
        return None;
    }
    let tail = &name[marker.get(0)?.end()..];
    // A bare episode title ending in "-Word" does not identify a release group.
    let group = GROUP
        .captures(tail)
        .filter(|group| {
            RELEASE.is_match(&tail[..group.get(0).unwrap().start()])
                && !["dl", "rip", "ray", "hd", "ma", "264", "265"]
                    .iter()
                    .any(|part| group[1].eq_ignore_ascii_case(part))
        })
        .map(|group| group[1].to_ascii_lowercase());
    Some(Episode {
        title,
        year: year.and_then(|year| year[1].parse().ok()),
        season: marker
            .get(1)
            .or_else(|| marker.get(3))?
            .as_str()
            .parse()
            .ok()?,
        episode: marker
            .get(2)
            .or_else(|| marker.get(4))?
            .as_str()
            .parse()
            .ok()?,
        group,
    })
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct CropKey {
    title: String,
    year: Option<u16>,
    group: String,
    width: u32,
    height: u32,
    aspect: String,
    codec: String,
    pixel_format: String,
    field_order: String,
}

fn crop_key(source: &Source) -> Option<CropKey> {
    let identity = episode(source.path.file_stem()?.to_str()?)?;
    let video = source.video()?;
    Some(CropKey {
        title: identity.title.to_lowercase(),
        year: identity.year,
        group: identity.group?,
        width: video.width,
        height: video.height,
        aspect: video.sample_aspect_ratio.clone(),
        codec: video.codec.clone(),
        pixel_format: video.pix_fmt.clone(),
        field_order: video.field_order.clone(),
    })
}

pub struct Scan<'a> {
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
    pub samples: u32,
    pub frames: u32,
    pub cuda_decoders: &'a [String],
}

impl Scan<'_> {
    pub fn run(
        &self,
        paths: &[PathBuf],
        audio_only: bool,
        reuse_crop: bool,
        progress: impl Fn(usize, &Path) + Sync,
    ) -> Vec<Result<Source>> {
        let workers = if audio_only {
            thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 12))
        } else {
            2
        };
        let mut sources = parallel(paths.len(), workers, |index| {
            probe(self.ffprobe, &paths[index])
        });
        let mut representative = HashMap::new();
        let crop_sources: Vec<_> = sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let key = reuse_crop
                    .then(|| source.as_ref().ok().and_then(crop_key))
                    .flatten();
                key.map_or(index, |key| *representative.entry(key).or_insert(index))
            })
            .collect();
        let mut groups = vec![Vec::new(); sources.len()];
        for (index, &representative) in crop_sources.iter().enumerate() {
            groups[representative].push(index);
        }
        let ready: Vec<_> = (0..paths.len()).map(|_| AtomicU8::new(0)).collect();
        let completed = AtomicUsize::new(0);
        let mark_ready = |index: usize| {
            if ready[index].fetch_add(1, Ordering::AcqRel) == 1 {
                progress(completed.fetch_add(1, Ordering::Relaxed) + 1, &paths[index]);
            }
        };
        let (crops, previews) = thread::scope(|scope| {
            let previews = scope.spawn(|| {
                sources
                    .iter()
                    .enumerate()
                    .map(|(index, source)| {
                        let preview = source
                            .as_ref()
                            .ok()
                            .filter(|source| source.video().is_some())
                            .and_then(|source| self.preview(source).ok());
                        mark_ready(index);
                        preview
                    })
                    .collect::<Vec<_>>()
            });
            let mut crops = vec![None; sources.len()];
            for (index, group) in groups
                .iter()
                .enumerate()
                .filter(|(_, group)| !group.is_empty())
            {
                let crop = sources[index]
                    .as_ref()
                    .ok()
                    .filter(|source| source.video().is_some())
                    .and_then(|source| self.detect_crop(source).ok().flatten());
                for &member in group {
                    crops[member] = crop;
                    mark_ready(member);
                }
            }
            (crops, previews.join().unwrap())
        });
        for ((source, crop), preview) in sources.iter_mut().zip(crops).zip(previews) {
            if let Ok(source) = source {
                source.crop = crop;
                source.preview = preview;
            }
        }
        sources
    }

    fn decode(&self, video: &Stream) -> Vec<String> {
        let codec = if video.codec == "mpeg2video" {
            "mpeg2"
        } else {
            &video.codec
        };
        let decoder = format!("{codec}_cuvid");
        if !self.cuda_decoders.contains(&decoder) {
            return Vec::new();
        }
        video.cuda_input(&decoder).into()
    }

    fn visual(
        &self,
        source: &Source,
        seek: f64,
        frames: u32,
        filters: [&str; 2],
        preview: bool,
    ) -> Result<Vec<u8>> {
        let video = source.video().ok_or("No video stream")?;
        let hardware = self.decode(video);
        for cuda in [true, false] {
            if cuda && hardware.is_empty() {
                continue;
            }
            let mut ffmpeg = command(self.ffmpeg);
            ffmpeg.args([
                "-hide_banner",
                "-nostdin",
                "-filter_threads",
                "1",
                "-threads",
                "2",
                "-ss",
                &format!("{seek:.3}"),
            ]);
            if cuda {
                ffmpeg.args(&hardware);
            }
            ffmpeg.arg("-i").arg(&source.path).args([
                "-map",
                &format!("0:{}", video.index),
                "-an",
                "-sn",
                "-frames:v",
                &frames.to_string(),
                "-vf",
                filters[usize::from(cuda)],
            ]);
            if preview {
                ffmpeg.args([
                    "-loglevel",
                    "error",
                    "-threads",
                    "1",
                    "-q:v",
                    "3",
                    "-f",
                    "image2pipe",
                    "-vcodec",
                    "mjpeg",
                    "-",
                ]);
            } else {
                ffmpeg.args(["-f", "null", "-"]);
            }
            match capture(&mut ffmpeg, Duration::from_secs(45)) {
                Ok(output) if output.status.success() => {
                    return Ok(if preview {
                        output.stdout
                    } else {
                        output.stderr
                    });
                }
                Ok(output) if !cuda => {
                    return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
                }
                Err(error) if !cuda => return Err(error),
                _ => {}
            }
        }
        unreachable!()
    }

    fn preview(&self, source: &Source) -> Result<Vec<u8>> {
        self.visual(
            source,
            source.duration.unwrap_or(0.0) * 0.35,
            1,
            [
                "scale=-2:320",
                "scale_cuda=w=-2:h=320:format=nv12,hwdownload,format=nv12",
            ],
            true,
        )
    }

    fn detect_crop(&self, source: &Source) -> Result<Option<Crop>> {
        static CROP: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"crop=(\d+):(\d+):(\d+):(\d+)").unwrap());
        let video = source.video().ok_or("No video stream")?;
        if video.width < 2 || video.height < 2 {
            return Ok(None);
        }
        let factor = (320.0 / f64::from(video.width.max(video.height))).min(1.0);
        let even = |dimension: f64| (dimension / 2.0).round() as u32 * 2;
        let w = even(f64::from(video.width) * factor).clamp(2, 320);
        let h = even(f64::from(video.height) * factor).clamp(2, 320);
        let duration = source.duration.unwrap_or(0.0);
        let times = sample_times(duration, self.samples);
        let mut votes = HashMap::new();
        for seek in &times {
            let cpu =
                format!("scale={w}:{h}:flags=fast_bilinear,cropdetect=limit=24:round=2:reset=0");
            let format = if video.pix_fmt.contains("10") {
                "p010le"
            } else {
                "nv12"
            };
            let gpu = format!(
                "scale_cuda=w={w}:h={h}:format={format},hwdownload,format={format},cropdetect=limit=24:round=2:reset=0"
            );
            let Ok(output) = self.visual(source, *seek, self.frames, [&cpu, &gpu], false) else {
                continue;
            };
            let mut current = HashMap::new();
            for hit in CROP.captures_iter(&String::from_utf8_lossy(&output)) {
                let part = |index: usize| hit[index].parse::<u32>().unwrap_or(u32::MAX);
                let (width, height, x, y) = (part(1), part(2), part(3), part(4));
                if width == 0
                    || height == 0
                    || x.saturating_add(width) > w
                    || y.saturating_add(height) > h
                {
                    continue;
                }
                let scaled =
                    |margin, from, to| even(f64::from(margin) * f64::from(to) / f64::from(from));
                let left = scaled(x, w, video.width);
                let right = scaled(w - x - width, w, video.width);
                let top = scaled(y, h, video.height);
                let bottom = scaled(h - y - height, h, video.height);
                let crop = Crop {
                    width: video.width.saturating_sub(left + right),
                    height: video.height.saturating_sub(top + bottom),
                    x: left,
                    y: top,
                };
                *current.entry(crop).or_insert(0usize) += 1;
            }
            let frames = current.values().sum::<usize>();
            if let Some((winner, _)) = current.into_iter().find(|(_, count)| *count > frames / 2) {
                *votes.entry(winner).or_insert(0usize) += 1;
            }
        }
        Ok(votes.into_iter().find_map(|(crop, count)| {
            (count > times.len() / 2
                && crop.width > 0
                && crop.height > 0
                && (crop.width != video.width || crop.height != video.height))
                .then_some(crop)
        }))
    }
}

fn sample_times(duration: f64, samples: u32) -> Vec<f64> {
    if duration <= 1.0 {
        return vec![0.0];
    }
    if samples <= 1 {
        return vec![duration * 0.5];
    }
    (0..samples)
        .map(|index| duration * (0.3 + 0.4 * f64::from(index) / f64::from(samples - 1)))
        .collect()
}

fn parallel<T: Send + Sync>(
    count: usize,
    workers: usize,
    work: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    let slots: Vec<_> = (0..count).map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..workers.min(count) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let _ = slots[index].set(work(index));
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap())
        .collect()
}

pub fn discover(root: &Path, extensions: &[String]) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir()
                && !linked(&entry.metadata()?)
                && !entry.file_name().eq_ignore_ascii_case("converted")
            {
                pending.push(path);
            } else if kind.is_file() && extension_is(&path, extensions) {
                paths.push(path);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

pub fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub fn extension_is(path: &Path, extensions: &[String]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(extension))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_keys_match_show_year_and_group_and_reject_unknown_releases() {
        let a = episode("Crash.2.S02E01.1080p.VIKI.WEB-DL.DUAL.AAC2.0.H.264-N4B1L").unwrap();
        let b = episode("Crash.2.S02E02.1080p.VIKI.WEB-DL.DUAL.AAC2.0.H.264-N4B1L").unwrap();
        let c = episode("Dexter.Resurrection.S02E01.Risky.Business.2160p.ATV.WEB-DL.DDP5.1.Atmos.DV.HDR.H.265-FLUX").unwrap();
        assert_eq!((&a.title, a.year, &a.group), (&b.title, b.year, &b.group));
        assert_ne!((&a.title, a.year, &a.group), (&c.title, c.year, &c.group));
        assert_ne!(a.episode, b.episode);
        assert_eq!(
            episode("Crash.2.2022.S02E02.1080p.WEB-DL-N4B1L")
                .unwrap()
                .year,
            Some(2022)
        );
        assert!(
            episode("Crash.2.S02E03.Risky-Business")
                .unwrap()
                .group
                .is_none()
        );
    }

    #[test]
    fn dynamic_range_uses_transfer_tags_and_side_data() {
        for (transfer, tag, metadata, expected, dv) in [
            ("bt709", "hvc1", "", "SDR", false),
            ("arib-std-b67", "hvc1", "", "HLG", false),
            ("smpte2084", "dvhe", "", "HDR10", true),
            ("", "dvh1", "", "Dolby Vision", true),
            ("", "hvc1", "Content light level metadata", "HDR10", false),
            (
                "",
                "hvc1",
                "DOVI configuration record",
                "Dolby Vision",
                true,
            ),
            ("", "hvc1", "SMPTE2094-40", "HDR10+", false),
        ] {
            let stream: Stream = serde_json::from_value(serde_json::json!({"index":0,"codec_type":"video","color_transfer":transfer,"codec_tag_string":tag,"side_data_list":[{"side_data_type":metadata}]})).unwrap();
            assert_eq!(stream.dynamic_range(), expected);
            assert_eq!(stream.dolby_vision(), dv);
        }
    }

    #[test]
    fn crop_sample_times_span_the_middle_of_the_video() {
        let ini = crate::config::Ini::parse(include_str!("../config.ini")).unwrap();
        let count = ini.number("Video Filters", "auto_crop_samples").unwrap();
        let times = sample_times(100.0, count);
        assert_eq!(times.len(), count as usize);
        assert_eq!(times[count as usize / 2], 50.0);
        assert_eq!(sample_times(0.0, count), [0.0]);
    }
}
