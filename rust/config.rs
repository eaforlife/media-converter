use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Section = BTreeMap<String, String>;
const BUNDLED_CONFIG: &str = include_str!("../config.ini");
const BUNDLED_PRESETS: &str = include_str!("../presets.ini");
pub const PERSONAL: &str = "Personalized Defaults";
pub const CACHE: &str = "System Capability Cache";

#[derive(Clone, Default)]
pub struct Ini(pub BTreeMap<String, Section>);

impl Ini {
    pub fn parse(text: &str) -> Result<Self> {
        let mut sections = BTreeMap::new();
        let mut section = None;
        for (line_number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with([';', '#']) {
                continue;
            }
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                if name.is_empty() || sections.contains_key(name) {
                    return Err(format!(
                        "Invalid or duplicate INI section on line {}",
                        line_number + 1
                    )
                    .into());
                }
                section = Some(
                    sections
                        .entry(name.to_owned())
                        .or_insert_with(BTreeMap::new),
                );
                continue;
            }
            if let (Some(section), Some((key, value))) = (section.as_mut(), line.split_once('='))
                && !key.trim().is_empty()
                && !section.contains_key(key.trim())
            {
                section.insert(key.trim().to_owned(), value.trim().to_owned());
                continue;
            }
            return Err(
                format!("Invalid or duplicate INI entry on line {}", line_number + 1).into(),
            );
        }
        Ok(Self(sections))
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.0.get(section)?.get(key).map(String::as_str)
    }

    pub fn required(&self, section: &str, key: &str) -> Result<&str> {
        self.get(section, key)
            .ok_or_else(|| format!("Missing [{section}] {key}").into())
    }

    pub fn number<T: std::str::FromStr>(&self, section: &str, key: &str) -> Result<T> {
        self.required(section, key)?
            .parse()
            .map_err(|_| format!("Invalid [{section}] {key}").into())
    }

    pub fn flag(&self, section: &str, key: &str) -> Result<bool> {
        boolean(self.required(section, key)?)
            .ok_or_else(|| format!("Invalid [{section}] {key}").into())
    }

    pub fn version(&self, prefix: &str) -> Option<semver::Version> {
        self.0
            .keys()
            .find_map(|section| section.strip_prefix(prefix)?.trim().parse().ok())
    }
}

pub fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "" | "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn replace_section(text: &str, name: &str, replacement: Option<&str>) -> String {
    let mut text = text.to_owned();
    if let Some((start, end)) = section_range(&text, name) {
        text.replace_range(start..end, replacement.unwrap_or_default());
    } else if let Some(replacement) = replacement {
        text.push_str("\n\n");
        text.push_str(replacement);
    }
    text
}

pub fn raw_section<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (start, end) = section_range(text, name)?;
    Some(&text[start..end])
}

fn section_range(text: &str, name: &str) -> Option<(usize, usize)> {
    let header = format!("[{name}]");
    let mut offset = 0;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some(start) = start {
                return Some((start, offset));
            }
            if trimmed == header {
                start = Some(offset);
            }
        }
        offset += line.len();
    }
    start.map(|start| (start, text.len()))
}

