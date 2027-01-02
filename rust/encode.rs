use crate::{
    config::{self, Ini, Result, Section},
    media::{self, Kind, Source, Stream},
    process::command,
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

#[derive(Clone, PartialEq, Eq)]
pub struct Track {
    pub enabled: bool,
    pub codec: String,
    pub bitrate: String,
    pub language: String,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub stereo: Option<Box<Track>>,
}

impl Track {
    fn from_stream(stream: &Stream, codec: &str, bitrate: &str) -> Self {
        Self {
            enabled: true,
            codec: codec.to_owned(),
            bitrate: bitrate.to_owned(),
            language: stream.language().to_owned(),
            default: stream.kind == Kind::Video || stream.flag("default"),
            forced: stream.flag("forced"),
            hearing_impaired: stream.hearing_impaired(),
            stereo: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct TrackSettings(pub BTreeMap<usize, Track>);

impl TrackSettings {
    pub fn new(source: &Source, options: &Options) -> Self {
        let mut settings = Self(
            source
                .streams
                .iter()
                .map(|stream| {
                    let (codec, bitrate) = if stream.kind == Kind::Audio {
                        (&*options.audio_codec, &*options.audio_bitrate)
                    } else {
                        ("copy", "")
                    };
                    let mut track = Track::from_stream(stream, codec, bitrate);
                    if stream.kind == Kind::Audio && stream.channels > 2 {
                        track.bitrate.clone_from(&options.downmix_bitrate);
                        let mut stereo = track.clone();
                        stereo.default = false;
                        stereo.forced = false;
                        if stereo.codec == "copy" {
                            stereo.codec = "libfdk_aac".into();
                        }
                        track.stereo = Some(Box::new(stereo));
                    }
                    if stream.kind == Kind::Subtitle && options.preset == "Music Video" {
                        track.enabled = matches!(
                            stream.codec.as_str(),
                            "srt" | "subrip" | "webvtt" | "eia_608" | "eia_708"
                        );
                    }
                    (stream.index, track)
                })
                .collect(),
        );
        for kind in [Kind::Video, Kind::Audio, Kind::Subtitle] {
            let mut default = false;
            let mut forced = false;
            for stream in source.tracks(kind) {
                let track = settings.0.get_mut(&stream.index).unwrap();
                track.default &= !default;
                track.forced &= !forced;
                default |= track.default;
                forced |= track.forced;
            }
        }
        if options.keep_surround && options.encode_audio {
            settings.surround(source, true);
        }
        settings
    }

    pub fn surround(&mut self, source: &Source, keep: bool) {
        let chosen = source
            .tracks(Kind::Audio)
            .filter_map(|s| {
                let track = self.0.get(&s.index)?;
                (track.enabled && track.stereo.as_ref()?.enabled)
                    .then_some((!track.default, s.index))
            })
            .min()
            .map(|(_, index)| index);
        for stream in source.tracks(Kind::Audio) {
            let Some(track) = self.0.get_mut(&stream.index) else {
                continue;
            };
            if keep && chosen.is_some() {
                track.default = false;
            }
            if let Some(stereo) = &mut track.stereo {
                if keep {
                    stereo.default = chosen == Some(stream.index);
                    stereo.forced = std::mem::take(&mut track.forced);
                } else {
                    track.default |= std::mem::take(&mut stereo.default);
                    track.forced |= std::mem::take(&mut stereo.forced);
                }
            }
        }
    }

    pub fn exclusive(&mut self, source: &Source, index: usize, before: &Track, after: &Track) {
        let Some(stream) = source.streams.iter().find(|s| s.index == index) else {
            return;
        };
        let selected = |flag: fn(&Track) -> bool| {
            if flag(after) && !flag(before) {
                Some(false)
            } else if after.stereo.as_deref().is_some_and(flag)
                && !before.stereo.as_deref().is_some_and(flag)
            {
                Some(true)
            } else {
                None
            }
        };
        let default = selected(|t| t.default);
        let forced = selected(|t| t.forced);
        if default.is_none() && forced.is_none() {
            return;
        }
        for other in source.tracks(stream.kind) {
            let Some(track) = self.0.get_mut(&other.index) else {
                continue;
            };
            let apply = |track: &mut Track, stereo: bool| {
                if let Some(winner) = default {
                    track.default = other.index == index && winner == stereo;
                }
                if let Some(winner) = forced {
                    track.forced = other.index == index && winner == stereo;
                }
            };
            apply(track, false);
            if let Some(stereo) = &mut track.stereo {
                apply(stereo, true);
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Options {
    pub preset: String,
    pub format: String,
    pub codec: String,
    pub encoder: String,
    pub main10: bool,
    pub high: bool,
    pub crop: bool,
    pub scale: String,
    pub scale_locked: bool,
    pub resolution: String,
    pub frame_rate: String,
    pub tone_map: bool,
    pub encode_video: bool,
    pub encode_audio: bool,
    pub encode_subtitle: bool,
    pub include_audio: bool,
    pub include_subtitle: bool,
    pub strip_metadata: bool,
    pub keep_surround: bool,
    pub downmix: bool,
    pub compress: bool,
    pub resample: bool,
    pub normalize: bool,
    pub captions: bool,
    pub audio_codec: String,
    pub audio_bitrate: String,
    pub downmix_bitrate: String,
    pub quality: u32,
    pub bitrate_control: bool,
    pub bitrate: u32,
    pub max_rate: u32,
    pub buffer_multiplier: u32,
    pub speed: u32,
    pub tune: String,
    pub advanced: Section,
    tier: String,
    rate_basis: (u32, u32),
    explicit_rates: (bool, bool),
}

pub fn software_encoder(codec: &str) -> &'static str {
    match codec {
        "H.264" => "libx264",
        "AV1" => "libsvtav1",
        _ => "libx265",
    }
}

fn encoder_family(encoder: &str) -> &str {
    for family in ["nvenc", "amf", "qsv", "videotoolbox", "vaapi"] {
        if encoder.ends_with(family) {
            return family;
        }
    }
    "software"
}

fn tier(video: Option<&Stream>, scale: &str) -> &'static str {
    match scale {
        "4k" => "4k",
        "1080p" => "1080p",
        "720p" => "720p",
        "360p" => "360p",
        _ => match video.map_or(0, |video| video.height) {
            1441.. => "4k",
            721..=1440 => "1080p",
            361..=720 | 0 => "720p",
            _ => "360p",
        },
    }
}

impl Options {
    pub fn preset(
        ini: &Ini,
        presets: &Ini,
        name: &str,
        video: Option<&Stream>,
        encoders: &[String],
    ) -> Result<Self> {
        let section = presets
            .0
            .get(name)
            .ok_or_else(|| format!("Unknown preset {name}"))?;
        let get = |key: &str| section.get(key).map(String::as_str);
        let flag = |key: &str, inherited: bool| -> Result<bool> {
            get(key).map_or(Ok(inherited), |value| {
                config::boolean(value).ok_or_else(|| format!("Invalid [{name}] {key}").into())
            })
        };
        let behavior = |key| flag(key, ini.flag("Job Behavior Defaults", key)?);
        let scale = get("scale").unwrap_or("disabled").to_owned();
        let tier_name = tier(video, &scale);
        let tier_value = |key: &str| get(&format!("{key}_{tier_name}")).or_else(|| get(key));
        let custom_encoder = get("encoder");
        let defaults_codec = ini.required("UI Defaults", "default_video_codec")?;
        let codec = tier_value("preferred_video_codec")
            .unwrap_or_else(|| match custom_encoder {
                Some(encoder) if encoder.contains("264") => "H.264",
                Some(encoder) if encoder.contains("av1") => "AV1",
                Some(encoder) if encoder.contains("265") || encoder.contains("hevc") => "HEVC",
                _ => defaults_codec,
            })
            .to_owned();
        let encoder = custom_encoder
            .filter(|encoder| {
                encoders.iter().any(|id| id == encoder) || *encoder == software_encoder(&codec)
            })
            .or_else(|| {
                encoders
                    .iter()
                    .find(|encoder| {
                        ini.get(&format!("Encoder: {encoder}"), "codec") == Some(&codec)
                    })
                    .map(String::as_str)
            })
            .unwrap_or_else(|| software_encoder(&codec))
            .to_owned();
        let source_10 = video.is_some_and(|video| {
            video.hdr() || video.pix_fmt.contains("10") || video.profile.contains("Main 10")
        });
        let main10 = codec != "H.264"
            && flag(
                "pixel_format_10_bit",
                flag("default_main10", ini.flag("UI Defaults", "default_main10")?)? || source_10,
            )?;
        let family = encoder_family(&encoder);
        let configured_audio = get("audio_codec").unwrap_or_default();
        let audio_codec = match configured_audio {
            "opus" | "libopus" => "libopus",
            "copy" => "copy",
            _ => "libfdk_aac",
        }
        .to_owned();
        let bitrate_key = if audio_codec == "libopus" {
            "opus"
        } else {
            "aac"
        };
        let audio_bitrate = get("audio_bitrate")
            .or_else(|| get(&format!("audio_{bitrate_key}_stereo")))
            .unwrap_or_default()
            .to_owned();
        let downmix_bitrate = get("audio_bitrate")
            .or_else(|| get(&format!("audio_{bitrate_key}_downmix")))
            .unwrap_or(&audio_bitrate)
            .to_owned();
        let quality = get("quality")
            .or_else(|| tier_value(&format!("quality_{family}")))
            .unwrap_or("0")
            .parse()?;
        let speed = tier_value("encoder_speed").unwrap_or("1").parse()?;
        let tune = get("encoder_tune")
            .or_else(|| get(&format!("tune_{family}")))
            .unwrap_or_default()
            .to_owned();
        let mut advanced = Section::new();
        for key in [
            "b_frames",
            "multipass",
            "b_ref_mode",
            "adaptive_b_frames",
            "scene_cut_detection",
            "rc_lookahead",
            "non_reference_p",
            "spatial_aq",
            "temporal_aq",
        ] {
            let codec_value = if codec == "AV1" {
                get(&format!("{key}_av1"))
            } else {
                None
            };
            if let Some(value) = codec_value.or_else(|| tier_value(key)) {
                advanced.insert(key.to_owned(), value.to_owned());
            }
        }
        if main10 && custom_encoder.is_none() {
            let aq_key = if name == "Streaming" {
                "streaming_spatial_aq"
            } else {
                "spatial_aq"
            };
            advanced.insert(
                "spatial_aq".to_owned(),
                get(&format!("spatial_aq_{tier_name}"))
                    .unwrap_or(ini.required("Main10 Defaults", aq_key)?)
                    .to_owned(),
            );
            advanced.insert(
                "b_frames".to_owned(),
                if name == "Streaming" {
                    u8::from(flag("b_frames", ini.flag("Main10 Defaults", "b_frames")?)?)
                        .to_string()
                } else {
                    ini.required("Main10 Defaults", "b_frames")?.to_owned()
                },
            );
        }
        let mut options = Self {
            preset: name.to_owned(),
            format: get("format")
                .ok_or("Preset requires an output format")?
                .to_owned(),
            codec,
            encoder,
            main10,
            high: get("encoder_profile") == Some("high")
                || video
                    .is_some_and(|video| video.codec == "h264" && video.profile.contains("High")),
            crop: flag("auto_crop", ini.flag("UI Defaults", "auto_crop")?)?,
            scale,
            scale_locked: flag("scale_locked", false)?,
            resolution: String::new(),
            frame_rate: if get("frame_rate_override") == Some("0") {
                "passthrough"
            } else {
                get("frame_rate").unwrap_or("passthrough")
            }
            .to_owned(),
            tone_map: flag(
                "tone_map_hdr_to_sdr",
                ini.flag("UI Defaults", "tone_map_hdr_to_sdr")?,
            )?,
            encode_video: true,
            encode_audio: true,
            encode_subtitle: true,
            include_audio: behavior("remux_audio")?,
            include_subtitle: behavior("remux_subtitles")?,
            strip_metadata: behavior("strip_metadata")?,
            keep_surround: behavior("do_not_replace_audio")?,
            downmix: behavior("downmix_to_stereo")?,
            compress: flag("dynamic_range_compression", false)?,
            resample: flag(
                "resample_lossless_to_48k",
                ini.flag("UI Defaults", "resample_lossless_to_48k")?,
            )?,
            normalize: flag(
                "normalize_audio",
                ini.flag("UI Defaults", "normalize_audio")?,
            )?,
            captions: flag(
                "extract_closed_captions",
                name == "Music Video"
                    && ini.flag("Music Video Workflow", "extract_closed_captions")?,
            )?,
            audio_codec,
            audio_bitrate,
            downmix_bitrate,
            quality,
            bitrate_control: flag("bitrate_control", true)?,
            bitrate: 0,
            max_rate: 0,
            buffer_multiplier: ini.number("Video Behavior", "buffer_multiplier")?,
            speed,
            tune,
            advanced,
            tier: tier_name.to_owned(),
            rate_basis: (0, 0),
            explicit_rates: (false, false),
        };
        options.update_profile(ini, presets, video)?;
        Ok(options)
    }

    pub fn update_profile(
        &mut self,
        ini: &Ini,
        presets: &Ini,
        video: Option<&Stream>,
    ) -> Result<()> {
        self.tier = tier(video, &self.scale).to_owned();
        let section = format!("Video Output: {}", self.tier);
        let preset = self.preset.clone();
        let get = |key: &str| presets.get(&preset, key);
        let preset_dimensions =
            get(&format!("resolution_{}", self.tier)).or_else(|| get("resolution"));
        self.resolution = if self.scale == "disabled"
            || (self.preset == "Music Video" && video.is_none_or(|v| v.height <= 1080))
        {
            "-2:-2"
        } else if let Some(resolution) = preset_dimensions.filter(|value| config::dimensions(value))
        {
            resolution
        } else {
            ini.required(&section, "resolution")?
        }
        .to_owned();
        let baseline = |key: &str| -> Result<u32> {
            match get(&format!("{key}_{}", self.tier)).or_else(|| get(key)) {
                Some(value) => Ok(rate(value)?),
                None => ini.number(&section, key),
            }
        };
        self.rate_basis = (baseline("h264_bitrate")?, baseline("h264_max_rate")?);
        if get("rate_basis") == Some("h264") {
            self.rate_basis = (
                get("video_bitrate")
                    .map(rate)
                    .transpose()?
                    .unwrap_or(self.rate_basis.0),
                get("max_rate")
                    .map(rate)
                    .transpose()?
                    .unwrap_or(self.rate_basis.1),
            );
        }
        self.refresh_rates(ini)?;
        if get("encoder").is_some() && get("rate_basis") != Some("h264") {
            self.bitrate = get("video_bitrate")
                .map(rate)
                .transpose()?
                .unwrap_or(self.bitrate);
            self.max_rate = get("max_rate")
                .map(rate)
                .transpose()?
                .unwrap_or(self.max_rate);
        }
        Ok(())
    }

    pub fn set_encoder(
        &mut self,
        codec: &str,
        encoder: &str,
        presets: &Ini,
        ini: &Ini,
    ) -> Result<()> {
        self.codec = codec.to_owned();
        self.encoder = encoder.to_owned();
        if codec == "H.264" {
            self.main10 = false;
        }
        let quality = format!("quality_{}", encoder_family(encoder));
        if let Some(value) = presets
            .get(&self.preset, &format!("{quality}_{}", self.tier))
            .or_else(|| presets.get(&self.preset, &quality))
        {
            self.quality = value.parse()?;
        }
        if let Some(tune) = presets.get(&self.preset, &format!("tune_{}", encoder_family(encoder)))
        {
            self.tune = tune.to_owned();
        }
        self.refresh_rates(ini)
    }

    fn rate_multiplier(&self, ini: &Ini) -> Result<f64> {
        let key = match (self.codec.as_str(), self.main10) {
            ("HEVC", false) => "hevc",
            ("HEVC", true) => "hevc_main10",
            ("AV1", false) => "av1",
            ("AV1", true) => "av1_10bit",
            _ => return Ok(1.0),
        };
        ini.number("Video Codec Rate Multipliers", key)
    }

    pub fn refresh_rates(&mut self, ini: &Ini) -> Result<()> {
        let multiplier = self.rate_multiplier(ini)?;
        if !self.explicit_rates.0 {
            self.bitrate = (f64::from(self.rate_basis.0) * multiplier).round() as u32;
        }
        if !self.explicit_rates.1 {
            self.max_rate = (f64::from(self.rate_basis.1) * multiplier).round() as u32;
        }
        Ok(())
    }

    pub fn manage_manual_rates(&mut self, bitrate: bool, max_rate: bool) {
        self.explicit_rates.0 |= bitrate;
        self.explicit_rates.1 |= max_rate;
    }

    pub fn buffer(&self) -> u32 {
        self.max_rate.saturating_mul(self.buffer_multiplier)
    }

    pub fn saved(&self, ini: &Ini) -> Result<Section> {
        let factor = self.rate_multiplier(ini)?;
        let mut section = self.advanced.clone();
        for (key, value) in [
            ("format", self.format.clone()),
            ("encoder", self.encoder.clone()),
            ("encoder_speed", self.speed.to_string()),
            ("encoder_tune", self.tune.clone()),
            (
                "encoder_profile",
                if self.main10 {
                    "main10"
                } else if self.high {
                    "high"
                } else {
                    ""
                }
                .to_owned(),
            ),
            ("resolution", self.resolution.clone()),
            ("scale", self.scale.clone()),
            ("rate_basis", "h264".to_owned()),
            ("frame_rate", self.frame_rate.clone()),
            ("quality", self.quality.to_string()),
            (
                "video_bitrate",
                ((f64::from(self.bitrate) / factor).round() as u32).to_string(),
            ),
            (
                "max_rate",
                ((f64::from(self.max_rate) / factor).round() as u32).to_string(),
            ),
            ("buffer_multiplier", self.buffer_multiplier.to_string()),
            ("buffer_size", self.buffer().to_string()),
            ("audio_codec", self.audio_codec.clone()),
            ("audio_bitrate", self.audio_bitrate.clone()),
        ] {
            section.insert(key.to_owned(), value);
        }
        for (key, flag) in [
            ("pixel_format_10_bit", self.main10),
            ("auto_crop", self.crop),
            ("bitrate_control", self.bitrate_control),
            ("scale_locked", self.scale_locked),
            ("tone_map_hdr_to_sdr", self.tone_map),
            ("remux_audio", self.include_audio),
            ("remux_subtitles", self.include_subtitle),
            ("strip_metadata", self.strip_metadata),
            ("do_not_replace_audio", self.keep_surround),
            ("downmix_to_stereo", self.downmix),
            ("dynamic_range_compression", self.compress),
            ("resample_lossless_to_48k", self.resample),
            ("normalize_audio", self.normalize),
            ("extract_closed_captions", self.captions),
        ] {
            section.insert(key.to_owned(), u8::from(flag).to_string());
        }
        Ok(section)
    }
}

fn rate(value: &str) -> Result<u32> {
    Ok(value.trim_end_matches(['k', 'K']).parse()?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routing {
    pub video: usize,
    pub audio: usize,
    pub subtitle: usize,
}

impl Routing {
    pub fn single(index: usize) -> Self {
        Self {
            video: index,
            audio: index,
            subtitle: index,
        }
    }

    pub fn pair(sources: &[Source]) -> Self {
        let first_with = |kind| {
            usize::from(
                sources[0].tracks(kind).next().is_none()
                    && sources[1].tracks(kind).next().is_some(),
            )
        };
        Self {
            video: first_with(Kind::Video),
            audio: first_with(Kind::Audio),
            subtitle: first_with(Kind::Subtitle),
        }
    }

    pub fn index(self, kind: Kind) -> usize {
        match kind {
            Kind::Video => self.video,
            Kind::Audio => self.audio,
            _ => self.subtitle,
        }
    }

    pub fn select(&mut self, kind: Kind, index: usize) {
        match kind {
            Kind::Video => self.video = index,
            Kind::Audio => self.audio = index,
            _ => self.subtitle = index,
        }
    }
}

#[derive(Clone)]
pub struct Job {
    pub name: String,
    pub source: PathBuf,
    pub output: PathBuf,
    pub args: Vec<OsString>,
    pub fallback: Option<Vec<OsString>>,
    pub duration: Option<f64>,
    pub fps: Option<f64>,
    pub replace: bool,
    pub lyrics: Option<PathBuf>,
    pub normalize: bool,
    pub captions: Option<Caption>,
}

#[derive(Clone)]
pub struct Caption {
    embedded_video: Option<usize>,
    pub input: PathBuf,
    pub codec: String,
    pub track: Track,
}

pub struct Inputs<'a> {
    pub sources: &'a [Source],
    pub tracks: &'a [TrackSettings],
    pub routing: Routing,
    pub options: &'a Options,
}

impl Inputs<'_> {
    pub fn job(
        &self,
        ini: &Ini,
        directory: &Path,
        smart_name: bool,
        metadata_only: bool,
        cuda: &[String],
        fdk: bool,
    ) -> Result<Job> {
        let primary = self.routing.video;
        let source = &self.sources[primary];
        let name_source = if source.video().is_none() {
            &self.sources[self.routing.audio]
        } else {
            source
        };
        let video = source.video();
        let output = if metadata_only {
            name_source.path.clone()
        } else {
            let stem = if smart_name && video.is_some() && self.options.preset != "Music Video" {
                smart_stem(&name_source.path)
            } else if !smart_name && video.is_some() && self.options.preset != "Music Video" {
                media::path_segment(&format!(
                    "{}_converted",
                    name_source
                        .path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                ))
            } else {
                name_source
                    .path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            };
            let extension = if self.options.format == "source" {
                name_source
                    .path
                    .extension()
                    .and_then(OsStr::to_str)
                    .unwrap_or("mkv")
            } else {
                &self.options.format
            };
            if ![
                "mp4", "mkv", "webm", "m4a", "opus", "mka", "mov", "aac", "flac", "mp3", "wav",
                "ogg", "wma", "ape", "ac3", "eac3", "dts", "alac", "aiff", "aif", "tta", "wv",
                "oga",
            ]
            .contains(&extension.to_ascii_lowercase().as_str())
            {
                return Err("Unsupported output container".into());
            }
            directory.join(format!("{stem}.{extension}"))
        };
        if !metadata_only
            && self.sources.iter().any(|source| {
                source.path == output
                    || fs::canonicalize(&output).ok().as_ref() == Some(&source.path)
            })
        {
            return Err("Choose an output outside the source path".into());
        }
        if !metadata_only
            && self.options.format == "webm"
            && let Some(video) = video
            && (self.options.encode_video && self.options.codec != "AV1"
                || !self.options.encode_video
                    && !["av1", "vp8", "vp9"].contains(&video.codec.as_str()))
        {
            return Err("WebM requires AV1 encoding or a compatible source video".into());
        }
        let (software, captions) = self.arguments(ini, metadata_only, fdk, None)?;
        let decoder = video
            .map(|video| {
                format!(
                    "{}_cuvid",
                    if video.codec == "mpeg2video" {
                        "mpeg2"
                    } else {
                        &video.codec
                    }
                )
            })
            .filter(|decoder| {
                cuda.contains(decoder)
                    && self.options.encoder.ends_with("_nvenc")
                    && self.options.encode_video
                    && !metadata_only
            });
        let (args, fallback) = if decoder.is_some() {
            (
                self.arguments(ini, metadata_only, fdk, decoder.as_deref())?
                    .0,
                Some(software),
            )
        } else {
            (software, None)
        };
        let duration = [self.routing.video, self.routing.audio]
            .into_iter()
            .filter_map(|index| self.sources[index].duration)
            .reduce(f64::max);
        Ok(Job {
            name: name_source.name(),
            source: name_source.path.clone(),
            output,
            args,
            fallback,
            duration,
            fps: video.and_then(Stream::fps),
            replace: metadata_only,
            lyrics: (video.is_none() && !metadata_only)
                .then(|| name_source.path.with_extension("lrc"))
                .filter(|path| path.is_file()),
            normalize: video.is_none() && !metadata_only && self.options.normalize,
            captions,
        })
    }

    fn arguments(
        &self,
        ini: &Ini,
        metadata_only: bool,
        fdk: bool,
        decoder: Option<&str>,
    ) -> Result<(Vec<OsString>, Option<Caption>)> {
        let options = self.options;
        let primary = self.routing.video;
        let mut input_ids = vec![primary, self.routing.audio, self.routing.subtitle];
        input_ids.dedup();
        if input_ids.len() == 3 && input_ids[0] == input_ids[2] {
            input_ids.pop();
        }
        let input_of = |index| input_ids.iter().position(|id| *id == index).unwrap();
        let mut args = Arguments::default();
        for index in &input_ids {
            if *index == primary
                && let Some(decoder) = decoder
            {
                let source = &self.sources[primary];
                let video = source.video().ok_or("No video stream for CUDA decoding")?;
                args.0.extend(video.cuda_input(decoder).map(OsString::from));
                if options.crop
                    && let Some(crop) = source.crop
                {
                    let bottom = video
                        .height
                        .checked_sub(crop.y)
                        .and_then(|h| h.checked_sub(crop.height))
                        .ok_or("Invalid vertical crop")?;
                    let right = video
                        .width
                        .checked_sub(crop.x)
                        .and_then(|w| w.checked_sub(crop.width))
                        .ok_or("Invalid horizontal crop")?;
                    args.pair("-crop", format!("{}x{bottom}x{}x{right}", crop.y, crop.x));
                }
            }
            args.pair("-i", &self.sources[*index].path);
        }
        let subtitle_source = &self.sources[self.routing.subtitle];
        let subtitle_settings = &self.tracks[self.routing.subtitle].0;
        let mut external_inputs = BTreeMap::new();
        if options.include_subtitle {
            for stream in subtitle_source.tracks(Kind::Subtitle) {
                if let (Some(path), Some(track)) =
                    (&stream.external, subtitle_settings.get(&stream.index))
                    && track.enabled
                {
                    let input = input_ids.len() + external_inputs.len();
                    external_inputs.insert(stream.index, input);
                    args.pair("-i", path);
                }
            }
        }
        let source = &self.sources[primary];
        let video = source.video();
        let mut mapped = 0;
        if metadata_only {
            // The single original input keeps its stream order, attachments and data streams.
            args.pair("-map", "0").pair("-c", "copy");
            for stream in &source.streams {
                let remove = match stream.kind {
                    Kind::Audio => !options.include_audio,
                    Kind::Subtitle => !options.include_subtitle,
                    _ => false,
                } || self.tracks[primary]
                    .0
                    .get(&stream.index)
                    .is_some_and(|track| !track.enabled);
                if remove && stream.external.is_none() && !stream.synthetic_caption {
                    args.pair("-map", format!("-0:{}", stream.index));
                }
            }
            mapped = source
                .streams
                .iter()
                .filter(|stream| {
                    stream.external.is_none()
                        && !stream.synthetic_caption
                        && match stream.kind {
                            Kind::Audio => options.include_audio,
                            Kind::Subtitle => options.include_subtitle,
                            _ => true,
                        }
                        && self.tracks[primary]
                            .0
                            .get(&stream.index)
                            .is_none_or(|track| track.enabled)
                })
                .count();
        }
        if let Some(video) = video {
            if !metadata_only {
                mapped += 1;
                args.pair("-map", format!("0:{}", video.index));
                if options.encode_video {
                    video_arguments(&mut args, options, ini, source, video, decoder.is_some())?;
                } else {
                    args.pair("-c:v:0", "copy");
                }
            }
            for (out, stream) in source
                .streams
                .iter()
                .filter(|s| s.kind == Kind::Video && (metadata_only || s.index == video.index))
                .enumerate()
            {
                if !stream.flag("attached_pic")
                    && let Some(track) = self.tracks[primary].0.get(&stream.index)
                {
                    metadata(&mut args, Kind::Video, out, track);
                }
            }
        }
        if !metadata_only
            && options.preset == "Music Video"
            && options.format != "webm"
            && ini.flag("Music Video Workflow", "copy_attached_cover_art")?
        {
            for (index, art) in source
                .streams
                .iter()
                .filter(|stream| stream.flag("attached_pic"))
                .enumerate()
            {
                let output_index = index + usize::from(video.is_some());
                args.pair("-map", format!("0:{}", art.index))
                    .pair(format!("-c:v:{output_index}"), "copy")
                    .pair(format!("-disposition:v:{output_index}"), "attached_pic");
            }
        }
        if options.include_audio {
            let audio_source = &self.sources[self.routing.audio];
            let mut output_index = 0;
            for stream in audio_source.tracks(Kind::Audio) {
                let Some(track) = self.tracks[self.routing.audio].0.get(&stream.index) else {
                    continue;
                };
                let keep = options.keep_surround
                    && stream.channels > 2
                    && options.encode_audio
                    && !metadata_only;
                if track.enabled {
                    if !metadata_only {
                        mapped += 1;
                        args.pair(
                            "-map",
                            format!("{}:{}", input_of(self.routing.audio), stream.index),
                        );
                        audio_arguments(
                            &mut args,
                            ini,
                            options,
                            stream,
                            track,
                            output_index,
                            false,
                            keep,
                            video.is_none(),
                            fdk,
                        )?;
                    }
                    metadata(&mut args, Kind::Audio, output_index, track);
                    output_index += 1;
                }
                if keep
                    && let Some(stereo) = &track.stereo
                    && stereo.enabled
                {
                    mapped += 1;
                    args.pair(
                        "-map",
                        format!("{}:{}", input_of(self.routing.audio), stream.index),
                    );
                    audio_arguments(
                        &mut args,
                        ini,
                        options,
                        stream,
                        stereo,
                        output_index,
                        true,
                        false,
                        false,
                        fdk,
                    )?;
                    metadata(&mut args, Kind::Audio, output_index, stereo);
                    output_index += 1;
                }
            }
        }
        let mut captions = None;
        if options.include_subtitle {
            let mut output_index = 0;
            let mut subtitle_tracks: Vec<_> = subtitle_source.tracks(Kind::Subtitle).collect();
            if metadata_only {
                subtitle_tracks.sort_by_key(|stream| stream.external.is_some());
            }
            for stream in subtitle_tracks {
                let Some(track) = subtitle_settings.get(&stream.index) else {
                    continue;
                };
                if !track.enabled {
                    continue;
                }
                if stream.synthetic_caption
                    || matches!(stream.codec.as_str(), "eia_608" | "eia_708") && !metadata_only
                {
                    if options.encode_subtitle
                        && options.captions
                        && !metadata_only
                        && captions.is_none()
                    {
                        captions = Some(Caption {
                            embedded_video: subtitle_source
                                .video()
                                .filter(|_| {
                                    stream.synthetic_caption
                                        && subtitle_source.format.split(',').any(|f| f == "mp4")
                                })
                                .map(|v| v.index),
                            input: subtitle_source.path.clone(),
                            codec: subtitle_codec(options, stream, track).to_owned(),
                            track: track.clone(),
                        });
                    }
                    continue;
                }
                let codec = if metadata_only {
                    "copy"
                } else {
                    subtitle_codec(options, stream, track)
                };
                if !metadata_only && codec == "skip" {
                    continue;
                }
                if !metadata_only || stream.external.is_some() {
                    mapped += 1;
                    let mapping = external_inputs.get(&stream.index).map_or_else(
                        || format!("{}:{}", input_of(self.routing.subtitle), stream.index),
                        |input| format!("{input}:0"),
                    );
                    args.pair("-map", mapping)
                        .pair(format!("-c:s:{output_index}"), codec);
                }
                metadata(&mut args, Kind::Subtitle, output_index, track);
                output_index += 1;
            }
        }
        if mapped == 0 {
            return Err("Select at least one compatible output stream".into());
        }
        args.pair(
            "-map_metadata",
            if options.strip_metadata { "-1" } else { "0" },
        );
        if options.strip_metadata {
            args.pair("-map_chapters", "-1");
        }
        if options.format == "mp4" && !metadata_only {
            args.pair("-movflags", "+faststart");
        }
        Ok((args.0, captions))
    }
}

#[derive(Default)]
struct Arguments(Vec<OsString>);

impl Arguments {
    fn pair(&mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> &mut Self {
        self.0.extend([key.into(), value.into()]);
        self
    }
}

fn metadata(args: &mut Arguments, kind: Kind, index: usize, track: &Track) {
    let stream = format!("{}:{index}", kind.specifier());
    let flags = [
        ("default", track.default),
        ("forced", track.forced),
        ("hearing_impaired", track.hearing_impaired),
    ]
    .into_iter()
    .filter_map(|(name, flag)| flag.then_some(name))
    .collect::<Vec<_>>()
    .join("+");
    args.pair(
        format!("-metadata:s:{stream}"),
        format!("language={}", track.language.trim()),
    )
    .pair(
        format!("-disposition:{stream}"),
        if flags.is_empty() { "0" } else { &flags },
    );
}

fn subtitle_codec<'a>(options: &Options, stream: &Stream, track: &'a Track) -> &'a str {
    if options.format == "mp4" {
        if !matches!(
            stream.codec.as_str(),
            "subrip" | "srt" | "webvtt" | "mov_text" | "text" | "eia_608" | "eia_708"
        ) {
            return "skip";
        }
        if !options.encode_subtitle && stream.codec != "mov_text" {
            return "skip";
        }
        return if stream.codec == "mov_text" && !options.encode_subtitle {
            "copy"
        } else {
            "mov_text"
        };
    }
    if options.format == "webm" {
        return if options.encode_subtitle && stream.text_subtitle() {
            "webvtt"
        } else if stream.codec == "webvtt" {
            "copy"
        } else {
            "skip"
        };
    }
    if options.encode_subtitle && stream.text_subtitle() {
        if matches!(track.codec.as_str(), "subrip" | "webvtt" | "ass") {
            return &track.codec;
        }
        if matches!(stream.codec.as_str(), "mov_text" | "eia_608" | "eia_708") {
            return "subrip";
        }
    }
    "copy"
}

fn video_arguments(
    args: &mut Arguments,
    options: &Options,
    ini: &Ini,
    source: &Source,
    video: &Stream,
    cuda: bool,
) -> Result<()> {
    let pixel_format = if options.main10 {
        "yuv420p10le"
    } else {
        "yuv420p"
    };
    let family = encoder_family(&options.encoder);
    args.pair("-c:v:0", &options.encoder);
    if !cuda {
        args.pair(
            "-pix_fmt:v:0",
            if family == "nvenc" && options.main10 {
                "p010le"
            } else {
                pixel_format
            },
        );
    }
    let speed = options.speed.clamp(1, 7);
    match family {
        "nvenc" => {
            args.pair("-preset", format!("p{speed}"))
                .pair("-rc", "vbr")
                .pair("-cq", options.quality.to_string());
            if !options.tune.is_empty() {
                args.pair("-tune", &options.tune);
            }
        }
        "qsv" => {
            args.pair(
                "-preset",
                [
                    "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
                ][speed as usize - 1],
            )
            .pair("-global_quality", options.quality.to_string());
        }
        "amf" => {
            args.pair("-rc", "cqp")
                .pair("-qp_i", options.quality.to_string())
                .pair("-qp_p", options.quality.to_string());
            if !options.tune.is_empty() {
                args.pair("-quality", &options.tune);
            }
        }
        "videotoolbox" => {
            args.pair("-q:v", (100 - options.quality.min(100)).to_string());
        }
        _ => {
            let preset = if options.codec == "AV1" {
                (12 - speed).to_string()
            } else {
                [
                    "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
                ][speed as usize - 1]
                    .to_owned()
            };
            args.pair("-preset", preset)
                .pair("-crf", options.quality.to_string());
        }
    }
    if options.codec == "HEVC" && options.main10 {
        args.pair("-profile:v:0", "main10");
    }
    if options.codec == "H.264" && options.high {
        args.pair("-profile:v:0", "high");
    }
    if options.codec == "HEVC" && options.format == "mp4" {
        args.pair("-tag:v:0", "hvc1");
    }
    args.pair("-b:v", format!("{}k", options.bitrate));
    if options.bitrate_control && options.max_rate > 0 {
        args.pair("-maxrate", format!("{}k", options.max_rate))
            .pair("-bufsize", format!("{}k", options.buffer()));
    }
    advanced_arguments(args, options, family);
    if let Ok(rate) = options.frame_rate.parse::<f64>()
        && rate.is_finite()
        && rate > 0.0
        && video.fps().is_some_and(|source| source > rate + 0.01)
    {
        args.pair("-fps_mode:v:0", "cfr").pair(
            "-r:v:0",
            if (rate - 23.976).abs() < 0.0005 {
                "24000/1001"
            } else {
                &options.frame_rate
            },
        );
    }
    if options.frame_rate == "passthrough" {
        args.pair("-fps_mode:v:0", "passthrough");
    }
    let mut filters = Vec::new();
    let scale = options.resolution != "-2:-2";
    if scale && !config::dimensions(&options.resolution) {
        return Err("Invalid output dimensions".into());
    }
    const DV_PARAMS: &str =
        "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";
    let tone_map = options.tone_map && video.hdr();
    if cuda {
        let format = if options.main10 { "p010le" } else { "nv12" };
        if tone_map {
            if scale {
                filters.push(format!("scale_cuda={}", options.resolution));
            }
            if video.dolby_vision() {
                filters.push(DV_PARAMS.into());
            }
            filters.push(
                ini.required("Video Filters", "cuda_tonemap")?
                    .replace("{format}", format),
            );
        } else {
            // Release CUVID surfaces before NVENC lookahead queues the frames.
            let size = if scale { &options.resolution } else { "iw:ih" };
            filters.push(format!("scale_cuda={size}:format={format}:passthrough=0"));
        }
    } else {
        if options.crop
            && let Some(crop) = source.crop
        {
            filters.push(format!("crop={crop}"));
        }
        if scale {
            filters.push(format!("scale={}", options.resolution));
        }
        if tone_map {
            if video.dolby_vision() {
                filters.push(DV_PARAMS.into());
            }
            filters.push(
                ini.required("Video Filters", "hdr_to_sdr")?
                    .replace("{format}", pixel_format),
            );
        }
    }
    if tone_map {
        args.pair("-color_trc", "bt709")
            .pair("-color_primaries", "bt709")
            .pair("-colorspace", "bt709");
    } else {
        for (flag, value) in [
            ("-color_trc", &video.color_transfer),
            ("-color_primaries", &video.color_primaries),
            ("-colorspace", &video.color_space),
        ] {
            if !value.is_empty() && value != "unknown" {
                args.pair(flag, value);
            }
        }
    }
    if !filters.is_empty() {
        args.pair("-filter:v:0", filters.join(","));
    }
    Ok(())
}

fn advanced_arguments(args: &mut Arguments, options: &Options, family: &str) {
    let get = |key: &str| options.advanced.get(key).map(String::as_str);
    let flag = |key| get(key).and_then(config::boolean).unwrap_or(false);
    let number = |key| {
        get(key)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let aq = number("spatial_aq");
    let b_frames = if flag("b_frames") {
        if options.codec == "HEVC" && family == "nvenc" {
            "5"
        } else {
            "4"
        }
    } else {
        "0"
    };
    if family == "nvenc" {
        args.pair("-multipass", number("multipass").to_string());
        if options.codec != "AV1" {
            args.pair("-bf", b_frames);
        }
        args.pair("-b_ref_mode", get("b_ref_mode").unwrap_or("disabled"))
            .pair("-b_adapt", u8::from(flag("adaptive_b_frames")).to_string())
            .pair(
                "-no-scenecut",
                u8::from(!flag("scene_cut_detection")).to_string(),
            )
            .pair("-rc-lookahead", number("rc_lookahead").to_string())
            .pair("-nonref_p", u8::from(flag("non_reference_p")).to_string())
            .pair("-spatial-aq", u8::from(aq > 0).to_string())
            .pair("-temporal-aq", u8::from(flag("temporal_aq")).to_string());
        if aq > 0 {
            args.pair("-aq-strength", aq.to_string());
        }
    } else if family == "qsv" {
        if options.codec != "AV1" {
            args.pair("-bf", b_frames);
        }
        args.pair(
            "-adaptive_b",
            u8::from(flag("adaptive_b_frames")).to_string(),
        )
        .pair(
            "-adaptive_i",
            u8::from(flag("scene_cut_detection")).to_string(),
        );
        if number("rc_lookahead") > 0 {
            args.pair("-look_ahead_depth", number("rc_lookahead").to_string());
        }
    } else if options.encoder == "libx265" {
        args.pair("-x265-params", format!("bframes={b_frames}:b-adapt={}:scenecut={}:rc-lookahead={}:aq-mode={}:aq-strength={:.1}",
            u8::from(flag("adaptive_b_frames")), if flag("scene_cut_detection") { 40 } else { 0 },
            number("rc_lookahead").max(b_frames.parse::<u32>().unwrap() + 1), if aq > 0 { 2 } else { 0 }, f64::from(aq) / 5.0));
    } else if options.encoder == "libx264" {
        args.pair("-bf", b_frames)
            .pair(
                "-sc_threshold",
                if flag("scene_cut_detection") {
                    "40"
                } else {
                    "0"
                },
            )
            .pair("-rc-lookahead", number("rc_lookahead").to_string())
            .pair("-aq-mode", if aq > 0 { "variance" } else { "none" });
        if aq > 0 {
            args.pair("-aq-strength", format!("{:.1}", f64::from(aq) / 10.0));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn audio_arguments(
    args: &mut Arguments,
    ini: &Ini,
    options: &Options,
    stream: &Stream,
    track: &Track,
    index: usize,
    stereo: bool,
    keep: bool,
    audio_only: bool,
    fdk: bool,
) -> Result<()> {
    let downmix = stereo || (stream.channels > 2 && options.downmix && !keep);
    let multichannel = stream.channels > 2 && !downmix && (keep || audio_only);
    let codec = if !options.encode_audio || track.codec == "copy" || options.format == "source" {
        "copy"
    } else if matches!(options.format.as_str(), "webm" | "opus") {
        "libopus"
    } else if options.format == "m4a" || multichannel || track.codec != "libopus" {
        if !fdk {
            return Err("AAC encoding requires an FFmpeg build with libfdk_aac support".into());
        }
        "libfdk_aac"
    } else {
        "libopus"
    };
    args.pair(format!("-c:a:{index}"), codec);
    if codec == "copy" {
        return Ok(());
    }
    let mut bitrate = rate(&track.bitrate)?;
    if multichannel && codec != "libopus" {
        bitrate = bitrate.saturating_mul(stream.channels) / 2;
    }
    if options.format == "webm" || options.format == "opus" {
        bitrate = bitrate.min(256);
    }
    args.pair(format!("-b:a:{index}"), format!("{bitrate}k"));
    let mut filters = Vec::new();
    let lossless = stream.codec.starts_with("pcm_")
        || [
            "flac", "alac", "wavpack", "ape", "tta", "tak", "truehd", "mlp",
        ]
        .contains(&stream.codec.as_str());
    filters.push(
        ini.required("Audio Filters", "timestamp_resample")?
            .replace(
                "{rate_prefix}",
                if options.resample && audio_only && lossless {
                    "48000:"
                } else {
                    ""
                },
            ),
    );
    if downmix {
        let name = match stream.channels {
            8 => "downmix_7_1",
            6 => "downmix_5_1",
            _ => "downmix_surround",
        };
        filters.push(ini.required("Audio Filters", name)?.to_owned());
        if options.compress {
            filters.push(ini.required("Audio Filters", "compressor")?.to_owned());
            filters.push(ini.required("Audio Filters", "peak_limiter")?.to_owned());
        }
        args.pair(format!("-ac:a:{index}"), "2");
    }
    args.pair(format!("-filter:a:{index}"), filters.join(","));
    Ok(())
}

fn smart_stem(path: &Path) -> String {
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    if let Some(episode) = media::episode(&name) {
        let title = media::path_segment(&episode.title);
        format!("{title} S{:02}E{:02}", episode.season, episode.episode)
    } else {
        media::movie(&name).0
    }
}

pub enum Event {
    Progress(f32),
    Throughput(f64),
    Bitrate(String),
    Message(String),
    Detail(String),
}

pub fn run(
    job: &Job,
    ffmpeg: &Path,
    rsgain: Option<&Path>,
    ccextractor: Option<&Path>,
    cancel: &AtomicBool,
    send: impl Fn(Event),
) -> Result<()> {
    let parent = job.output.parent().ok_or("Missing output folder")?;
    fs::create_dir_all(parent)?;
    let directory = tempfile::Builder::new()
        .prefix(".ea-media-")
        .tempdir_in(parent)?;
    let staging = directory
        .path()
        .join(job.output.file_name().ok_or("Missing output filename")?);
    let mut args = job.args.clone();
    let caption_dir;
    let mut extracted = None;
    if let Some(caption) = &job.captions
        && let Some(extractor) = ccextractor
    {
        caption_dir = tempfile::Builder::new().prefix("ea-cc-").tempdir()?;
        let srt = caption_dir.path().join("captions.srt");
        let mut source = caption.input.clone();
        if cfg!(windows) && caption.embedded_video.is_none() && !source.to_string_lossy().is_ascii()
        {
            let staged = caption_dir
                .path()
                .join("input")
                .with_extension(source.extension().unwrap_or_default());
            match fs::hard_link(&source, &staged) {
                Ok(()) => {}
                Err(_) => {
                    fs::copy(&source, &staged)?;
                }
            }
            source = staged;
        }
        // Avoid CCExtractor's MP4 demuxer for captions carried in video SEI.
        if let Some(index) = caption.embedded_video {
            let ts = caption_dir.path().join("captions.ts");
            let mut remux = command(ffmpeg);
            remux
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(&source)
                .args(["-map", &format!("0:{index}"), "-c", "copy", "-f", "mpegts"])
                .arg(&ts);
            run_process(&mut remux, "ffmpeg", cancel, &send, None, None)?;
            source = ts;
        }
        let mut cmd = command(extractor);
        cmd.args(["-out=srt", "-utf8", "-o"]).arg(&srt).arg(&source);
        if run_process(&mut cmd, "ccextractor", cancel, &send, None, None).is_ok()
            && srt.metadata().is_ok_and(|file| file.len() > 0)
        {
            add_caption(&mut args, &srt, caption);
            extracted = Some((srt, caption));
        } else {
            send(Event::Message(
                "Closed captions could not be extracted".into(),
            ));
        }
    }
    let encode = |args: &[OsString]| {
        let mut cmd = command(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "level+info",
            "-nostdin",
            "-y",
            "-progress",
            "pipe:1",
            "-nostats",
        ])
        .args(args)
        .arg(&staging);
        run_process(&mut cmd, "ffmpeg", cancel, &send, job.duration, job.fps)
    };
    if let Err(error) = encode(&args) {
        if let Some(fallback) = &job.fallback
            && !cancel.load(Ordering::Relaxed)
        {
            send(Event::Message(format!(
                "Hardware decode failed. Retrying with software decode. {error}"
            )));
            let mut fallback = fallback.clone();
            if let Some((srt, caption)) = extracted {
                add_caption(&mut fallback, &srt, caption);
            }
            encode(&fallback)?;
        } else {
            return Err(error);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if job.normalize
        && let Some(rsgain) = rsgain
    {
        let mut cmd = command(rsgain);
        cmd.args(["custom", "-s", "i"]).arg(&staging);
        run_process(&mut cmd, "rsgain", cancel, &send, None, None)?;
    }
    if job.replace {
        let backup = directory
            .path()
            .join("original")
            .with_extension(job.source.extension().unwrap_or_default());
        fs::rename(&job.source, &backup)?;
        if let Err(error) = fs::rename(&staging, &job.source) {
            if fs::rename(&backup, &job.source).is_err() {
                let backup_folder = directory.keep();
                return Err(
                    format!("{error}. Original file is in {}", backup_folder.display()).into(),
                );
            }
            return Err(error.into());
        }
    } else {
        // Commit without overwriting a file created after the queue was prepared.
        tempfile::TempPath::try_from_path(&staging)?.persist_noclobber(&job.output)?;
    }
    if let Some(lyrics) = &job.lyrics {
        let output = job.output.with_extension("lrc");
        if !output.exists() {
            fs::copy(lyrics, output)?;
        }
    }
    send(Event::Progress(1.0));
    Ok(())
}

fn add_caption(args: &mut Vec<OsString>, path: &Path, caption: &Caption) {
    let input = args.iter().filter(|arg| *arg == "-i").count();
    let position = args
        .iter()
        .rposition(|arg| arg == "-i")
        .map_or(0, |i| i + 2);
    let subtitle = args
        .iter()
        .filter(|arg| arg.to_str().is_some_and(|arg| arg.starts_with("-c:s:")))
        .count();
    args.splice(
        position..position,
        [OsString::from("-i"), path.as_os_str().to_owned()],
    );
    let mut arguments = Arguments(std::mem::take(args));
    arguments
        .pair("-map", format!("{input}:0"))
        .pair(format!("-c:s:{subtitle}"), &caption.codec);
    metadata(&mut arguments, Kind::Subtitle, subtitle, &caption.track);
    *args = arguments.0;
}

fn run_process(
    command: &mut std::process::Command,
    tool: &str,
    cancel: &AtomicBool,
    send: &impl Fn(Event),
    duration: Option<f64>,
    fps: Option<f64>,
) -> Result<()> {
    use std::time::Instant;
    send(Event::Detail(format!(
        "Executable: {}",
        command.get_program().to_string_lossy()
    )));
    send(Event::Message(format_command(
        format!("<{tool}>"),
        command.get_args(),
    )));
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (tx, rx) = mpsc::channel();
    let pipe = |send: mpsc::Sender<(bool, String)>, stdout, pipe: Box<dyn std::io::Read + Send>| {
        thread::spawn(move || {
            for line in BufReader::new(pipe)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if send.send((stdout, line)).is_err() {
                    break;
                }
            }
        })
    };
    let out = pipe(tx.clone(), true, Box::new(child.stdout.take().unwrap()));
    let err = pipe(tx, false, Box::new(child.stderr.take().unwrap()));
    let start = Instant::now();
    let mut progress = 0.0_f32;
    let mut frame = None;
    let mut speed = None;
    let mut time = None;
    let mut last_error = String::new();
    let mut handle = |stdout: bool, line: String| {
        if let Some((key, value)) = line.split_once('=')
            && stdout
            && tool == "ffmpeg"
        {
            let number = || {
                value
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value > 0.0)
            };
            match key {
                "out_time_us" => time = number().map(|value| value / 1e6),
                "frame" => frame = number(),
                "fps" => {
                    speed = number();
                    if let Some(speed) = speed {
                        send(Event::Throughput(speed));
                    }
                }
                "bitrate" if value.trim() != "N/A" => send(Event::Bitrate(value.trim().to_owned())),
                "progress" => {
                    let estimate = time
                        .or_else(|| frame.zip(fps).map(|(frame, fps)| frame / fps))
                        .or_else(|| {
                            speed
                                .zip(fps)
                                .map(|(speed, fps)| speed * start.elapsed().as_secs_f64() / fps)
                        });
                    if let (Some(estimate), Some(duration)) = (estimate, duration) {
                        progress = progress.max((estimate / duration).clamp(0.0, 0.99) as f32);
                        send(Event::Progress(progress));
                    }
                }
                _ => {}
            }
        } else if diagnostic(tool, stdout, &line) {
            if !stdout {
                last_error.clone_from(&line);
            }
            send(Event::Message(line));
        } else if !stdout || tool != "ffmpeg" {
            send(Event::Detail(line));
        }
    };
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Cancelled".into());
        }
        if let Ok((stdout, line)) = rx.recv_timeout(Duration::from_millis(40)) {
            handle(stdout, line);
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
    };
    let _ = out.join();
    let _ = err.join();
    for (stdout, line) in rx {
        handle(stdout, line);
    }
    if status.success() {
        Ok(())
    } else {
        Err(format!("<{tool}>: {status} {last_error}").into())
    }
}

fn diagnostic(tool: &str, stdout: bool, line: &str) -> bool {
    if tool == "ffmpeg" {
        return !stdout
            && ["[warning]", "[error]", "[fatal]", "[panic]"]
                .iter()
                .any(|level| line.contains(level));
    }
    let lower = line.to_ascii_lowercase();
    ["error", "warn", "failed", "fatal", "cannot", "unable to"]
        .iter()
        .any(|word| lower.contains(word))
}

pub fn display_command(ffmpeg: &Path, args: &[OsString], output: &Path) -> String {
    format_command(
        quote(ffmpeg.as_os_str()),
        args.iter()
            .map(OsString::as_os_str)
            .chain([output.as_os_str()]),
    )
}

fn quote(arg: &OsStr) -> String {
    let value = arg.to_string_lossy();
    if value.is_empty()
        || value
            .chars()
            .any(|c| !c.is_alphanumeric() && !"-_./:\\=@+,".contains(c))
    {
        if cfg!(windows) {
            format!("'{}'", value.replace('\'', "''"))
        } else {
            format!("'{}'", value.replace('\'', "'\\''"))
        }
    } else {
        value.into_owned()
    }
}

fn format_command<'a>(executable: String, args: impl Iterator<Item = &'a OsStr>) -> String {
    let executable = if cfg!(windows) && executable.starts_with('\'') {
        format!("& {executable}")
    } else {
        executable
    };
    std::iter::once(executable)
        .chain(args.map(quote))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        media::{Scan, probe},
        process::capture,
    };

    #[test]
    #[ignore = "optional EA_DV_SAMPLE with Jellyfin FFmpeg and NVIDIA hardware"]
    fn dolby_vision_sample() {
        let Some(path) = std::env::var_os("EA_DV_SAMPLE") else {
            return;
        };
        let ffmpeg = PathBuf::from(std::env::var_os("EA_FFMPEG_PATH").unwrap());
        let ffprobe = PathBuf::from(std::env::var_os("EA_FFPROBE_PATH").unwrap());
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let caps = crate::runtime::detect(&ini, &ffmpeg).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let scan = Scan {
            ffmpeg: &ffmpeg,
            ffprobe: &ffprobe,
            samples: ini.number("Video Filters", "auto_crop_samples").unwrap(),
            frames: ini.number("Video Filters", "auto_crop_frames").unwrap(),
            cuda_decoders: &caps.cuvid,
        };
        let sources = scan
            .run(&[path.into()], false, false, |_, _| {})
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        let video = sources[0].video().unwrap();
        assert!(video.dolby_vision());
        let options =
            Options::preset(&ini, &presets, "Streaming", Some(video), &caps.encoders).unwrap();
        let tracks = TrackSettings::new(&sources[0], &options);
        let mut job = Inputs {
            sources: &sources,
            tracks: &[tracks],
            routing: Routing::single(0),
            options: &options,
        }
        .job(&ini, dir.path(), false, false, &caps.cuvid, caps.fdk)
        .unwrap();
        assert!(job.fallback.take().is_some());
        job.args
            .splice(0..0, [OsString::from("-ss"), OsString::from("120")]);
        job.args
            .extend([OsString::from("-t"), OsString::from("20")]);
        job.duration = Some(20.0);
        let start = std::time::Instant::now();
        crate::queue::Schedule {
            jobs: std::slice::from_ref(&job),
            cancel: &[std::sync::Arc::new(AtomicBool::new(false))],
            logs: dir.path(),
            ffmpeg: &ffmpeg,
            gain: None,
            captions: None,
            simultaneous: false,
            metadata_jobs: 1,
            minimum_fps: 0.0,
        }
        .run(|event| match event {
            crate::queue::Update::Progress(_, Event::Message(msg)) => println!("{msg}"),
            crate::queue::Update::Finished(_, result) => result.unwrap(),
            _ => (),
        });
        let elapsed = start.elapsed().as_secs_f64();
        let output = probe(&ffprobe, &job.output).unwrap();
        let result = output.video().unwrap();
        println!(
            "{}x{} {} {:?} fps, {} seconds converted in {elapsed:.2}s",
            result.width,
            result.height,
            result.color_transfer,
            result.fps(),
            output.duration.unwrap()
        );
        assert_eq!(result.color_transfer, "bt709");
        assert!(!result.hdr());
        assert_eq!(result.fps(), video.fps());
        let log = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|item| {
                item.file_name()
                    .to_string_lossy()
                    .starts_with("conversion-")
            })
            .unwrap();
        let contents = fs::read_to_string(log.path()).unwrap();
        for key in [
            "tonemap_cuda",
            "setparams",
            "hevc_cuvid",
            "hevc_nvenc",
            "Stream mapping:",
            "Completed",
        ] {
            assert!(contents.contains(key), "{key}");
        }
    }

    #[test]
    #[ignore = "requires EA_FFMPEG_PATH and EA_FFPROBE_PATH pointing to Jellyfin with NVIDIA hardware"]
    fn nvidia_conversion_uses_cuda_crop_tonemapping_and_fdk() {
        let ffmpeg = PathBuf::from(std::env::var_os("EA_FFMPEG_PATH").unwrap());
        let ffprobe = PathBuf::from(std::env::var_os("EA_FFPROBE_PATH").unwrap());
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let caps = crate::runtime::detect(&ini, &ffmpeg).unwrap();
        assert!(caps.fdk && caps.cuvid.iter().any(|id| id == "hevc_cuvid"));
        let dir = tempfile::tempdir().unwrap();
        for hdr in [false, true] {
            let path = dir.path().join(if hdr { "hdr.mp4" } else { "sdr.mkv" });
            let mut cmd = command(&ffmpeg);
            cmd.args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                if hdr { "testsrc2=size=1280x800:rate=30:duration=2,format=yuv420p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc" } else { "testsrc2=size=1280x800:rate=30:duration=2" },
                "-f",
                "lavfi",
                "-i",
                "anullsrc=d=2",
                "-c:v",
                "hevc_nvenc",
                "-c:a",
                "libfdk_aac",
            ]);
            if hdr {
                cmd.args([
                    "-pix_fmt",
                    "p010le",
                    "-color_trc",
                    "smpte2084",
                    "-color_primaries",
                    "bt2020",
                    "-colorspace",
                    "bt2020nc",
                ]);
            }
            let result = capture(cmd.arg(&path), Duration::from_secs(30)).unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let mut source = probe(&ffprobe, &path).unwrap();
            assert_eq!(source.video().unwrap().hdr(), hdr);
            source.crop = Some(media::Crop {
                x: 0,
                y: 32,
                width: 1280,
                height: 720,
            });
            let mut options =
                Options::preset(&ini, &presets, "Streaming", source.video(), &caps.encoders)
                    .unwrap();
            options.audio_codec = "libfdk_aac".into();
            options.resolution = if hdr { "960:-2" } else { "-2:-2" }.into();
            let tracks = TrackSettings::new(&source, &options);
            let mut job = Inputs {
                sources: &[source],
                tracks: &[tracks],
                routing: Routing::single(0),
                options: &options,
            }
            .job(&ini, dir.path(), false, false, &caps.cuvid, caps.fdk)
            .unwrap();
            assert!(job.fallback.take().is_some());
            println!("{}", display_command(&ffmpeg, &job.args, &job.output));
            run(&job, &ffmpeg, None, None, &AtomicBool::new(false), |e| {
                if let Event::Message(line) = e {
                    println!("{line}")
                }
            })
            .unwrap();
            let output = probe(&ffprobe, &job.output).unwrap();
            let video = output.video().unwrap();
            assert_eq!(video.height, if hdr { 540 } else { 720 });
            assert!(!video.hdr());
            assert_eq!(video.fps(), Some(30.0));
            assert_eq!(output.tracks(Kind::Audio).next().unwrap().codec, "aac");
        }
    }

    #[test]
    fn cover_first_job_targets_the_movie() {
        let art=serde_json::from_value(serde_json::json!({"index":0,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}})).unwrap();
        let movie=serde_json::from_value(serde_json::json!({"index":1,"codec_type":"video","codec_name":"hevc","width":3240,"height":2160})).unwrap();
        let job = cover_job(source("music.mp4", vec![art, movie]), Path::new("out"));
        assert!(
            job.args
                .windows(2)
                .any(|p| p[0] == "-c:1" && p[1] == "hevc_cuvid")
        );
        for args in [&job.args, job.fallback.as_ref().unwrap()] {
            assert!(args.iter().any(|a| a == "-filter:v:0"));
            assert!(args.windows(2).any(|p| p[0] == "-c:v:1" && p[1] == "copy"));
            assert!(
                args.windows(2)
                    .any(|p| p[0] == "-c:v:0" && p[1] == "hevc_nvenc")
            );
        }
    }

    fn cover_job(src: Source, dir: &Path) -> Job {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let mut options = Options::preset(
            &ini,
            &presets,
            "Music Video",
            src.video(),
            &["hevc_nvenc".into()],
        )
        .unwrap();
        options.strip_metadata = false;
        for key in ["b_frames", "multipass"] {
            options.advanced.insert(key.into(), "0".into());
        }
        let tracks = TrackSettings::new(&src, &options);
        Inputs {
            sources: &[src],
            tracks: &[tracks],
            routing: Routing::single(0),
            options: &options,
        }
        .job(
            &ini,
            dir,
            false,
            false,
            &["hevc_cuvid".into(), "h264_cuvid".into()],
            true,
        )
        .unwrap()
    }

    #[test]
    #[ignore = "requires EA_COVER_SAMPLE (HEVC with JPEG cover and audio), Jellyfin tools and NVIDIA hardware"]
    fn cover_sample() {
        let ffmpeg = PathBuf::from(std::env::var_os("EA_FFMPEG_PATH").unwrap());
        let ffprobe = PathBuf::from(std::env::var_os("EA_FFPROBE_PATH").unwrap());
        let path = PathBuf::from(std::env::var_os("EA_COVER_SAMPLE").unwrap());
        for cuda in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let src = probe(&ffprobe, &path).unwrap();
            let duration = src.duration.unwrap();
            let mut job = cover_job(src, dir.path());
            let fallback = job.fallback.take().unwrap();
            if !cuda {
                job.args = fallback;
                job.args.extend([OsString::from("-t"), OsString::from("4")]);
            }
            println!("{}", display_command(&ffmpeg, &job.args, &job.output));
            run(&job, &ffmpeg, None, None, &AtomicBool::new(false), |e| {
                if let Event::Message(line) = e {
                    println!("{line}")
                }
            })
            .unwrap();
            let output = probe(&ffprobe, &job.output).unwrap();
            assert!(
                output
                    .streams
                    .iter()
                    .any(|s| s.flag("attached_pic") && s.codec == "mjpeg")
            );
            let video = output.video().unwrap();
            println!(
                "cuda={cuda} {}x{} {:?}s",
                video.width, video.height, output.duration
            );
            assert_eq!(video.codec, "hevc");
            assert!(output.tracks(Kind::Audio).next().is_some());
            if cuda {
                assert!((output.duration.unwrap() - duration).abs() < 0.5);
            }
        }
    }

    #[test]
    fn caption_mapping_keeps_art_and_video_separate() {
        for codec in ["eia_608", "eia_708"] {
            let video=serde_json::from_value(serde_json::json!({"index":0,"codec_type":"video","codec_name":"hevc","width":3840,"height":2160})).unwrap();
            let art=serde_json::from_value(serde_json::json!({"index":1,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}})).unwrap();
            let cc = serde_json::from_value(
                serde_json::json!({"index":2,"codec_type":"subtitle","codec_name":codec}),
            )
            .unwrap();
            let job = cover_job(source("cc.mp4", vec![video, art, cc]), Path::new("out"));
            let caption = job.captions.unwrap();
            assert!(caption.embedded_video.is_none());
            for mut args in [job.args, job.fallback.unwrap()] {
                add_caption(&mut args, Path::new("captions.srt"), &caption);
                for (key, value) in [
                    ("-i", "captions.srt"),
                    ("-map", "1:0"),
                    ("-c:s:0", "mov_text"),
                    ("-c:v:1", "copy"),
                ] {
                    assert!(args.windows(2).any(|p| p[0] == key && p[1] == value));
                }
            }
        }
    }

    #[test]
    #[ignore = "requires EA_CC_SAMPLE with embedded captions, EA_CC and NVIDIA Jellyfin tools"]
    fn embedded_caption_sample() {
        let tool = |key: &str| PathBuf::from(std::env::var_os(key).unwrap());
        let ffmpeg = tool("EA_FFMPEG_PATH");
        let ffprobe = tool("EA_FFPROBE_PATH");
        let src = probe(&ffprobe, &tool("EA_CC_SAMPLE")).unwrap();
        assert!(src.streams.iter().any(|s| s.synthetic_caption));
        let dir = tempfile::tempdir().unwrap();
        let mut job = cover_job(src, dir.path());
        assert!(job.captions.is_some());
        assert!(job.fallback.take().is_some());
        run(
            &job,
            &ffmpeg,
            None,
            Some(&tool("EA_CC")),
            &AtomicBool::new(false),
            |e| {
                if let Event::Message(line) = e {
                    println!("{line}")
                }
            },
        )
        .unwrap();
        let out = probe(&ffprobe, &job.output).unwrap();
        assert!(out.tracks(Kind::Subtitle).any(|s| s.codec == "mov_text"));
        let text = command(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&job.output)
            .args(["-map", "0:s:0", "-f", "srt", "-"])
            .output()
            .unwrap();
        assert!(text.status.success() && String::from_utf8_lossy(&text.stdout).contains("-->"));
    }

    #[test]
    fn conversion_logs_hide_the_program_path_and_skip_progress() {
        let mut cmd = command("private/ffmpeg");
        cmd.args(["-i", "my file.mp4"]);
        assert_eq!(
            format_command("<ffmpeg>".into(), cmd.get_args()),
            "<ffmpeg> -i 'my file.mp4'"
        );
        assert!(!diagnostic("ffmpeg", true, "frame=42"));
        assert!(diagnostic("ffmpeg", false, "[error] Invalid data found"));
        assert!(!diagnostic("rsgain", true, "Scanning audio"));
        assert!(diagnostic("ccextractor", true, "Warning: damaged captions"));
    }

    #[test]
    fn aac_uses_fdk_and_resampling_is_limited_to_audio_only() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let mut options = Options::preset(&ini, &presets, "Regular", None, &[]).unwrap();
        options.format = "mka".into();
        options.resample = true;
        options.encode_audio = true;
        let stream: Stream = serde_json::from_value(serde_json::json!({
            "index": 0, "codec_type": "audio", "codec_name": "flac", "channels": 2,
        }))
        .unwrap();
        let track = Track::from_stream(&stream, "libfdk_aac", &options.audio_bitrate);
        for audio_only in [false, true] {
            let mut args = Arguments::default();
            audio_arguments(
                &mut args, &ini, &options, &stream, &track, 0, false, false, audio_only, true,
            )
            .unwrap();
            assert!(
                args.0
                    .windows(2)
                    .any(|pair| pair[0] == "-c:a:0" && pair[1] == "libfdk_aac")
            );
            let filter = args
                .0
                .windows(2)
                .find(|pair| pair[0] == "-filter:a:0")
                .unwrap()[1]
                .to_string_lossy();
            assert_eq!(filter.contains("48000:"), audio_only);
        }
        assert!(
            audio_arguments(
                &mut Arguments::default(),
                &ini,
                &options,
                &stream,
                &track,
                0,
                false,
                false,
                true,
                false
            )
            .is_err()
        );
    }

    fn fixture(
        ffmpeg: &Path,
        folder: &Path,
        name: &str,
        content_height: u32,
        language: &str,
    ) -> PathBuf {
        let path = folder.join(name);
        let subtitle = folder.join("test.srt");
        fs::write(
            &subtitle,
            "1\n00:00:00,500 --> 00:00:02,000\nTest subtitle\n",
        )
        .unwrap();
        let input = format!("color=c=white:s=320x{content_height}:r=25:d=8");
        let result = capture(
            command(ffmpeg)
                .args([
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &input,
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=channel_layout=stereo:sample_rate=48000",
                    "-i",
                ])
                .arg(subtitle)
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-map",
                    "2:s",
                    "-t",
                    "8",
                    "-vf",
                    "pad=320:240:0:(oh-ih)/2",
                    "-c:v",
                    "mpeg4",
                    "-threads",
                    "2",
                    "-c:a",
                    "aac",
                    "-c:s",
                    "srt",
                    "-metadata:s:a:0",
                    &format!("language={language}"),
                    "-metadata:s:s:0",
                    &format!("language={language}"),
                ])
                .arg(&path),
            Duration::from_secs(20),
        )
        .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        path
    }

    #[test]
    #[ignore = "requires FFmpeg and FFprobe on PATH"]
    fn scans_one_episode_per_release_and_encodes_independent_remux_sources() {
        check_remux(Path::new("ffmpeg"), Path::new("ffprobe"));
    }

    pub(crate) fn check_remux(ffmpeg: &Path, ffprobe: &Path) {
        let directory = tempfile::tempdir().unwrap();
        let paths = [
            fixture(
                ffmpeg,
                directory.path(),
                "Crash.2.S02E01.1080p.VIKI.WEB-DL.H.264-N4B1L.mkv",
                160,
                "eng",
            ),
            fixture(
                ffmpeg,
                directory.path(),
                "Crash.2.S02E02.1080p.VIKI.WEB-DL.H.264-N4B1L.mkv",
                200,
                "kor",
            ),
            fixture(
                ffmpeg,
                directory.path(),
                "Dexter.Resurrection.S02E01.1080p.ATV.WEB-DL.H.264-FLUX.mkv",
                192,
                "spa",
            ),
        ];
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let scan = Scan {
            ffmpeg,
            ffprobe,
            samples: ini.number("Video Filters", "auto_crop_samples").unwrap(),
            frames: ini.number("Video Filters", "auto_crop_frames").unwrap(),
            cuda_decoders: &[],
        };
        let batch: Vec<_> = scan
            .run(&paths, false, true, |_, _| {})
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(batch[0].crop.unwrap().height, 160);
        assert_eq!(batch[0].crop, batch[1].crop);
        assert_eq!(batch[2].crop.unwrap().height, 192);
        assert!(
            batch
                .iter()
                .all(|file| file.preview.as_ref().is_some_and(|bytes| !bytes.is_empty()))
        );
        let pair: Vec<_> = scan
            .run(&paths[..2], false, false, |_, _| {})
            .into_iter()
            .map(Result::unwrap)
            .collect();
        assert_eq!(pair[1].crop.unwrap().height, 200);
        let mut options = Options::preset(&ini, &presets, "Regular", pair[1].video(), &[]).unwrap();
        options.format = "mkv".into();
        options.encode_audio = false;
        options.encode_subtitle = false;
        let tracks: Vec<_> = pair
            .iter()
            .map(|source| TrackSettings::new(source, &options))
            .collect();
        let mut routing = Routing::pair(&pair);
        routing.select(Kind::Video, 1);
        routing.select(Kind::Subtitle, 1);
        let job = Inputs {
            sources: &pair,
            tracks: &tracks,
            routing,
            options: &options,
        }
        .job(
            &ini,
            &directory.path().join("output"),
            false,
            false,
            &[],
            false,
        )
        .unwrap();
        assert!(
            job.args
                .windows(2)
                .any(|args| args[0] == "-map" && args[1] == "1:1")
        );
        assert!(
            job.args
                .windows(2)
                .any(|args| args[0] == "-filter:v:0" && args[1] == "crop=320:200:0:20")
        );
        let mut diagnostics = std::sync::Mutex::new(Vec::new());
        let result = run(&job, ffmpeg, None, None, &AtomicBool::new(false), |event| {
            if let Event::Message(message) = event {
                diagnostics.lock().unwrap().push(message);
            }
        });
        assert!(
            result.is_ok(),
            "{result:?}\n{}",
            diagnostics.get_mut().unwrap().join("\n")
        );
        let lines = diagnostics.get_mut().unwrap();
        assert!(lines[0].starts_with("<ffmpeg> -hide_banner -loglevel level+info "));
        assert!(!lines.iter().any(|line| line.starts_with("Input #")
            || line.starts_with("frame=")
            || line.contains("Stream mapping:")));
        let result = probe(ffprobe, &job.output).unwrap();
        assert_eq!(result.video().unwrap().height, 200);
        assert_eq!(result.tracks(Kind::Audio).next().unwrap().language(), "eng");
        assert_eq!(
            result.tracks(Kind::Subtitle).next().unwrap().language(),
            "kor"
        );
    }

    fn source(name: &str, streams: Vec<Stream>) -> Source {
        Source {
            path: name.into(),
            size: None,
            chapter_count: 0,
            duration: None,
            streams,
            format: "matroska".into(),
            crop: None,
            preview: None,
        }
    }

    #[test]
    fn flags_are_independent_per_kind_and_stereo_is_editable() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let mut options = Options::preset(&ini, &presets, "Regular", None, &[]).unwrap();
        options.keep_surround = true;
        let streams = ["video","video","audio","audio","subtitle","subtitle"].iter().enumerate().map(|(i,kind)| {
            serde_json::from_value(serde_json::json!({"index":i,"codec_type":kind,"channels":6,"disposition":{"default":1,"forced":1}})).unwrap()
        }).collect();
        let source = source("test.mkv", streams);
        let mut tracks = TrackSettings::new(&source, &options);
        assert!(tracks.0[&2].stereo.as_ref().unwrap().default);
        assert!(!tracks.0[&2].default);
        for i in [1, 3, 5] {
            let before = tracks.0[&i].clone();
            let mut after = before.clone();
            after.default = true;
            tracks.exclusive(&source, i, &before, &after);
            assert!(!tracks.0[&(i - 1)].default);
            assert!(tracks.0[&i].default);
            assert!(!tracks.0[&i].forced);
        }
        let stereo = tracks.0[&2].stereo.as_ref().unwrap();
        assert!(!stereo.default && stereo.forced);
        let before = tracks.0[&3].clone();
        let mut after = before.clone();
        after.forced = true;
        tracks.exclusive(&source, 3, &before, &after);
        assert!(!tracks.0[&2].stereo.as_ref().unwrap().forced);
        assert!(tracks.0[&3].default && tracks.0[&3].forced);
        assert!(tracks.0[&0].forced && tracks.0[&4].forced);
        let args = Inputs {
            sources: &[source],
            tracks: &[tracks],
            routing: Routing::single(0),
            options: &options,
        }
        .arguments(&ini, false, true, None)
        .unwrap()
        .0;
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-disposition:a:2" && pair[1] == "default+forced")
        );
    }

    #[test]
    fn streaming_tiers_respect_preset_controls() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        for height in [360, 720, 1080, 2160] {
            let video = serde_json::from_value(
                serde_json::json!({"index":0,"codec_type":"video","height":height}),
            )
            .unwrap();
            let o = Options::preset(
                &ini,
                &presets,
                "Streaming",
                Some(&video),
                &["hevc_nvenc".into(), "av1_nvenc".into()],
            )
            .unwrap();
            for key in ["b_frames", "multipass"] {
                assert_eq!(o.advanced[key], presets.required("Streaming", key).unwrap());
            }
            if height == 2160 {
                assert_eq!(
                    o.quality,
                    presets
                        .number::<u32>("Streaming", "quality_nvenc_4k")
                        .unwrap()
                );
                assert_eq!(
                    o.advanced["spatial_aq"],
                    presets.required("Streaming", "spatial_aq_4k").unwrap()
                );
            }
        }
    }

    #[test]
    fn downmix_compression_controls_both_filters() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let mut o = Options::preset(&ini, &presets, "Streaming", None, &[]).unwrap();
        o.downmix = true;
        o.encode_audio = true;
        for (channels, key) in [(6, "downmix_5_1"), (8, "downmix_7_1")] {
            let stream = serde_json::from_value(
                serde_json::json!({"index":1,"codec_type":"audio","channels":channels}),
            )
            .unwrap();
            let track = Track::from_stream(&stream, "libopus", &o.downmix_bitrate);
            for enabled in [false, true] {
                o.compress = enabled;
                let mut args = Arguments(vec![]);
                audio_arguments(
                    &mut args, &ini, &o, &stream, &track, 0, false, false, false, true,
                )
                .unwrap();
                let filter =
                    args.0.windows(2).find(|p| p[0] == "-filter:a:0").unwrap()[1].to_string_lossy();
                assert!(filter.contains(ini.required("Audio Filters", key).unwrap()));
                for effect in ["compressor", "peak_limiter"] {
                    assert_eq!(
                        filter.contains(ini.required("Audio Filters", effect).unwrap()),
                        enabled
                    );
                }
            }
        }
    }

    #[test]
    fn dolby_vision_uses_pq_before_configured_tonemap_and_decoder_crop() {
        let ini = Ini::parse(include_str!("../config.ini")).unwrap();
        let presets = Ini::parse(include_str!("../presets.ini")).unwrap();
        let video = serde_json::from_value(serde_json::json!({"index":0,"codec_type":"video","codec_name":"hevc","codec_tag_string":"dvh1","width":1920,"height":1080})).unwrap();
        let mut src = source("dv.mkv", vec![video]);
        src.crop = Some(media::Crop {
            width: 1800,
            height: 960,
            x: 20,
            y: 40,
        });
        let options = Options::preset(
            &ini,
            &presets,
            "Streaming",
            src.video(),
            &["hevc_nvenc".into()],
        )
        .unwrap();
        let tracks = TrackSettings::new(&src, &options);
        let job = Inputs {
            sources: &[src],
            tracks: &[tracks],
            routing: Routing::single(0),
            options: &options,
        }
        .job(
            &ini,
            Path::new("out"),
            false,
            false,
            &["hevc_cuvid".into()],
            true,
        )
        .unwrap();
        assert!(
            job.args
                .windows(2)
                .any(|a| a[0] == "-crop" && a[1] == "40x80x20x100")
        );
        for (args, key, format) in [
            (&job.args, "cuda_tonemap", "p010le"),
            (job.fallback.as_ref().unwrap(), "hdr_to_sdr", "yuv420p10le"),
        ] {
            let filter = args
                .windows(2)
                .find(|pair| pair[0] == "-filter:v:0")
                .unwrap()[1]
                .to_string_lossy();
            let tonemap = ini
                .required("Video Filters", key)
                .unwrap()
                .replace("{format}", format);
            assert!(filter.ends_with(&format!(
                "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc,{tonemap}"
            )));
            assert!(!filter.contains("hwdownload"));
            assert!(!args.iter().any(|arg| arg == "-r:v:0"));
        }
    }

    #[test]
    fn remux_chooses_available_video_from_b_with_audio_from_a() {
        let audio =
            serde_json::from_str(r#"{"index": 0, "codec_type": "audio", "language": "eng"}"#)
                .unwrap();
        let video = serde_json::from_str(
            r#"{"index": 0, "codec_type": "video", "width": 1920, "height": 1080}"#,
        )
        .unwrap();
        let subtitle = serde_json::from_str(r#"{"index": 1, "codec_type": "subtitle"}"#).unwrap();
        let sources = [
            source("a.m4a", vec![audio]),
            source("b.mkv", vec![video, subtitle]),
        ];
        assert_eq!(
            Routing::pair(&sources),
            Routing {
                video: 1,
                audio: 0,
                subtitle: 1
            }
        );
    }
}