pub fn write_atomic(path: &Path, data: &str) -> Result<()> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or("Missing parent directory")?)?;
    temp.write_all(data.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

pub fn validate(config: &Ini) -> Result<()> {
    for key in [
        "config_source_url",
        "preset_source_url",
        "ffmpeg_release_api",
        "ffmpeg_releases_api",
        "rsgain_release_api",
        "ccextractor_release_api",
    ] {
        if !config.required("App", key)?.starts_with("https://") {
            return Err(format!("[App] {key} must use HTTPS").into());
        }
    }
    for key in [
        "remux_audio",
        "remux_subtitles",
        "strip_metadata",
        "do_not_replace_audio",
        "downmix_to_stereo",
    ] {
        config.flag("Job Behavior Defaults", key)?;
    }
    for key in [
        "default_main10",
        "apply_metadata_changes_to_queue",
        "auto_crop",
        "tone_map_hdr_to_sdr",
        "resample_lossless_to_48k",
        "normalize_audio",
    ] {
        config.flag("UI Defaults", key)?;
    }
    config.flag("Metadata Edit Defaults", "strip_metadata")?;
    if config.number::<u32>("Video Behavior", "buffer_multiplier")? == 0 {
        return Err("Buffer multiplier must be positive".into());
    }
    if !(1..=32).contains(&config.number::<usize>("Encode Concurrency", "metadata_edit_jobs")?) {
        return Err("Metadata edit concurrency must be between 1 and 32".into());
    }
    let fps = config
        .get("Encode Concurrency", "minimum_fps_per_job")
        .unwrap_or("0")
        .parse::<f64>()?;
    if !fps.is_finite() || fps < 0.0 {
        return Err("Invalid adaptive encode FPS threshold".into());
    }
    config.flag("Main10 Defaults", "b_frames")?;
    for key in ["spatial_aq", "streaming_spatial_aq"] {
        if config.number::<u8>("Main10 Defaults", key)? > 15 {
            return Err(format!("Invalid [Main10 Defaults] {key}").into());
        }
    }
    let maximum = config.number::<f64>("Music Video Workflow", "max_duration_seconds")?;
    if !maximum.is_finite() || maximum <= 0.0 {
        return Err("Invalid music video duration".into());
    }
    for key in [
        "require_attached_cover_art",
        "copy_attached_cover_art",
        "extract_closed_captions",
    ] {
        config.flag("Music Video Workflow", key)?;
    }
    for key in ["aac", "opus", "aac_multichannel_base"] {
        for rate in config.required("Audio Bitrates", key)?.split(',') {
            if !rate
                .trim()
                .strip_suffix('k')
                .is_some_and(|value| value.parse::<u32>().is_ok_and(|value| value > 0))
            {
                return Err(format!("Invalid [Audio Bitrates] {key} entry").into());
            }
        }
    }
    for key in [
        "timestamp_resample",
        "downmix_7_1",
        "downmix_5_1",
        "downmix_surround",
        "compressor",
        "peak_limiter",
    ] {
        if config.required("Audio Filters", key)?.is_empty() {
            return Err(format!("[Audio Filters] {key} must contain a filter").into());
        }
    }
    config.required("Video Filters", "hdr_to_sdr")?;
    let cuda = config.required("Video Filters", "cuda_tonemap")?;
    if !cuda.starts_with("tonemap_cuda=") || !cuda.contains("{format}") {
        return Err("Invalid CUDA tonemapping filter".into());
    }
    for (key, maximum) in [("auto_crop_samples", 9), ("auto_crop_frames", 250)] {
        if !(1..=maximum).contains(&config.number::<u32>("Video Filters", key)?) {
            return Err(format!("[Video Filters] {key} must be between 1 and {maximum}").into());
        }
    }
    for tier in ["4k", "1080p", "720p", "360p"] {
        let section = format!("Video Output: {tier}");
        if !dimensions(config.required(&section, "resolution")?) {
            return Err(format!("Invalid [{section}] resolution").into());
        }
        for key in ["h264_bitrate", "h264_max_rate"] {
            config.number::<u32>(&section, key)?;
        }
    }
    for key in ["hevc", "hevc_main10", "av1", "av1_10bit"] {
        let value: f64 = config.number("Video Codec Rate Multipliers", key)?;
        if !value.is_finite() || value <= 0.0 {
            return Err(format!("Invalid video rate multiplier {key}").into());
        }
    }
    for kind in ["video", "audio"] {
        if config.required("Media Extensions", kind)?.is_empty() {
            return Err(format!("Missing {kind} extensions").into());
        }
    }
    if !["H.264", "HEVC", "AV1"].contains(&config.required("UI Defaults", "default_video_codec")?) {
        return Err("Invalid [UI Defaults] default_video_codec".into());
    }
    config.required("UI Defaults", "default_video_preset")?;
    Ok(())
}

pub fn dimensions(value: &str) -> bool {
    value.split_once(':').is_some_and(|(w, h)| {
        [w, h].into_iter().all(|dimension| {
            dimension == "-2" || dimension.parse::<u32>().is_ok_and(|n| n > 0 && n <= 16384)
        })
    })
}

pub struct Config {
    pub root: PathBuf,
    pub packaged: bool,
    pub ini: Ini,
    pub presets: Ini,
    pub custom: Ini,
    pub settings: Value,
}

fn resources(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?;
    let mut locations = vec![parent.join("resources"), parent.join("../Resources")];
    if parent == Path::new("/usr/bin") {
        locations.push(PathBuf::from("/usr/share/ea-media-tools"));
    }
    locations
        .into_iter()
        .find(|path| path.join("config.ini").is_file())
}

impl Config {
    pub fn storage(executable: &Path) -> Result<(PathBuf, bool)> {
        let resources = resources(executable);
        let packaged = resources.is_some();
        let root = resources.unwrap_or(std::env::current_dir()?.join(".app-data"));
        // Debian's shared resources are read-only for regular users.
        let root = if root.starts_with("/usr/share") {
            let data = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
                })
                .ok_or("No user data directory")?;
            data.join("ea-media-tools")
        } else {
            root
        };
        fs::create_dir_all(&root)?;
        Ok((root, packaged))
    }

    pub fn load(executable: &Path) -> Result<Self> {
        let (root, packaged) = Self::storage(executable)?;
        let local_config = if packaged {
            None
        } else {
            fs::read_to_string("config.ini").ok()
        };
        let local_presets = if packaged {
            None
        } else {
            fs::read_to_string("presets.ini").ok()
        };
        let config_path = root.join("config.ini");
        let preset_path = root.join("presets.ini");
        let source = local_config.as_deref().unwrap_or(BUNDLED_CONFIG);
        let installed = fs::read_to_string(&config_path).unwrap_or_default();
        let text = if !packaged || installed.is_empty() {
            refreshed_config(source, &installed)
        } else {
            installed.clone()
        };
        let ini = Ini::parse(&text)?;
        validate(&ini)?;
        let settings = settings(&ini)?;
        if text != installed {
            write_atomic(&config_path, &text)?;
        }
        if !preset_path.is_file() {
            write_atomic(
                &preset_path,
                local_presets.as_deref().unwrap_or(BUNDLED_PRESETS),
            )?;
        }
        let presets = match local_presets {
            Some(text) => Ini::parse(&text)?,
            None => Ini::parse(&fs::read_to_string(&preset_path)?)?,
        };
        let custom = match fs::read_to_string(root.join("custom_preset.ini")) {
            Ok(text) => Ini::parse(&text)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ini::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            root,
            packaged,
            ini,
            presets,
            custom,
            settings,
        })
    }

    pub fn save_settings(&self) -> Result<()> {
        let text = format!(
            "[{PERSONAL}]\ndefaults_tag=1\nsettings_json={}\n\n",
            STANDARD.encode(serde_json::to_vec(&self.settings)?)
        );
        self.save_section(PERSONAL, Some(&text))
    }

    pub fn save_section(&self, name: &str, section: Option<&str>) -> Result<()> {
        let path = self.root.join("config.ini");
        write_atomic(
            &path,
            &replace_section(&fs::read_to_string(&path)?, name, section),
        )
    }

    pub fn extensions(&self, kind: &str) -> impl Iterator<Item = &str> {
        self.ini
            .get("Media Extensions", kind)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
    }
}

pub fn settings(ini: &Ini) -> Result<Value> {
    if !ini.0.contains_key(PERSONAL) {
        return Ok(json!({}));
    }
    if ini.required(PERSONAL, "defaults_tag")? != "1" {
        return Err("Unsupported personalized defaults schema".into());
    }
    let value: Value =
        serde_json::from_slice(&STANDARD.decode(ini.required(PERSONAL, "settings_json")?)?)?;
    if !value.is_object() {
        return Err("Invalid personalized defaults".into());
    }
    Ok(value)
}

pub fn refreshed_config(source: &str, installed: &str) -> String {
    [PERSONAL, CACHE]
        .into_iter()
        .fold(source.to_owned(), |text, name| {
            match raw_section(installed, name) {
                Some(section) => {
                    let replacement = if section.ends_with('\n') {
                        section.to_owned()
                    } else {
                        format!("{section}\n")
                    };
                    replace_section(&text, name, Some(&replacement))
                }
                None => text,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_defaults_are_valid_and_sync_preserves_personalized_sections() {
        validate(&Ini::parse(BUNDLED_CONFIG).unwrap()).unwrap();
        let installed = "[Personalized Defaults]\r\ndefaults_tag=1\r\nsettings_json=e30=\r\n\r\n[System Capability Cache]\r\ncache_tag=1\r\n";
        let merged = refreshed_config(BUNDLED_CONFIG, installed);
        for section in [PERSONAL, CACHE] {
            assert_eq!(
                raw_section(&merged, section),
                raw_section(installed, section)
            );
        }
    }
}
